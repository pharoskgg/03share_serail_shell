/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   运行中的会话：持有后端、记录日志、维护历史与屏幕、识别 OSC 133、唤醒等待者并按订阅者分发输出
 *
 * @author  Claude Code
 * @date    2026/11/25
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/25  |V1.0.0  |Claude Code         |create
 * @warning
 */

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc::{Receiver, UnboundedSender};
use tokio::sync::{broadcast, Notify};

use super::history::{History, HistoryRead};
use super::manager::Manager;
use super::osc133::{Osc133Parser, ShellMark};
use super::queue::OutQueue;
use super::screen::Screen;
use super::wait::{Plan, WaitCond, WaitOutcome, WaitState};
use super::{lock, now_ms, CoreEvent, OutFrame, SessionInfo, SessionState, HISTORY_CAP};
use crate::backend::{BackendError, BackendEvent, SessionBackend};
use crate::log::{Direction, LogLine, LogWriter};
use crate::permission::{check_permission, ClientInfo, CoreError, Op, Role};
use crate::text::TextView;

/* 后端放在 Option 里：关闭或退出后取出并丢弃，Drop 会释放子进程、串口等资源，
 * 同时丢掉它持有的事件发送端，让会话线程能等到 channel 关闭 */
/* 日志 fsync 间隔 */
const SYNC_INTERVAL: Duration = Duration::from_secs(1);
/* 未完成的人类命令最多暂存 1 MiB；超出后只跳过该行日志，仍照常向后端发送输入 */
const MAX_PENDING_HUMAN_INPUT_BYTES: usize = 1024 * 1024;

pub(crate) type BackendSlot = Arc<Mutex<Option<Box<dyn SessionBackend>>>>;

/* 单个订阅者 */
struct Subscriber {
    conn_id: u64,
    tx: UnboundedSender<OutFrame>,
    queue: Arc<OutQueue>,
    paused: bool,
}

/* 分发锁保护的状态；输出处理、订阅快照与 wait 判定都在这把锁下读写，保证快照与后续流不丢不重 */
struct Dist {
    history: History,
    screen: Option<Screen>,
    osc: Osc133Parser,
    subs: Vec<Subscriber>,
    last_output_ms: u64,
    last_finish_offset: Option<u64>,
    saw_osc133: bool,
    state: SessionState,
    /* 已被 close/shutdown 移出管理器 */
    closed: bool,
    size: Option<(u16, u16)>,
}

/* 日志写入器与错误状态；这把锁从不和分发锁嵌套 */
struct LogSink {
    writer: LogWriter,
    /* 自上次 sync 以来有新写入 */
    dirty: bool,
    /* 已经报告过写失败，之后只静默重试，避免磁盘满时刷屏 */
    reported: bool,
}

/* 一条尚未按回车提交的人类输入；终端历史/光标控制序列会让当前行无法可靠还原 */
#[derive(Default)]
struct PendingHumanInput {
    data: Vec<u8>,
    cursor: usize,
    invalid: bool,
    escape: Vec<u8>,
}

enum HumanInputRecord {
    Line(Vec<u8>),
    Control(String),
}

/* 创建会话所需的静态信息，由 Manager 在 open 成功后填好 */
pub(crate) struct SessionSpec {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub creator: String,
    pub created_ms: i64,
    pub summary: String,
    pub dedupe_key: Option<String>,
}

/* 一个运行中的会话 */
pub struct Session {
    spec: SessionSpec,
    log_path: String,
    backend: BackendSlot,
    dist: Mutex<Dist>,
    log: Mutex<LogSink>,
    pending_human_input: Mutex<HashMap<u64, PendingHumanInput>>,
    input_enabled: AtomicBool,
    notify: Notify,
    events: broadcast::Sender<CoreEvent>,
    /* 只持有弱引用，Manager 持有 Arc<Session>，避免循环引用 */
    manager: Weak<Manager>,
}

fn ts() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/* backend 调用可能阻塞(串口写卡顿约 2.1 s)，一律放到 blocking 线程，且不持有分发锁 */
async fn call_backend<T, F>(slot: &BackendSlot, f: F) -> Result<T, CoreError>
where
    T: Send + 'static,
    F: FnOnce(&mut dyn SessionBackend) -> Result<T, BackendError> + Send + 'static,
{
    let slot = Arc::clone(slot);
    tokio::task::spawn_blocking(move || match lock(&slot).as_mut() {
        Some(backend) => f(backend.as_mut()).map_err(CoreError::from),
        None => Err(CoreError::Io("session closed".into())),
    })
    .await
    .map_err(|e| CoreError::Io(format!("backend task failed: {e}")))?
}

/**
 * @brief  在后台关闭并丢弃后端，不等待结果；Unix 下子进程可能永远不退出，调用方不能被它卡住
 * @param[in] slot  后端槽位
 */
pub(crate) fn close_backend_detached(slot: &BackendSlot) {
    let slot = Arc::clone(slot);
    let job = move || {
        let backend = lock(&slot).take();
        if let Some(mut backend) = backend {
            let _ = backend.close();
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(job);
        }
        /* shutdown 可能在 runtime 之外被调用 */
        Err(_) => {
            std::thread::spawn(job);
        }
    }
}

impl Session {
    /**
     * @brief  创建会话并启动输出线程 session-<id>
     * @param[in] spec     会话静态信息
     * @param[in] backend  已打开的后端
     * @param[in] rx       后端事件接收端
     * @param[in] writer   已写入 Meta 的日志
     * @param[in] events   全局事件广播
     * @param[in] manager  所属管理器的弱引用
     * @return 会话；线程创建失败为 Io
     */
    pub(crate) fn start(
        spec: SessionSpec,
        backend: Box<dyn SessionBackend>,
        rx: Receiver<BackendEvent>,
        writer: LogWriter,
        events: broadcast::Sender<CoreEvent>,
        manager: Weak<Manager>,
    ) -> Result<Arc<Session>, (CoreError, BackendSlot)> {
        /* 屏幕只看后端有没有窗口大小，core 不按 kind 区分终端与串口 */
        let size = backend.size();
        let screen = size.map(|(cols, rows)| Screen::new(rows, cols));
        let session = Arc::new(Session {
            log_path: writer.path().to_string_lossy().into_owned(),
            spec,
            backend: Arc::new(Mutex::new(Some(backend))),
            dist: Mutex::new(Dist {
                history: History::new(HISTORY_CAP),
                screen,
                osc: Osc133Parser::new(),
                subs: Vec::new(),
                last_output_ms: 0,
                last_finish_offset: None,
                saw_osc133: false,
                state: SessionState::Running,
                closed: false,
                size,
            }),
            log: Mutex::new(LogSink {
                writer,
                dirty: false,
                reported: false,
            }),
            pending_human_input: Mutex::new(HashMap::new()),
            input_enabled: AtomicBool::new(true),
            notify: Notify::new(),
            events,
            manager,
        });
        let worker = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("session-{}", session.spec.id))
            .spawn(move || worker.output_loop(rx))
            .map_err(|e| {
                (
                    CoreError::Io(format!("spawn session thread: {e}")),
                    Arc::clone(&session.backend),
                )
            })?;
        Ok(session)
    }

    pub(crate) fn id(&self) -> u32 {
        self.spec.id
    }

    pub(crate) fn name(&self) -> &str {
        &self.spec.name
    }

    pub(crate) fn dedupe_key(&self) -> Option<&str> {
        self.spec.dedupe_key.as_deref()
    }

    pub(crate) fn backend_slot(&self) -> &BackendSlot {
        &self.backend
    }

    /**
     * @brief  当前会话信息
     * @return SessionInfo 快照
     */
    pub fn info(&self) -> SessionInfo {
        let (clients, state, size) = {
            let d = lock(&self.dist);
            (d.subs.len(), d.state, d.size)
        };
        SessionInfo {
            id: self.spec.id,
            name: self.spec.name.clone(),
            kind: self.spec.kind.clone(),
            creator: self.spec.creator.clone(),
            created_ms: self.spec.created_ms,
            clients,
            state,
            input_enabled: self.input_enabled.load(Ordering::Acquire),
            size,
            log_path: self.log_path.clone(),
            summary: self.spec.summary.clone(),
        }
    }

    /**
     * @brief  写入会话输入
     * @param[in] c     写入的客户端
     * @param[in] data  输入字节
     * @return 只读客户端为 Readonly，输入关闭为 InputDisabled，后端失败按后端错误映射
     */
    pub async fn write(&self, c: &ClientInfo, data: &[u8]) -> Result<(), CoreError> {
        check_permission(c, Op::Write)?;
        if !self.input_enabled.load(Ordering::Acquire) {
            return Err(CoreError::InputDisabled);
        }
        let owned = data.to_vec();
        call_backend(&self.backend, move |b| b.write(&owned)).await?;
        /* 只记录真正写进后端的输入，日志里的 in 记录才能和设备实际收到的一致 */
        if c.role == Role::Human && matches!(self.spec.kind.as_str(), "terminal" | "serial") {
            self.record_human_input(c, data);
        } else {
            self.log_line(&LogLine::Data {
                ts_ms: ts(),
                dir: Direction::In,
                source: c.source(),
                data: data.to_vec(),
            });
        }
        Ok(())
    }

    fn record_human_input(&self, client: &ClientInfo, data: &[u8]) {
        let mut records = Vec::new();
        {
            let mut pending_inputs = lock(&self.pending_human_input);
            let input_enabled = self.input_enabled.load(Ordering::Acquire);
            let remove_entry = {
                let pending = pending_inputs.entry(client.conn_id).or_default();
                for &byte in data {
                    if !pending.escape.is_empty() {
                        pending.escape.push(byte);
                        if pending.escape.len() > 64 {
                            pending.escape.clear();
                            Self::invalidate_pending_input(pending);
                            continue;
                        }
                        if pending.escape == b"\x1b[" || pending.escape == b"\x1bO" {
                            continue;
                        }
                        if pending.escape.starts_with(b"\x1b[") {
                            if (0x40..=0x7e).contains(&byte) {
                                let sequence = std::mem::take(&mut pending.escape);
                                if !Self::apply_input_escape(pending, &sequence) {
                                    Self::invalidate_pending_input(pending);
                                }
                            }
                            continue;
                        }
                        if pending.escape.starts_with(b"\x1bO") {
                            if (0x40..=0x7e).contains(&byte) {
                                let sequence = std::mem::take(&mut pending.escape);
                                if !Self::apply_input_escape(pending, &sequence) {
                                    Self::invalidate_pending_input(pending);
                                }
                            }
                            continue;
                        }
                        pending.escape.clear();
                        Self::invalidate_pending_input(pending);
                        continue;
                    }

                    match byte {
                        b'\r' | b'\n' => {
                            if !pending.invalid && !pending.data.is_empty() {
                                let mut line = std::mem::take(&mut pending.data);
                                /* 文本日志按完整命令行呈现；实际写入后端的 CR/LF 不做改动 */
                                line.push(b'\n');
                                records.push(HumanInputRecord::Line(line));
                            } else {
                                pending.data.clear();
                            }
                            pending.cursor = 0;
                            pending.invalid = false;
                        }
                        0x1b => pending.escape.push(byte),
                        0x08 | 0x7f => Self::remove_previous_input_character(pending),
                        0x01 => pending.cursor = 0,
                        0x02 => Self::move_cursor_previous(pending),
                        0x04 if pending.data.is_empty() => {
                            records.push(HumanInputRecord::Control("Ctrl+D".to_string()));
                        }
                        0x04 => Self::delete_next_input_character(pending),
                        0x05 => pending.cursor = pending.data.len(),
                        0x06 => Self::move_cursor_next(pending),
                        0x0c => records.push(HumanInputRecord::Control("Ctrl+L".to_string())),
                        0x0b => pending.data.truncate(pending.cursor),
                        0x15 => {
                            pending.data.clear();
                            pending.cursor = 0;
                            pending.invalid = false;
                            records.push(HumanInputRecord::Control("Ctrl+U".to_string()));
                        }
                        0x03 => {
                            pending.data.clear();
                            pending.cursor = 0;
                            pending.invalid = false;
                            records.push(HumanInputRecord::Control("Ctrl+C".to_string()));
                        }
                        0x17 => Self::remove_previous_input_word(pending),
                        0x11 | 0x13 => {
                            records.push(HumanInputRecord::Control(format!("Ctrl+{}", (b'A' + byte - 1) as char)))
                        }
                        0x09 if !pending.invalid => {
                            if pending.data.len() < MAX_PENDING_HUMAN_INPUT_BYTES {
                                Self::insert_input_byte(pending, byte);
                            } else {
                                Self::invalidate_pending_input(pending);
                            }
                        }
                        0x1c..=0x1f => {
                            let key = match byte {
                                0x1c => "Ctrl+\\",
                                0x1d => "Ctrl+]",
                                0x1e => "Ctrl+^",
                                _ => "Ctrl+_",
                            };
                            records.push(HumanInputRecord::Control(key.to_string()));
                            Self::invalidate_pending_input(pending);
                        }
                        0x01..=0x1a => {
                            records.push(HumanInputRecord::Control(format!("Ctrl+{}", (b'A' + byte - 1) as char)));
                            Self::invalidate_pending_input(pending);
                        }
                        0x00..=0x1f => {}
                        _ if !pending.invalid => {
                            if pending.data.len() < MAX_PENDING_HUMAN_INPUT_BYTES {
                                Self::insert_input_byte(pending, byte);
                            } else {
                                Self::invalidate_pending_input(pending);
                            }
                        }
                        _ => {}
                    }
                }
                /* 暂停输入不撤销已经交给后端的写入；完整行照常记录，不完整行则丢弃。 */
                if !input_enabled {
                    pending.data.clear();
                    pending.cursor = 0;
                    pending.invalid = false;
                    pending.escape.clear();
                }
                pending.data.is_empty() && !pending.invalid && pending.escape.is_empty()
            };
            if remove_entry {
                pending_inputs.remove(&client.conn_id);
            }
        }

        let source = client.source();
        for record in records {
            match record {
                HumanInputRecord::Line(data) => self.log_line(&LogLine::Data {
                    ts_ms: ts(),
                    dir: Direction::In,
                    source: source.clone(),
                    data,
                }),
                HumanInputRecord::Control(key) => {
                    self.log_event("input_control", json!({"source": source.clone(), "key": key}));
                }
            }
        }
    }

    fn invalidate_pending_input(pending: &mut PendingHumanInput) {
        pending.invalid = true;
        pending.data.clear();
        pending.cursor = 0;
    }

    fn insert_input_byte(pending: &mut PendingHumanInput, byte: u8) {
        pending.data.insert(pending.cursor, byte);
        pending.cursor += 1;
    }

    fn previous_character_start(data: &[u8], cursor: usize) -> usize {
        if cursor == 0 {
            return 0;
        }
        let mut start = cursor - 1;
        while start > 0 && data[start] & 0b1100_0000 == 0b1000_0000 {
            start -= 1;
        }
        start
    }

    fn next_character_end(data: &[u8], cursor: usize) -> usize {
        let mut end = (cursor + 1).min(data.len());
        while end < data.len() && data[end] & 0b1100_0000 == 0b1000_0000 {
            end += 1;
        }
        end
    }

    fn move_cursor_previous(pending: &mut PendingHumanInput) {
        pending.cursor = Self::previous_character_start(&pending.data, pending.cursor);
    }

    fn move_cursor_next(pending: &mut PendingHumanInput) {
        pending.cursor = Self::next_character_end(&pending.data, pending.cursor);
    }

    fn move_cursor_previous_word(pending: &mut PendingHumanInput) {
        while pending.cursor > 0 && matches!(pending.data[pending.cursor - 1], b' ' | b'\t') {
            Self::move_cursor_previous(pending);
        }
        while pending.cursor > 0 {
            let previous = Self::previous_character_start(&pending.data, pending.cursor);
            if matches!(pending.data[previous], b' ' | b'\t') {
                break;
            }
            pending.cursor = previous;
        }
    }

    fn move_cursor_next_word(pending: &mut PendingHumanInput) {
        while pending.cursor < pending.data.len() && !matches!(pending.data[pending.cursor], b' ' | b'\t') {
            pending.cursor = Self::next_character_end(&pending.data, pending.cursor);
        }
        while pending.cursor < pending.data.len() && matches!(pending.data[pending.cursor], b' ' | b'\t') {
            pending.cursor += 1;
        }
    }

    /* 退格按 UTF-8 字符删除，避免中文输入只删掉最后一个编码字节 */
    fn remove_previous_input_character(pending: &mut PendingHumanInput) {
        if pending.cursor == 0 {
            return;
        }
        let start = Self::previous_character_start(&pending.data, pending.cursor);
        pending.data.drain(start..pending.cursor);
        pending.cursor = start;
    }

    /* Ctrl+W 按当前光标删除前一个单词及光标前的空白 */
    fn remove_previous_input_word(pending: &mut PendingHumanInput) {
        let mut start = pending.cursor;
        while start > 0 && matches!(pending.data[start - 1], b' ' | b'\t') {
            start -= 1;
        }
        while start > 0 {
            let previous = Self::previous_character_start(&pending.data, start);
            if matches!(pending.data[previous], b' ' | b'\t') {
                break;
            }
            start = previous;
        }
        pending.data.drain(start..pending.cursor);
        pending.cursor = start;
    }

    fn delete_next_input_character(pending: &mut PendingHumanInput) {
        if pending.cursor >= pending.data.len() {
            return;
        }
        let end = Self::next_character_end(&pending.data, pending.cursor);
        pending.data.drain(pending.cursor..end);
    }

    fn apply_input_escape(pending: &mut PendingHumanInput, sequence: &[u8]) -> bool {
        match sequence {
            b"\x1b[200~" | b"\x1b[201~" => true,
            b"\x1b[D" | b"\x1bOD" => {
                Self::move_cursor_previous(pending);
                true
            }
            b"\x1b[1;3D" | b"\x1b[1;5D" => {
                Self::move_cursor_previous_word(pending);
                true
            }
            b"\x1b[C" | b"\x1bOC" => {
                Self::move_cursor_next(pending);
                true
            }
            b"\x1b[1;3C" | b"\x1b[1;5C" => {
                Self::move_cursor_next_word(pending);
                true
            }
            b"\x1b[H" | b"\x1b[1~" | b"\x1b[7~" | b"\x1bOH" => {
                pending.cursor = 0;
                true
            }
            b"\x1b[1;5H" => {
                pending.cursor = 0;
                true
            }
            b"\x1b[F" | b"\x1b[4~" | b"\x1b[8~" | b"\x1bOF" => {
                pending.cursor = pending.data.len();
                true
            }
            b"\x1b[1;5F" => {
                pending.cursor = pending.data.len();
                true
            }
            b"\x1b[3~" => {
                Self::delete_next_input_character(pending);
                true
            }
            /* 上下方向键会切换设备端历史命令，当前行内容无法从按键流还原。 */
            b"\x1b[A" | b"\x1b[B" | b"\x1bOA" | b"\x1bOB" => false,
            _ => false,
        }
    }

    pub(crate) fn discard_pending_input(&self, conn_id: u64) {
        lock(&self.pending_human_input).remove(&conn_id);
    }

    fn discard_all_pending_input(&self) {
        lock(&self.pending_human_input).clear();
    }

    /**
     * @brief  调整窗口大小，"谁最后设置用谁的"
     * @param[in] c     客户端
     * @param[in] cols  列数
     * @param[in] rows  行数
     * @return 后端不支持为 Unsupported
     */
    pub async fn resize(&self, c: &ClientInfo, cols: u16, rows: u16) -> Result<(), CoreError> {
        check_permission(c, Op::Resize)?;
        call_backend(&self.backend, move |b| b.resize(cols, rows)).await?;
        {
            let mut d = lock(&self.dist);
            /* Screen 与 vt100 一致按 (rows, cols)，后端与协议按 (cols, rows) */
            if let Some(screen) = d.screen.as_mut() {
                screen.resize(rows, cols);
            }
            d.size = Some((cols, rows));
        }
        self.log_event("resize", json!({"cols": cols, "rows": rows, "source": c.source()}));
        let _ = self.events.send(CoreEvent::Resized {
            id: self.spec.id,
            cols,
            rows,
        });
        Ok(())
    }

    /**
     * @brief  打开或关闭会话输入；关闭后所有客户端的写入都返回 InputDisabled
     * @param[in] c        客户端
     * @param[in] enabled  新的开关值
     * @return 只读客户端为 Readonly
     */
    pub fn set_input(&self, c: &ClientInfo, enabled: bool) -> Result<(), CoreError> {
        check_permission(c, Op::SetInput)?;
        if self.input_enabled.swap(enabled, Ordering::AcqRel) == enabled {
            return Ok(());
        }
        if !enabled {
            self.discard_all_pending_input();
        }
        self.log_event("input", json!({"enabled": enabled, "source": c.source()}));
        let _ = self.events.send(CoreEvent::InputChanged {
            id: self.spec.id,
            enabled,
        });
        Ok(())
    }

    /* 终端给屏幕快照，没有屏幕的会话给历史回放 */
    fn snapshot(d: &Dist) -> Vec<u8> {
        match d.screen.as_ref() {
            Some(screen) => screen.formatted(),
            None => d.history.snapshot(),
        }
    }

    /**
     * @brief  订阅会话输出；同一 conn_id 重复订阅会替换旧订阅
     * @param[in] conn_id  连接 id
     * @param[in] tx       该订阅者的输出帧发送端
     * @param[in] queue    该订阅者的积压统计，消费者写出后调用 done
     * @return 初始快照；快照与之后推送的输出在同一把锁下衔接，不丢不重
     */
    pub fn subscribe(&self, conn_id: u64, tx: UnboundedSender<OutFrame>, queue: Arc<OutQueue>) -> Vec<u8> {
        let mut d = lock(&self.dist);
        let snapshot = Self::snapshot(&d);
        d.subs.retain(|s| s.conn_id != conn_id);
        /* 已结束的会话不再登记，丢掉 tx 让订阅者看到流结束 */
        if !d.closed && d.state != SessionState::Exited {
            d.subs.push(Subscriber {
                conn_id,
                tx,
                queue,
                paused: false,
            });
        }
        snapshot
    }

    /**
     * @brief  取消订阅
     * @param[in] conn_id  连接 id
     */
    pub fn unsubscribe(&self, conn_id: u64) {
        lock(&self.dist).subs.retain(|s| s.conn_id != conn_id);
        self.discard_pending_input(conn_id);
    }

    /**
     * @brief  恢复被暂停的订阅者；调用方把返回的快照作为 Snapshot 或 Replay 帧发出
     * @param[in] conn_id  连接 id
     * @return 新的快照
     */
    pub fn resume(&self, conn_id: u64) -> Vec<u8> {
        let mut d = lock(&self.dist);
        for s in d.subs.iter_mut().filter(|s| s.conn_id == conn_id) {
            s.paused = false;
        }
        Self::snapshot(&d)
    }

    /**
     * @brief  当前屏幕文本
     * @return (文本, cols, rows, (光标行, 光标列))；没有屏幕的会话为 None
     */
    pub fn screen_text(&self) -> Option<(String, u16, u16, (u16, u16))> {
        let d = lock(&self.dist);
        let screen = d.screen.as_ref()?;
        let (cols, rows) = d.size?;
        Some((screen.text(), cols, rows, screen.cursor()))
    }

    /**
     * @brief  按偏移读取历史输出
     * @param[in] since  起始偏移
     * @param[in] max    最多返回字节数
     * @return 读取结果
     */
    pub fn read_since(&self, since: u64, max: usize) -> HistoryRead {
        lock(&self.dist).history.read_since(since, max)
    }

    /* 历史与状态在同一把锁下读取，防止并发退出时把尚未读到的尾部算作已结束。 */
    pub(crate) fn read_with_state(&self, since: u64, max: usize) -> (HistoryRead, SessionState) {
        let d = lock(&self.dist);
        let state = if d.closed { SessionState::Exited } else { d.state };
        (d.history.read_since(since, max), state)
    }

    /**
     * @brief  等待条件满足、会话结束或超时
     * @param[in] since    起始偏移，CommandDone 与 Regex 只看它之后的输出
     * @param[in] cond     等待条件
     * @param[in] timeout  最长等待时间
     * @return 等待结果；正则非法为 InvalidParams
     */
    pub async fn wait(&self, since: u64, cond: WaitCond, timeout: Duration) -> Result<WaitOutcome, CoreError> {
        let start = now_ms();
        let saw_osc133 = lock(&self.dist).saw_osc133;
        let plan = Plan::new(&cond, since, saw_osc133, start)?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            /* 先登记 Notified 再检查条件，检查期间到达的输出也会唤醒本轮 */
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            /* 锁内只拷贝数据，文本解码与正则匹配放到锁外，不拖慢输出分发 */
            let (raw, last_output_ms, last_finish_offset, ended, next) = {
                let d = lock(&self.dist);
                let raw = plan.needs_text().then(|| d.history.read_since(since, usize::MAX).data);
                (
                    raw,
                    d.last_output_ms,
                    d.last_finish_offset,
                    d.closed || d.state == SessionState::Exited,
                    d.history.end_offset(),
                )
            };
            let text = raw.map(|raw| {
                let mut view = TextView::new();
                let mut text = view.push(&raw);
                text.push_str(&view.finish());
                text
            });
            let st = WaitState {
                now_ms: now_ms(),
                last_output_ms,
                last_finish_offset,
                ended,
                text: text.as_deref(),
            };
            if let Some(reason) = plan.decide(&st) {
                return Ok(WaitOutcome {
                    matched: reason != "exited",
                    reason: reason.to_string(),
                    next,
                });
            }
            /* 静默条件满足时不会有通知，要按预计时刻主动醒来重查 */
            let quiet = plan
                .quiet_deadline(last_output_ms)
                .map(|at| Duration::from_millis(at.saturating_sub(st.now_ms)));
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(quiet.unwrap_or_default()), if quiet.is_some() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Ok(WaitOutcome {
                        matched: false,
                        reason: "timeout".to_string(),
                        next: self.read_since(u64::MAX, 0).next,
                    });
                }
            }
        }
    }

    /* 被 close/shutdown 移出管理器：唤醒等待者并丢掉所有订阅者的发送端 */
    pub(crate) fn mark_closed(&self) {
        self.discard_all_pending_input();
        {
            let mut d = lock(&self.dist);
            d.closed = true;
            d.subs.clear();
        }
        self.notify.notify_waiters();
    }

    /* 日志写失败(如磁盘满)不影响会话运行，每个会话只报告一次 */
    fn log_line(&self, line: &LogLine) {
        let mut sink = lock(&self.log);
        match sink.writer.write(line) {
            Ok(()) => sink.dirty = true,
            Err(e) => {
                if !sink.reported {
                    sink.reported = true;
                    eprintln!("sharecore: session {} log write failed: {e}", self.spec.id);
                }
            }
        }
    }

    fn log_event(&self, event: &str, detail: serde_json::Value) {
        self.log_line(&LogLine::Event {
            ts_ms: ts(),
            event: event.to_string(),
            detail,
        });
    }

    /* 有新写入时把日志刷到磁盘；会话线程每秒和退出时调用 */
    fn sync_log(&self) {
        let mut sink = lock(&self.log);
        if sink.dirty {
            sink.dirty = false;
            let _ = sink.writer.sync();
        }
    }

    /* 会话线程主体：一直读到 Exited 或 channel 关闭，close 之后也继续读并记日志，
     * 终端后端的退出兜底依赖接收端一直有人读 */
    fn output_loop(self: Arc<Self>, mut rx: Receiver<BackendEvent>) {
        /* tokio mpsc 没有带超时的阻塞接收，用一个只开定时器的单线程 runtime 实现，
         * 空闲会话也能按时 sync */
        let rt = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("sharecore: session {} runtime failed: {e}", self.spec.id);
                return self.on_exited(None);
            }
        };
        let mut code = None;
        let mut last_sync = std::time::Instant::now();
        loop {
            /* timeout 构造时就要取定时器句柄，必须在 block_on 的上下文里创建 */
            let next = rt.block_on(async { tokio::time::timeout(SYNC_INTERVAL, rx.recv()).await });
            if last_sync.elapsed() >= SYNC_INTERVAL {
                self.sync_log();
                last_sync = std::time::Instant::now();
            }
            let event = match next {
                Ok(Some(event)) => event,
                /* channel 关闭而没有 Exited，按 Exited(None) 记录 */
                Ok(None) => break,
                Err(_) => continue,
            };
            match event {
                BackendEvent::Output(data) => self.on_output(data),
                BackendEvent::Disconnected(reason) => {
                    self.set_state(SessionState::Disconnected);
                    self.log_event("disconnected", json!({"reason": reason}));
                    let _ = self.events.send(CoreEvent::Disconnected {
                        id: self.spec.id,
                        reason,
                    });
                }
                BackendEvent::Reconnected => {
                    self.set_state(SessionState::Running);
                    self.log_event("reconnected", json!({}));
                    let _ = self.events.send(CoreEvent::Reconnected { id: self.spec.id });
                }
                BackendEvent::Exited(c) => {
                    code = c;
                    break;
                }
            }
        }
        drop(rx);
        self.on_exited(code);
    }

    fn set_state(&self, state: SessionState) {
        lock(&self.dist).state = state;
    }

    fn on_output(&self, data: Vec<u8>) {
        /* 先落日志：即使之后分发出问题，记录也已经在磁盘上 */
        let line = LogLine::Data {
            ts_ms: ts(),
            dir: Direction::Out,
            source: "device".to_string(),
            data,
        };
        self.log_line(&line);
        let LogLine::Data { data, .. } = line else {
            unreachable!("constructed as Data above")
        };

        let now = now_ms();
        let marks: Vec<ShellMark> = {
            let mut d = lock(&self.dist);
            d.history.push(&data);
            if let Some(screen) = d.screen.as_mut() {
                screen.process(&data);
            }
            let marks = d.osc.push(&data);
            for mark in &marks {
                d.saw_osc133 = true;
                if matches!(mark, ShellMark::CommandFinished(_)) {
                    d.last_finish_offset = Some(d.history.end_offset());
                }
            }
            d.last_output_ms = now;
            Self::distribute(&mut d.subs, Arc::new(data), now);
            marks
        };
        for mark in marks {
            let _ = self.events.send(CoreEvent::Command { id: self.spec.id, mark });
        }
        self.notify.notify_waiters();
    }

    /* 慢订阅者只影响它自己：判定为慢就发 Paused 并跳过，直到 resume；发送失败说明接收端已丢弃 */
    fn distribute(subs: &mut Vec<Subscriber>, data: Arc<Vec<u8>>, now: u64) {
        subs.retain_mut(|s| {
            if s.paused {
                return true;
            }
            if s.queue.should_pause(now) {
                s.paused = true;
                return s.tx.send(OutFrame::Paused).is_ok();
            }
            s.queue.add(data.len(), now);
            s.tx.send(OutFrame::Output(Arc::clone(&data))).is_ok()
        });
    }

    fn on_exited(&self, code: Option<i32>) {
        self.log_event("exited", json!({"code": code}));
        self.sync_log();
        self.set_state(SessionState::Exited);
        /* 已被 close 移除时 Manager 里找不到自己，只需结束；否则由 Manager 广播并移除 */
        if let Some(manager) = self.manager.upgrade() {
            manager.on_session_exited(self.spec.id, code);
        }
        lock(&self.dist).subs.clear();
        self.notify.notify_waiters();
        /* 后端已经结束，丢掉它以释放资源；这里是普通线程，阻塞也无妨 */
        let backend = lock(&self.backend).take();
        drop(backend);
    }
}
