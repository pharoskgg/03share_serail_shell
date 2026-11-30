/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   attach 命令：把用户自己的终端变成会话的 human 客户端，逻辑与 crossterm 外壳分离便于测试
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 * @warning
 */

use std::io::{IsTerminal, Write};

use anyhow::{anyhow, bail};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::client::{default_client_name, hello_for, ClientError, CoreClient};
use crate::paths;
use crate::permission::Role;
use crate::protocol::{RequestBody, FRAME_OUTPUT, FRAME_REPLAY, FRAME_SNAPSHOT};

/* 脱离前缀键 Ctrl+]，即 0x1d；选它是因为几乎没有程序会用到 */
const DETACH_PREFIX: u8 = 0x1d;
/* 写入被拒绝时给本地终端的提示；raw 模式下换行必须是 \r\n */
const INPUT_DISABLED_NOTICE: &[u8] = b"\r\n[sharecore: input disabled]\r\n";
/* 清屏并回到左上角；快照代表完整屏幕，先清掉旧内容才不会和它叠在一起 */
const CLEAR_SCREEN: &[u8] = b"\x1b[H\x1b[2J";
/* 输入通道容量；读线程是阻塞读，满了就背压到它，不丢事件 */
const INPUT_CAPACITY: usize = 256;
/* 一次合并写入的字节上限；达到后先发出去，剩下的留给下一轮，单个请求不会无限变大 */
const MAX_BATCH_BYTES: usize = 4096;

/* 本地终端产生的输入事件；与 crossterm 的 Event 分开，测试里可以直接构造 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(KeyEvent),
    Paste(String),
    Resize(u16, u16),
}

/* 脱离状态机的输出动作 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachAction {
    /* 把这些字节发给会话 */
    Send(Vec<u8>),
    /* 脱离 */
    Detach,
    /* 什么都不做 */
    Nothing,
}

/* 脱离状态机：Ctrl+] 后再按 d 脱离 */
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetachState {
    #[default]
    Idle,
    Armed,
}

impl DetachState {
    /**
     * @brief  喂入一次按键对应的字节
     * @param[in] key_bytes  key_to_bytes 的结果
     * @return 需要执行的动作
     */
    pub fn feed(&mut self, key_bytes: &[u8]) -> DetachAction {
        if !self.disarm() {
            if key_bytes == [DETACH_PREFIX] {
                *self = DetachState::Armed;
                return DetachAction::Nothing;
            }
            return DetachAction::Send(key_bytes.to_vec());
        }
        /* 已按过前缀：无论接下来是什么都解除待定，被扣住的 0x1d 不能丢 */
        if key_bytes == b"d" {
            DetachAction::Detach
        } else if key_bytes == [DETACH_PREFIX] {
            DetachAction::Send(vec![DETACH_PREFIX])
        } else {
            let mut bytes = vec![DETACH_PREFIX];
            bytes.extend_from_slice(key_bytes);
            DetachAction::Send(bytes)
        }
    }

    /**
     * @brief  取消待定状态
     * @return 之前处于 Armed 为 true；此时被扣住的 0x1d 需要由调用方补发
     */
    pub fn disarm(&mut self) -> bool {
        std::mem::replace(self, DetachState::Idle) == DetachState::Armed
    }
}

/* run_attach 的结束原因 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachEnd {
    Detached,
    SessionEnded(String),
    InputClosed,
}

/**
 * @brief  把按键转成发给会话的字节
 * @param[in] ev  crossterm 按键事件
 * @return 字节；Release 事件和没有对应序列的按键为 None
 */
pub fn key_to_bytes(ev: &KeyEvent) -> Option<Vec<u8>> {
    /* 开了增强键盘协议的终端会额外上报 Release，照单发送会让每个字符出现两次 */
    if ev.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);
    let mut bytes: Vec<u8> = match ev.code {
        KeyCode::Char(c) if ctrl => vec![ctrl_byte(c)?],
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::F(n) => function_key(n)?,
        _ => return None,
    };
    /* Alt 组合在终端里约定为 ESC 前缀 */
    if alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

/* Ctrl+字符对应的控制字节。Ctrl+] 在 Windows 上报告为 Char(']')，传统 Unix 终端里 0x1d 被报告为 Char('5')；
 * '5' 的映射只在 Unix 生效，Windows 上 Ctrl+5 是另一个键，不能让它触发脱离前缀 */
fn ctrl_byte(c: char) -> Option<u8> {
    #[cfg(unix)]
    if c == '5' {
        return Some(DETACH_PREFIX);
    }
    match c {
        'a'..='z' | 'A'..='Z' => Some(c as u8 & 0x1f),
        ']' => Some(DETACH_PREFIX),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        ' ' | '@' => Some(0),
        _ => None,
    }
}

/* F1 到 F4 用 SS3，F5 起用 CSI ~，与 xterm 一致 */
fn function_key(n: u8) -> Option<Vec<u8>> {
    let seq: &[u8] = match n {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        _ => return None,
    };
    Some(seq.to_vec())
}

/* 在 ListSessions 的结果里按 id 或名字找会话 */
fn find_session<'a>(result: &'a Value, key: &str) -> Option<&'a Value> {
    let numeric = key.parse::<u64>().ok();
    result["sessions"]
        .as_array()?
        .iter()
        .find(|s| (numeric.is_some() && s["id"].as_u64() == numeric) || s["name"].as_str() == Some(key))
}

/* 写一个二进制帧并立刻 flush；快照代表整屏，所以先清屏 */
fn write_frame(out: &mut (dyn Write + Send), ty: u8, data: &[u8]) -> std::io::Result<()> {
    match ty {
        FRAME_SNAPSHOT => {
            out.write_all(CLEAR_SCREEN)?;
            out.write_all(data)?;
        }
        FRAME_REPLAY | FRAME_OUTPUT => out.write_all(data)?,
        _ => {}
    }
    out.flush()
}

/* 结束前把已经到达的帧写完；事件与帧来自同一个读任务，事件可见时它之前的帧一定已在队列里 */
fn drain_frames(
    frames: &mut mpsc::UnboundedReceiver<(u32, u8, Vec<u8>)>,
    sub: u32,
    out: &mut (dyn Write + Send),
) -> std::io::Result<()> {
    while let Ok((frame_sub, ty, data)) = frames.try_recv() {
        if frame_sub == sub {
            write_frame(out, ty, &data)?;
        }
    }
    Ok(())
}

/* 发送输入；被拒绝只提示一行并继续，会话刚被关闭(not_found)视为已结束，其他错误向上返回。
 * 返回 true 表示会话已经不存在 */
async fn send_write(
    client: &CoreClient,
    session: &str,
    data: Vec<u8>,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<bool> {
    match client
        .request(RequestBody::Write {
            session: session.to_string(),
            data,
        })
        .await
    {
        Ok(_) => Ok(false),
        Err(ClientError::Core { code, .. }) if code == "input_disabled" || code == "readonly" => {
            out.write_all(INPUT_DISABLED_NOTICE)?;
            out.flush()?;
            Ok(false)
        }
        /* 用户正敲键盘时会话被别人关掉很常见，不应表现为错误退出 */
        Err(ClientError::Core { code, .. }) if code == "not_found" => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/* 发 continue；没有暂停时它什么也不做。返回 true 表示会话已经不存在 */
async fn continue_session(client: &CoreClient, session: &str) -> anyhow::Result<bool> {
    match client
        .request(RequestBody::Continue {
            session: session.to_string(),
        })
        .await
    {
        Ok(_) => Ok(false),
        Err(ClientError::Core { code, .. }) if code == "not_found" => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/* 事件丢失后的重新同步：本连接的广播溢出(Lagged)和 core 发来的 events_lagged 共用。
 * 丢掉的事件里可能有本会话的 session_closed，也可能有 paused，所以先重新列出会话，
 * 还在就补一个 continue(没暂停时无害)。返回 true 表示会话已经不存在 */
async fn resync(client: &CoreClient, session: &str) -> anyhow::Result<bool> {
    let listing = client.request(RequestBody::ListSessions).await?;
    if find_session(&listing, session).is_none() {
        return Ok(true);
    }
    continue_session(client, session).await
}

/* 取下一个输入；上一批被扣下的非按键事件优先。carry.take 是同步完成的，所以在 select 里被丢弃也不会丢事件 */
async fn next_input(carry: &mut Option<InputEvent>, inputs: &mut mpsc::Receiver<InputEvent>) -> Option<InputEvent> {
    if let Some(event) = carry.take() {
        return Some(event);
    }
    inputs.recv().await
}

/* 把队列里已经到达的连续按键合并成一次写入，粘贴大段文本或按住按键时不会一键一个请求。
 * 顺序严格保持：遇到非按键事件就扣下放进 carry，遇到脱离就停，批量字节达到上限也停。
 * 返回(要写入的字节, 是否要脱离) */
fn collect_keys(
    first: KeyEvent,
    detach: &mut DetachState,
    inputs: &mut mpsc::Receiver<InputEvent>,
    carry: &mut Option<InputEvent>,
) -> (Vec<u8>, bool) {
    let mut batch = Vec::new();
    let mut current = first;
    loop {
        if let Some(bytes) = key_to_bytes(&current) {
            match detach.feed(&bytes) {
                DetachAction::Nothing => {}
                DetachAction::Detach => return (batch, true),
                DetachAction::Send(data) => batch.extend_from_slice(&data),
            }
        }
        if batch.len() >= MAX_BATCH_BYTES {
            break;
        }
        match inputs.try_recv() {
            Ok(InputEvent::Key(next)) => current = next,
            Ok(other) => {
                *carry = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
    (batch, false)
}

/* 发送尺寸；失败不影响 attach，连接真的断了会由帧通道关闭体现 */
async fn send_resize(client: &CoreClient, session: &str, cols: u16, rows: u16) {
    let _ = client
        .request(RequestBody::Resize {
            session: session.to_string(),
            cols,
            rows,
        })
        .await;
}

/* 事件对本会话意味着什么 */
#[derive(Debug, PartialEq, Eq)]
enum EventAction {
    Ignore,
    Continue,
    /* core 丢了本连接的事件，需要重新列出会话确认状态 */
    Relist,
    End(String),
}

fn classify_event(event: &Value, id: u64) -> EventAction {
    match event["event"].as_str() {
        Some("events_lagged") => EventAction::Relist,
        /* paused 的会话字段叫 session，其余事件叫 id */
        Some("paused") if event["session"].as_u64() == Some(id) => EventAction::Continue,
        Some("session_closed") if event["id"].as_u64() == Some(id) => {
            EventAction::End(event["reason"].as_str().unwrap_or("closed").to_string())
        }
        Some("exited") if event["id"].as_u64() == Some(id) => EventAction::End(match event["code"].as_i64() {
            Some(code) => format!("exited code={code}"),
            None => "exited".to_string(),
        }),
        _ => EventAction::Ignore,
    }
}

/**
 * @brief  attach 的主循环
 * @param[in] client        已连接的客户端
 * @param[in] session       会话 id 或名字
 * @param[in] readonly      只读时不写入、不调整尺寸
 * @param[in] inputs        本地输入事件
 * @param[in] out           本地终端输出
 * @param[in] initial_size  本地终端当前尺寸
 * @return 结束原因；会话不存在时错误信息含 not_found
 */
pub async fn run_attach(
    client: &mut CoreClient,
    session: &str,
    readonly: bool,
    inputs: mpsc::Receiver<InputEvent>,
    out: &mut (dyn Write + Send),
    initial_size: Option<(u16, u16)>,
) -> anyhow::Result<AttachEnd> {
    let mut inputs = inputs;
    let listing = client.request(RequestBody::ListSessions).await?;
    let info = find_session(&listing, session).ok_or_else(|| anyhow!("not_found: session {session} not found"))?;
    let id = info["id"]
        .as_u64()
        .ok_or_else(|| anyhow!("session {session} has no id"))?;
    let key = id.to_string();
    let has_size = !info["size"].is_null();

    /* 谁最后设置尺寸用谁的：attach 时先按本地尺寸设一次；只读客户端不改会话尺寸 */
    if let (true, false, Some((cols, rows))) = (has_size, readonly, initial_size) {
        send_resize(client, &key, cols, rows).await;
    }

    /* 先取帧通道、先订阅事件，再 Subscribe，这样应答之后的帧和事件一个都不会漏 */
    let mut frames = client
        .take_frames()
        .ok_or_else(|| anyhow!("frame receiver already taken"))?;
    let mut events = client.events();
    let subscribed = client.request(RequestBody::Subscribe { session: key.clone() }).await?;
    let sub = subscribed["sub"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| anyhow!("subscribe result has no sub"))?;

    let mut detach = DetachState::default();
    /* 批量合并时被扣下的非按键事件，下一轮最先处理，保证与按键的相对顺序不变 */
    let mut carry: Option<InputEvent> = None;
    loop {
        /* biased 且帧在前：已到达的输出先于结束事件和键盘输入写到屏幕 */
        tokio::select! {
            biased;
            frame = frames.recv() => match frame {
                Some((frame_sub, ty, data)) => {
                    /* 别的 sub(已被替换的旧订阅)的帧直接忽略 */
                    if frame_sub == sub {
                        write_frame(out, ty, &data)?;
                    }
                }
                None => return Ok(AttachEnd::SessionEnded("connection closed".to_string())),
            },
            event = events.recv() => match event {
                Ok(event) => match classify_event(&event, id) {
                    EventAction::Ignore => {}
                    EventAction::Continue => {
                        if continue_session(client, &key).await? {
                            drain_frames(&mut frames, sub, out)?;
                            return Ok(AttachEnd::SessionEnded("gone".to_string()));
                        }
                    }
                    EventAction::Relist => {
                        if resync(client, &key).await? {
                            drain_frames(&mut frames, sub, out)?;
                            return Ok(AttachEnd::SessionEnded("gone".to_string()));
                        }
                    }
                    EventAction::End(reason) => {
                        drain_frames(&mut frames, sub, out)?;
                        return Ok(AttachEnd::SessionEnded(reason));
                    }
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if resync(client, &key).await? {
                        drain_frames(&mut frames, sub, out)?;
                        return Ok(AttachEnd::SessionEnded("gone".to_string()));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Ok(AttachEnd::SessionEnded("connection closed".to_string()));
                }
            },
            input = next_input(&mut carry, &mut inputs) => match input {
                None => return Ok(AttachEnd::InputClosed),
                Some(InputEvent::Key(first)) => {
                    /* 只读时也要经过状态机，脱离键才有效；字节照常合并，只是最后不写 */
                    let (bytes, do_detach) = collect_keys(first, &mut detach, &mut inputs, &mut carry);
                    if !readonly && !bytes.is_empty() && send_write(client, &key, bytes, out).await? {
                        drain_frames(&mut frames, sub, out)?;
                        return Ok(AttachEnd::SessionEnded("gone".to_string()));
                    }
                    if do_detach {
                        /* 脱离前的字节已经先发出；连接即将关闭，取消订阅失败也无所谓 */
                        let _ = client.request(RequestBody::Unsubscribe { session: key.clone() }).await;
                        return Ok(AttachEnd::Detached);
                    }
                }
                Some(InputEvent::Paste(text)) => {
                    /* 粘贴紧跟在 Ctrl+] 之后时，被扣住的 0x1d 要和粘贴内容一起发出 */
                    let mut bytes = if detach.disarm() { vec![DETACH_PREFIX] } else { Vec::new() };
                    bytes.extend_from_slice(text.as_bytes());
                    if !readonly && send_write(client, &key, bytes, out).await? {
                        drain_frames(&mut frames, sub, out)?;
                        return Ok(AttachEnd::SessionEnded("gone".to_string()));
                    }
                }
                Some(InputEvent::Resize(cols, rows)) => {
                    if has_size && !readonly {
                        send_resize(client, &key, cols, rows).await;
                    }
                }
            },
        }
    }
}

/* 终端模式的 RAII 守卫：任何退出路径(错误、panic)都恢复终端 */
struct TerminalGuard {
    paste: bool,
}

impl TerminalGuard {
    fn enable() -> anyhow::Result<TerminalGuard> {
        crossterm::terminal::enable_raw_mode()?;
        /* 先构造守卫再做后续步骤，后面失败时 Drop 也会恢复 raw mode */
        let mut guard = TerminalGuard { paste: false };
        /* Windows 控制台输入不是 VT 流，crossterm 的 Windows 后端不会解析括号粘贴；
         * 若在那里开启，终端发来的 ESC[200~ 会被当作按键原样发给会话，所以只在 Unix 开启 */
        #[cfg(unix)]
        {
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste)?;
            guard.paste = true;
        }
        #[cfg(not(unix))]
        {
            guard.paste = false;
        }
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.paste {
            let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
        }
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/* 阻塞读线程：crossterm::event::read 无法被打断，所以线程随进程退出而结束 */
fn input_loop(tx: mpsc::Sender<InputEvent>) {
    while let Ok(event) = crossterm::event::read() {
        let item = match event {
            Event::Key(key) => InputEvent::Key(key),
            Event::Paste(text) => InputEvent::Paste(text),
            Event::Resize(cols, rows) => InputEvent::Resize(cols, rows),
            _ => continue,
        };
        if tx.blocking_send(item).is_err() {
            break;
        }
    }
}

/**
 * @brief  attach 子命令：把本地终端接到会话上，直到脱离、会话结束或输入关闭
 * @param[in] session   会话 id 或名字
 * @param[in] readonly  只读：只看不写，也不改尺寸
 * @param[in] name      客户端名，缺省为本机用户名
 * @return 失败为错误；脱离、会话结束都是成功
 */
pub async fn attach_cmd(session: String, readonly: bool, name: Option<String>) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("attach requires a terminal");
    }
    /* 只读也在握手里声明，让 core 同样拒绝写入，不只靠本地丢弃 */
    let hello = hello_for(Role::Human, name.unwrap_or_else(default_client_name), readonly);
    let mut client = CoreClient::connect(&paths::home(), hello, true).await?;

    /* 同时启用 Windows 控制台的 VT 输出处理，会话输出里的转义序列才能被解释 */
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        bail!("this console does not support ANSI escape sequences");
    }

    let size = crossterm::terminal::size().ok();
    let end = {
        let _guard = TerminalGuard::enable()?;
        let (tx, rx) = mpsc::channel(INPUT_CAPACITY);
        std::thread::spawn(move || input_loop(tx));
        let mut out = std::io::stdout();
        run_attach(&mut client, &session, readonly, rx, &mut out, size).await
    };
    client.close().await;
    match end? {
        AttachEnd::Detached => println!("\n[detached]"),
        AttachEnd::SessionEnded(reason) => println!("\n[session ended: {reason}]"),
        AttachEnd::InputClosed => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn key_to_bytes_printable() {
        assert_eq!(key_to_bytes(&press(KeyCode::Char('a'))), Some(b"a".to_vec()));
        assert_eq!(
            key_to_bytes(&press(KeyCode::Char('中'))),
            Some("中".as_bytes().to_vec())
        );
    }

    #[test]
    fn key_to_bytes_enter_and_editing() {
        assert_eq!(key_to_bytes(&press(KeyCode::Enter)), Some(b"\r".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Backspace)), Some(vec![0x7f]));
        assert_eq!(key_to_bytes(&press(KeyCode::Tab)), Some(b"\t".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Esc)), Some(vec![0x1b]));
        assert_eq!(key_to_bytes(&press(KeyCode::Delete)), Some(b"\x1b[3~".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::PageUp)), Some(b"\x1b[5~".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::PageDown)), Some(b"\x1b[6~".to_vec()));
    }

    #[test]
    fn key_to_bytes_ctrl_letters() {
        assert_eq!(key_to_bytes(&ctrl('c')), Some(vec![0x03]));
        assert_eq!(key_to_bytes(&ctrl('C')), Some(vec![0x03]));
        assert_eq!(key_to_bytes(&ctrl('a')), Some(vec![0x01]));
    }

    #[test]
    fn key_to_bytes_ctrl_bracket() {
        /* Windows 报告 Char(']')，Unix 的传统终端把 0x1d 报告成 Char('5') */
        assert_eq!(key_to_bytes(&ctrl(']')), Some(vec![0x1d]));
    }

    #[cfg(unix)]
    #[test]
    fn key_to_bytes_ctrl_five_is_detach_prefix_on_unix() {
        assert_eq!(key_to_bytes(&ctrl('5')), Some(vec![0x1d]));
    }

    #[cfg(windows)]
    #[test]
    fn key_to_bytes_ctrl_five_does_not_arm_detach_on_windows() {
        assert_eq!(key_to_bytes(&ctrl('5')), None);
    }

    #[test]
    fn classify_event_maps_wire_events() {
        let lagged = serde_json::json!({"type": "event", "event": "events_lagged", "missed": 12});
        assert_eq!(classify_event(&lagged, 1), EventAction::Relist);
        let paused = serde_json::json!({"type": "event", "event": "paused", "session": 1});
        assert_eq!(classify_event(&paused, 1), EventAction::Continue);
        let closed = serde_json::json!({"type": "event", "event": "session_closed", "id": 1, "reason": "exited"});
        assert_eq!(classify_event(&closed, 1), EventAction::End("exited".to_string()));
        let exited = serde_json::json!({"type": "event", "event": "exited", "id": 1, "code": 3});
        assert_eq!(
            classify_event(&exited, 1),
            EventAction::End("exited code=3".to_string())
        );
    }

    #[test]
    fn classify_event_ignores_other_sessions() {
        let closed = serde_json::json!({"type": "event", "event": "session_closed", "id": 2, "reason": "x"});
        assert_eq!(classify_event(&closed, 1), EventAction::Ignore);
        let exited = serde_json::json!({"type": "event", "event": "exited", "id": 2, "code": 0});
        assert_eq!(classify_event(&exited, 1), EventAction::Ignore);
        let paused = serde_json::json!({"type": "event", "event": "paused", "session": 2});
        assert_eq!(classify_event(&paused, 1), EventAction::Ignore);
    }

    #[test]
    fn collect_keys_merges_in_order_and_stops_at_non_key() {
        let (tx, mut rx) = mpsc::channel(16);
        for c in "bc".chars() {
            tx.try_send(InputEvent::Key(press(KeyCode::Char(c)))).unwrap();
        }
        tx.try_send(InputEvent::Resize(80, 24)).unwrap();
        tx.try_send(InputEvent::Key(press(KeyCode::Char('z')))).unwrap();
        let mut detach = DetachState::default();
        let mut carry = None;
        let (bytes, do_detach) = collect_keys(press(KeyCode::Char('a')), &mut detach, &mut rx, &mut carry);
        assert_eq!(bytes, b"abc");
        assert!(!do_detach);
        assert_eq!(carry, Some(InputEvent::Resize(80, 24)));
        /* 被扣下的事件之后的按键仍留在通道里，没有被越过 */
        assert_eq!(rx.try_recv().unwrap(), InputEvent::Key(press(KeyCode::Char('z'))));
    }

    #[test]
    fn collect_keys_sends_bytes_before_detach() {
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send(InputEvent::Key(press(KeyCode::Char('y')))).unwrap();
        tx.try_send(InputEvent::Key(ctrl(']'))).unwrap();
        tx.try_send(InputEvent::Key(press(KeyCode::Char('d')))).unwrap();
        tx.try_send(InputEvent::Key(press(KeyCode::Char('n')))).unwrap();
        let mut detach = DetachState::default();
        let mut carry = None;
        let (bytes, do_detach) = collect_keys(press(KeyCode::Char('x')), &mut detach, &mut rx, &mut carry);
        assert_eq!(bytes, b"xy");
        assert!(do_detach);
        assert_eq!(rx.try_recv().unwrap(), InputEvent::Key(press(KeyCode::Char('n'))));
    }

    #[test]
    fn collect_keys_caps_batch_size() {
        let (tx, mut rx) = mpsc::channel(MAX_BATCH_BYTES + 16);
        for _ in 0..MAX_BATCH_BYTES + 8 {
            tx.try_send(InputEvent::Key(press(KeyCode::Char('q')))).unwrap();
        }
        let mut detach = DetachState::default();
        let mut carry = None;
        let (bytes, _) = collect_keys(press(KeyCode::Char('q')), &mut detach, &mut rx, &mut carry);
        assert_eq!(bytes.len(), MAX_BATCH_BYTES);
        assert!(rx.try_recv().is_ok(), "the rest stays queued for the next round");
    }

    #[test]
    fn key_to_bytes_arrows_and_home_end() {
        assert_eq!(key_to_bytes(&press(KeyCode::Up)), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Down)), Some(b"\x1b[B".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Right)), Some(b"\x1b[C".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Left)), Some(b"\x1b[D".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::Home)), Some(b"\x1b[H".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::End)), Some(b"\x1b[F".to_vec()));
    }

    #[test]
    fn key_to_bytes_function_keys() {
        assert_eq!(key_to_bytes(&press(KeyCode::F(1))), Some(b"\x1bOP".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::F(4))), Some(b"\x1bOS".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::F(5))), Some(b"\x1b[15~".to_vec()));
        assert_eq!(key_to_bytes(&press(KeyCode::F(12))), Some(b"\x1b[24~".to_vec()));
    }

    #[test]
    fn key_to_bytes_alt_prefixes_escape() {
        let ev = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(key_to_bytes(&ev), Some(b"\x1bx".to_vec()));
    }

    #[test]
    fn key_to_bytes_release_is_ignored_repeat_is_kept() {
        let release = KeyEvent::new_with_kind(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(key_to_bytes(&release), None);
        let repeat = KeyEvent::new_with_kind(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(key_to_bytes(&repeat), Some(b"a".to_vec()));
    }

    #[test]
    fn detach_state_machine() {
        let mut s = DetachState::default();
        assert_eq!(s.feed(&[0x1d]), DetachAction::Nothing);
        assert_eq!(s.feed(b"d"), DetachAction::Detach);

        let mut s = DetachState::default();
        assert_eq!(s.feed(&[0x1d]), DetachAction::Nothing);
        assert_eq!(s.feed(&[0x1d]), DetachAction::Send(vec![0x1d]));

        let mut s = DetachState::default();
        assert_eq!(s.feed(&[0x1d]), DetachAction::Nothing);
        assert_eq!(s.feed(b"x"), DetachAction::Send(vec![0x1d, b'x']));
    }

    #[test]
    fn detach_state_returns_to_idle_after_every_outcome() {
        let mut s = DetachState::default();
        assert_eq!(s.feed(b"d"), DetachAction::Send(b"d".to_vec()));
        s.feed(&[0x1d]);
        s.feed(b"x");
        /* 上一轮已经解除待定，此时的 d 只是普通字符 */
        assert_eq!(s.feed(b"d"), DetachAction::Send(b"d".to_vec()));
        s.feed(&[0x1d]);
        s.feed(&[0x1d]);
        assert_eq!(s.feed(b"d"), DetachAction::Send(b"d".to_vec()));
    }

    #[test]
    fn detach_state_disarm_reports_pending_prefix() {
        let mut s = DetachState::default();
        assert!(!s.disarm());
        s.feed(&[0x1d]);
        assert!(s.disarm());
        assert!(!s.disarm());
        assert_eq!(s.feed(b"d"), DetachAction::Send(b"d".to_vec()));
    }

    #[test]
    fn detach_state_passes_multibyte_sequences_through() {
        let mut s = DetachState::default();
        assert_eq!(s.feed(b"\x1b[A"), DetachAction::Send(b"\x1b[A".to_vec()));
        s.feed(&[0x1d]);
        assert_eq!(s.feed(b"\x1b[A"), DetachAction::Send(b"\x1d\x1b[A".to_vec()));
    }
}
