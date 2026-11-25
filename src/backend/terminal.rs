/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   终端后端：基于 portable-pty(Windows 为 ConPTY，Unix 为 PTY)的本地终端会话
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

use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde_json::Value;
use tokio::sync::mpsc::Sender;

use super::{BackendError, BackendEvent, BackendFactory, SessionBackend};

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
const READ_BUF_SIZE: usize = 8192;

/* ConPTY 启动时会向宿主终端发一次光标位置查询(DSR)，并且在收到回复前不再输出任何内容。
 * 后端自己是宿主，必须回复；固定回复 1;1，因为此刻屏幕为空 */
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
const CURSOR_REPLY: &[u8] = b"\x1b[1;1R";

/* waiter 等读线程收尾的最长时间；超时说明读线程卡住，由 waiter 代发 Exited，保证管理器一定收到退出事件 */
const EXIT_FALLBACK_MS: u64 = 3000;

/* master 由后端与 waiter 线程共享：waiter 在子进程退出后、后端在 close/Drop 时 take 并释放它，
 * ConPTY 才会关闭 pseudoconsole 并让读端收到 EOF */
type MasterSlot = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

/* 写端由后端的 write 与读线程(回复 DSR)共用 */
type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/* 保证 Exited 恰好发送一次，并且 Exited 之后不再有 Output。
 * 读线程和 waiter(兜底)都会发 Exited，所以发送要串行：只靠 compare_exchange 挡不住
 * 「读线程已检查标志、尚未发出 Output，waiter 先发了 Exited」这个窗口，需要 send_lock 把检查与发送合成一步 */
struct ExitGate {
    sent: AtomicBool,
    send_lock: Mutex<()>,
}

impl ExitGate {
    fn new() -> Self {
        Self {
            sent: AtomicBool::new(false),
            send_lock: Mutex::new(()),
        }
    }

    /* 返回 false 表示接收端已经没了；Exited 之后到达的输出被丢弃，仍返回 true */
    fn send_output(&self, events: &Sender<BackendEvent>, data: Vec<u8>) -> bool {
        let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.sent.load(Ordering::Acquire) {
            return true;
        }
        events.blocking_send(BackendEvent::Output(data)).is_ok()
    }

    /* waiter 兜底用：send_lock 被占用说明读线程正在发送(例如消费者慢、通道满的背压)，它还在推进，
     * 此时抢发 Exited 会让读线程后面的输出被丢弃，所以放弃本轮，返回 false 让调用者继续等。
     * 拿到锁才发送(同样只有第一个会发)，返回 true */
    fn try_send_exited(&self, events: &Sender<BackendEvent>, code: Option<i32>) -> bool {
        let _guard = match self.send_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        if self
            .sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = events.blocking_send(BackendEvent::Exited(code));
        }
        true
    }

    /* 只有第一个调用者会真正发送；接收端已经没了时静默 */
    fn send_exited(&self, events: &Sender<BackendEvent>, code: Option<i32>) {
        let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = events.blocking_send(BackendEvent::Exited(code));
        }
    }
}

/* 取出并释放 master，释放放在独立线程里：ClosePseudoConsole 可能阻塞，不能拖住调用者(waiter、close、Drop)。
 * 先出锁再 drop，避免挡住 resize。master 已被取走时什么都不做 */
fn release_master(master: &MasterSlot) {
    let taken = master.lock().ok().and_then(|mut slot| slot.take());
    if let Some(taken) = taken {
        /* 线程创建失败时闭包被丢弃，master 在这里同步释放，仍然不会泄漏 */
        let _ = thread::Builder::new()
            .name("terminal-release".to_string())
            .spawn(move || drop(taken));
    }
}

/* waiter 的收尾：退出码已经交给读线程，这里等读线程结束(done_rx 断开即表示读线程已退出)。
 * 超时说明读线程没有按时收尾，由 waiter 代发 Exited */
fn finish_exit(
    done_rx: &std_mpsc::Receiver<()>,
    timeout: Duration,
    events: &Sender<BackendEvent>,
    gate: &ExitGate,
    code: Option<i32>,
) {
    while let Err(std_mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(timeout) {
        if gate.try_send_exited(events, code) {
            return;
        }
    }
}

/* 终端 open 参数解析结果 */
struct TerminalParams {
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    cols: u16,
    rows: u16,
}

fn invalid(msg: impl Into<String>) -> BackendError {
    BackendError::InvalidParams(msg.into())
}

#[cfg(windows)]
fn default_program() -> String {
    "powershell.exe".to_string()
}

#[cfg(unix)]
fn default_program() -> String {
    match std::env::var("SHELL") {
        Ok(shell) if !shell.is_empty() => shell,
        _ => "/bin/sh".to_string(),
    }
}

fn opt_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, BackendError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

/* 0 列或 0 行没有意义，PTY 实现对它的处理也不一致，所以在入口统一拒绝 */
fn opt_dimension(obj: &serde_json::Map<String, Value>, key: &str, default: u16) -> Result<u16, BackendError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64().and_then(|n| u16::try_from(n).ok()) {
            Some(n) if n > 0 => Ok(n),
            _ => Err(invalid(format!("{key} must be an integer between 1 and 65535"))),
        },
    }
}

/* 未知字段被忽略，方便协议以后加字段；类型不对的已知字段一律报错 */
fn parse_params(params: &Value) -> Result<TerminalParams, BackendError> {
    let empty = serde_json::Map::new();
    let obj = match params {
        Value::Null => &empty,
        Value::Object(obj) => obj,
        _ => return Err(invalid("params must be an object")),
    };

    let program = opt_string(obj, "program")?.unwrap_or_else(default_program);

    let mut args = Vec::new();
    match obj.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let arg = item
                    .as_str()
                    .ok_or_else(|| invalid("args must be an array of strings"))?;
                args.push(arg.to_string());
            }
        }
        Some(_) => return Err(invalid("args must be an array of strings")),
    }

    let mut env = Vec::new();
    match obj.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let value = value.as_str().ok_or_else(|| invalid("env values must be strings"))?;
                env.push((key.clone(), value.to_string()));
            }
        }
        Some(_) => return Err(invalid("env must be an object of strings")),
    }

    Ok(TerminalParams {
        program,
        args,
        cwd: opt_string(obj, "cwd")?,
        env,
        cols: opt_dimension(obj, "cols", DEFAULT_COLS)?,
        rows: opt_dimension(obj, "rows", DEFAULT_ROWS)?,
    })
}

/* 终端后端工厂 */
pub struct TerminalFactory;

impl BackendFactory for TerminalFactory {
    fn kind(&self) -> &'static str {
        "terminal"
    }

    /* 每次打开终端都是新的 shell，没有可复用的会话 */
    fn dedupe_key(&self, _params: &Value) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    fn open(&self, params: &Value, events: Sender<BackendEvent>) -> Result<Box<dyn SessionBackend>, BackendError> {
        let params = parse_params(params)?;
        let io_err = |e: anyhow::Error| BackendError::Io(e.to_string());

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: params.rows,
                cols: params.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)?;

        let mut cmd = CommandBuilder::new(&params.program);
        cmd.args(&params.args);
        if let Some(cwd) = &params.cwd {
            cmd.cwd(cwd);
        }
        for (key, value) in &params.env {
            cmd.env(key, value);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        /* Unix 上 slave 端必须在 spawn 后关掉，否则子进程退出后读端不会收到 EOF */
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(io_err)?;
        let writer: SharedWriter = Arc::new(Mutex::new(pair.master.take_writer().map_err(io_err)?));
        let killer = child.clone_killer();

        let master: MasterSlot = Arc::new(Mutex::new(Some(pair.master)));
        let exited = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(ExitGate::new());
        let (code_tx, code_rx) = std_mpsc::channel::<Option<i32>>();
        /* 读线程退出时 done_tx 被丢弃，waiter 的 recv_timeout 随之返回 Disconnected */
        let (done_tx, done_rx) = std_mpsc::channel::<()>();

        let waiter_master = Arc::clone(&master);
        let waiter_exited = Arc::clone(&exited);
        let waiter_gate = Arc::clone(&gate);
        let waiter_events = events.clone();
        thread::Builder::new()
            .name("terminal-waiter".to_string())
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                waiter_exited.store(true, Ordering::Release);
                /* 先交退出码再释放 master：ClosePseudoConsole 即使一直不返回，读线程也已拿到退出码 */
                let _ = code_tx.send(code);
                release_master(&waiter_master);
                finish_exit(
                    &done_rx,
                    Duration::from_millis(EXIT_FALLBACK_MS),
                    &waiter_events,
                    &waiter_gate,
                    code,
                );
            })
            .map_err(|e| BackendError::Io(e.to_string()))?;

        thread::Builder::new()
            .name("terminal-reader".to_string())
            .spawn({
                let writer = Arc::clone(&writer);
                let gate = Arc::clone(&gate);
                move || reader_loop(reader, writer, events, gate, code_rx, done_tx)
            })
            .map_err(|e| BackendError::Io(e.to_string()))?;

        Ok(Box::new(TerminalBackend {
            master,
            writer,
            killer,
            exited,
            closed: false,
            size: (params.cols, params.rows),
        }))
    }
}

/* 读线程：保证事件顺序是「剩余 Output，然后恰好一个 Exited」。
 * ConPTY 在子进程退出后不会自行给读端 EOF，要等 master 被释放(waiter 或 close/Drop)才会 EOF，
 * 所以退出码由 waiter 通过 code_rx 交接，读线程读到 EOF 或错误后再发 Exited。
 * _done 只用于在读线程结束时断开，通知 waiter 不必再兜底 */
fn reader_loop(
    mut reader: Box<dyn Read + Send>,
    writer: SharedWriter,
    events: Sender<BackendEvent>,
    gate: Arc<ExitGate>,
    code_rx: std_mpsc::Receiver<Option<i32>>,
    _done: std_mpsc::Sender<()>,
) {
    let mut buf = [0u8; READ_BUF_SIZE];
    let mut receiver_alive = true;
    /* 只在 Windows 上、只处理第一次：Unix 上程序发的 DSR 应该由真正的终端客户端回复 */
    let mut pending_query = cfg!(windows);
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut chunk = buf[..n].to_vec();
                if pending_query {
                    if let Some(rest) = answer_cursor_query(&chunk, &writer) {
                        chunk = rest;
                        pending_query = false;
                    }
                }
                if chunk.is_empty() {
                    continue;
                }
                /* 接收端没了也继续读空，否则 ConPTY 的关闭可能因输出没被读走而阻塞 waiter */
                if receiver_alive && !gate.send_output(&events, chunk) {
                    receiver_alive = false;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let code = code_rx.recv().unwrap_or(None);
    gate.send_exited(&events, code);
}

/* 若 chunk 含光标位置查询，则回复并返回去掉查询后的内容；不含则返回 None。
 * 查询必须从 Output 中去掉，否则上游终端客户端会再回复一次，多出的回复会被当成键盘输入 */
fn answer_cursor_query(chunk: &[u8], writer: &SharedWriter) -> Option<Vec<u8>> {
    let pos = chunk.windows(CURSOR_QUERY.len()).position(|w| w == CURSOR_QUERY)?;
    if let Ok(mut w) = writer.lock() {
        let _ = w.write_all(CURSOR_REPLY).and_then(|_| w.flush());
    }
    let mut rest = chunk[..pos].to_vec();
    rest.extend_from_slice(&chunk[pos + CURSOR_QUERY.len()..]);
    Some(rest)
}

/* 本地终端会话 */
pub struct TerminalBackend {
    master: MasterSlot,
    writer: SharedWriter,
    killer: Box<dyn ChildKiller + Send + Sync>,
    exited: Arc<AtomicBool>,
    closed: bool,
    size: (u16, u16),
}

impl SessionBackend for TerminalBackend {
    fn kind(&self) -> &'static str {
        "terminal"
    }

    fn write(&mut self, data: &[u8]) -> Result<(), BackendError> {
        if self.closed || self.exited.load(Ordering::Acquire) {
            return Err(BackendError::Io("exited".to_string()));
        }
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| BackendError::Io("writer lock poisoned".to_string()))?;
        writer
            .write_all(data)
            .and_then(|_| writer.flush())
            .map_err(|e| BackendError::Io(e.to_string()))
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), BackendError> {
        if cols == 0 || rows == 0 {
            return Err(invalid("cols and rows must be greater than 0"));
        }
        let guard = self
            .master
            .lock()
            .map_err(|_| BackendError::Io("master lock poisoned".to_string()))?;
        let master = guard.as_ref().ok_or_else(|| BackendError::Io("exited".to_string()))?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| BackendError::Io(e.to_string()))?;
        self.size = (cols, rows);
        Ok(())
    }

    /* kill 的结果被忽略：子进程可能已退出，而且 portable-pty 的 WinChildKiller::kill 成功时反而返回 Err。
     * 所以清理不能依赖 kill 的结果，这里同时释放 master：即使子进程一直不退出，pseudoconsole 也会被关闭，
     * ClosePseudoConsole 还会终止挂在它上面的进程 */
    fn close(&mut self) -> Result<(), BackendError> {
        if !self.closed {
            self.closed = true;
            let _ = self.killer.kill();
            release_master(&self.master);
        }
        Ok(())
    }

    fn size(&self) -> Option<(u16, u16)> {
        Some(self.size)
    }
}

/* 管理器异常退出时也不能留下孤儿 shell */
impl Drop for TerminalBackend {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::TextView;
    use serde_json::json;
    use tokio::sync::mpsc::{channel, Receiver};
    use tokio::time::timeout;

    /* ConPTY 或子进程卡住时让测试失败而不是挂死整个测试集 */
    const LIMIT: Duration = Duration::from_secs(10);

    #[cfg(windows)]
    const SHELL: &str = "cmd.exe";
    #[cfg(unix)]
    const SHELL: &str = "/bin/sh";

    #[cfg(windows)]
    const TWO_ECHOS: &str = "echo order_a&echo order_b";
    #[cfg(unix)]
    const TWO_ECHOS: &str = "echo order_a; echo order_b";

    /* 测试不使用 PowerShell，用户 profile 会让它很慢且输出嘈杂 */
    #[cfg(windows)]
    fn command_params(script: &str) -> Value {
        json!({ "program": SHELL, "args": ["/c", script] })
    }

    #[cfg(unix)]
    fn command_params(script: &str) -> Value {
        json!({ "program": SHELL, "args": ["-c", script] })
    }

    async fn collect_until_exited(rx: &mut Receiver<BackendEvent>) -> Vec<BackendEvent> {
        timeout(LIMIT, async {
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                let exited = matches!(event, BackendEvent::Exited(_));
                events.push(event);
                if exited {
                    break;
                }
            }
            events
        })
        .await
        .expect("timed out waiting for Exited")
    }

    fn output_text(events: &[BackendEvent]) -> String {
        let mut view = TextView::new();
        let mut text = String::new();
        for event in events {
            if let BackendEvent::Output(bytes) = event {
                text.push_str(&view.push(bytes));
            }
        }
        text.push_str(&view.finish());
        text
    }

    async fn wait_for_text(rx: &mut Receiver<BackendEvent>, needle: &str) -> String {
        timeout(LIMIT, async {
            let mut view = TextView::new();
            let mut text = String::new();
            while let Some(event) = rx.recv().await {
                match event {
                    BackendEvent::Output(bytes) => {
                        text.push_str(&view.push(&bytes));
                        if text.contains(needle) {
                            return text;
                        }
                    }
                    other => panic!("unexpected event before output: {:?}", other),
                }
            }
            panic!("channel closed before output, got: {:?}", text);
        })
        .await
        .expect("timed out waiting for output")
    }

    /* Exited 之后读线程必须已经退出，通道随之关闭；多余的事件会在这里暴露 */
    async fn assert_channel_closed(rx: &mut Receiver<BackendEvent>) {
        let next = timeout(LIMIT, rx.recv()).await.expect("reader thread did not stop");
        assert_eq!(next, None);
    }

    #[tokio::test]
    async fn terminal_echo() {
        let (tx, mut rx) = channel(256);
        let _backend = TerminalFactory.open(&command_params("echo sharecore_ok"), tx).unwrap();
        let events = collect_until_exited(&mut rx).await;
        assert!(output_text(&events).contains("sharecore_ok"));
        assert_eq!(events.last(), Some(&BackendEvent::Exited(Some(0))));
    }

    #[tokio::test]
    async fn terminal_write_and_resize() {
        let (tx, mut rx) = channel(256);
        let mut backend = TerminalFactory.open(&json!({ "program": SHELL }), tx).unwrap();
        assert_eq!(backend.kind(), "terminal");
        assert_eq!(backend.size(), Some((120, 30)));

        backend.write(b"echo w_ok\r").unwrap();
        wait_for_text(&mut rx, "w_ok").await;

        backend.resize(100, 40).unwrap();
        assert_eq!(backend.size(), Some((100, 40)));

        backend.close().unwrap();
        let events = collect_until_exited(&mut rx).await;
        assert!(matches!(events.last(), Some(BackendEvent::Exited(_))));
        assert_channel_closed(&mut rx).await;
    }

    #[tokio::test]
    async fn terminal_exit_after_output_order() {
        let (tx, mut rx) = channel(256);
        let _backend = TerminalFactory.open(&command_params(TWO_ECHOS), tx).unwrap();
        let events = collect_until_exited(&mut rx).await;

        assert!(matches!(events.last(), Some(BackendEvent::Exited(_))));
        let exited = events.iter().filter(|e| matches!(e, BackendEvent::Exited(_))).count();
        assert_eq!(exited, 1);
        assert!(output_text(&events).contains("order_b"));
        assert_channel_closed(&mut rx).await;
    }

    #[tokio::test]
    async fn terminal_use_after_exit_is_error() {
        let (tx, mut rx) = channel(256);
        let mut backend = TerminalFactory.open(&command_params("echo done"), tx).unwrap();
        collect_until_exited(&mut rx).await;

        assert!(matches!(backend.write(b"x"), Err(BackendError::Io(_))));
        assert!(matches!(backend.resize(80, 24), Err(BackendError::Io(_))));
        assert_eq!(backend.size(), Some((120, 30)));
        assert!(backend.close().is_ok());
        assert!(backend.close().is_ok());
    }

    #[tokio::test]
    async fn terminal_drop_kills_child() {
        let (tx, mut rx) = channel(256);
        let backend = TerminalFactory.open(&json!({ "program": SHELL }), tx).unwrap();
        drop(backend);
        let events = collect_until_exited(&mut rx).await;
        assert!(matches!(events.last(), Some(BackendEvent::Exited(_))));
        assert_channel_closed(&mut rx).await;
    }

    /* 接收端消失后，读线程与 waiter 都必须退出并放掉各自持有的 Sender。
     * WeakSender 不占用引用计数，upgrade 失败就证明所有强引用(两个线程里的 Sender)都已释放 */
    #[tokio::test]
    async fn terminal_receiver_dropped_stops_quietly() {
        let (tx, rx) = channel(1);
        let weak = tx.downgrade();
        let mut backend = TerminalFactory.open(&command_params(TWO_ECHOS), tx).unwrap();
        drop(rx);

        timeout(LIMIT, async {
            while weak.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("threads still hold the event sender after the receiver was dropped");

        assert!(backend.close().is_ok());
    }

    /* 读线程与 waiter(兜底)竞争发 Exited：无论谁先到，都只能有一个 Exited，并且它之后不再有 Output */
    #[test]
    fn exit_gate_sends_exited_once_and_drops_later_output() {
        for _ in 0..50 {
            let (tx, mut rx) = channel(1024);
            let gate = Arc::new(ExitGate::new());

            let reader = {
                let (tx, gate) = (tx.clone(), Arc::clone(&gate));
                thread::spawn(move || {
                    for i in 0..100u8 {
                        gate.send_output(&tx, vec![i]);
                    }
                    gate.send_exited(&tx, Some(1));
                    for i in 0..100u8 {
                        gate.send_output(&tx, vec![i]);
                    }
                })
            };
            let waiter = {
                let (tx, gate) = (tx.clone(), Arc::clone(&gate));
                thread::spawn(move || gate.send_exited(&tx, Some(2)))
            };
            drop(tx);
            reader.join().unwrap();
            waiter.join().unwrap();

            let mut events = Vec::new();
            while let Some(event) = rx.blocking_recv() {
                events.push(event);
            }
            let exited: Vec<usize> = events
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(e, BackendEvent::Exited(_)))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(exited.len(), 1, "events: {events:?}");
            assert_eq!(exited[0], events.len() - 1, "Output after Exited: {events:?}");
        }
    }

    /* 读线程卡住(done 一直不断开)时，waiter 超时后必须代发 Exited，并且不会和读线程重复 */
    #[test]
    fn finish_exit_falls_back_when_reader_stuck() {
        let (tx, mut rx) = channel(8);
        let gate = ExitGate::new();
        let (done_tx, done_rx) = std_mpsc::channel::<()>();

        finish_exit(&done_rx, Duration::from_millis(50), &tx, &gate, Some(7));
        gate.send_exited(&tx, Some(9));
        drop((tx, done_tx));

        assert_eq!(rx.blocking_recv(), Some(BackendEvent::Exited(Some(7))));
        assert_eq!(rx.blocking_recv(), None);
    }

    /* 读线程正占着发送锁(慢消费者背压)时，waiter 兜底不能抢发 Exited，否则读线程后面的输出会被丢弃。
     * 等读线程自己发完 Exited 后，waiter 不再补发 */
    #[test]
    fn finish_exit_waits_while_reader_is_sending() {
        let (tx, mut rx) = channel(8);
        let gate = Arc::new(ExitGate::new());
        let (done_tx, done_rx) = std_mpsc::channel::<()>();

        let waiter = {
            let (tx, gate) = (tx.clone(), Arc::clone(&gate));
            thread::spawn(move || finish_exit(&done_rx, Duration::from_millis(30), &tx, &gate, Some(2)))
        };

        let guard = gate.send_lock.lock().unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(
            !gate.sent.load(Ordering::Acquire),
            "waiter sent Exited while the reader held the lock"
        );
        assert!(
            rx.try_recv().is_err(),
            "waiter sent Exited while the reader held the lock"
        );
        drop(guard);

        /* 锁释放后读线程与 waiter 谁先发都可以，但只能发一次 */
        gate.send_exited(&tx, Some(1));
        drop(done_tx);
        waiter.join().unwrap();
        drop(tx);

        let mut exited = 0;
        while let Some(event) = rx.blocking_recv() {
            assert!(matches!(event, BackendEvent::Exited(_)), "unexpected event: {event:?}");
            exited += 1;
        }
        assert_eq!(exited, 1);
    }

    /* 读线程已经正常结束(done 断开)时，waiter 不能再发 Exited */
    #[test]
    fn finish_exit_stays_silent_when_reader_finished() {
        let (tx, mut rx) = channel(8);
        let gate = ExitGate::new();
        let (done_tx, done_rx) = std_mpsc::channel::<()>();
        drop(done_tx);

        finish_exit(&done_rx, Duration::from_secs(5), &tx, &gate, Some(7));
        drop(tx);

        assert_eq!(rx.blocking_recv(), None);
    }

    /* close 要自己释放 master，不依赖子进程退出：释放后 resize 返回 exited */
    #[tokio::test]
    async fn terminal_close_releases_master() {
        let (tx, mut rx) = channel(256);
        let mut backend = TerminalFactory.open(&json!({ "program": SHELL }), tx).unwrap();
        backend.close().unwrap();

        timeout(LIMIT, async {
            while backend.resize(90, 20).is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("master was not released by close");
        assert!(matches!(backend.resize(90, 20), Err(BackendError::Io(_))));

        let events = collect_until_exited(&mut rx).await;
        assert!(matches!(events.last(), Some(BackendEvent::Exited(_))));
        assert_channel_closed(&mut rx).await;
    }

    #[tokio::test]
    async fn terminal_invalid_params() {
        let factory = TerminalFactory;
        for params in [
            json!({ "cols": 0 }),
            json!({ "rows": 0 }),
            json!({ "cols": "x" }),
            json!({ "args": "not-an-array" }),
            json!({ "env": { "A": 1 } }),
            json!("not-an-object"),
        ] {
            let (tx, _rx) = channel(256);
            let err = factory.open(&params, tx).err();
            assert!(
                matches!(err, Some(BackendError::InvalidParams(_))),
                "params {params}: {err:?}"
            );
        }
    }

    #[test]
    fn terminal_dedupe_key_is_none() {
        assert_eq!(TerminalFactory.dedupe_key(&json!({})), Ok(None));
    }
}
