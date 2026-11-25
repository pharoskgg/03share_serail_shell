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

/* master 由后端与 waiter 线程共享：waiter 在子进程退出后 take 并释放它，ConPTY 才会让读端收到 EOF */
type MasterSlot = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

/* 写端由后端的 write 与读线程(回复 DSR)共用 */
type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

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
        let (code_tx, code_rx) = std_mpsc::channel::<Option<i32>>();

        let waiter_master = Arc::clone(&master);
        let waiter_exited = Arc::clone(&exited);
        thread::Builder::new()
            .name("terminal-waiter".to_string())
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                waiter_exited.store(true, Ordering::Release);
                /* 先出锁再释放：ConPTY 关闭可能阻塞，不能挡住 resize 的取锁 */
                let released = waiter_master.lock().ok().and_then(|mut slot| slot.take());
                drop(released);
                let _ = code_tx.send(code);
            })
            .map_err(|e| BackendError::Io(e.to_string()))?;

        thread::Builder::new()
            .name("terminal-reader".to_string())
            .spawn({
                let writer = Arc::clone(&writer);
                move || reader_loop(reader, writer, events, code_rx)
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
 * ConPTY 在子进程退出后不会自行给读端 EOF，要等 waiter 释放 master 才会 EOF，
 * 所以退出码由 waiter 通过 code_rx 交接，读线程读到 EOF 或错误后再发 Exited */
fn reader_loop(
    mut reader: Box<dyn Read + Send>,
    writer: SharedWriter,
    events: Sender<BackendEvent>,
    code_rx: std_mpsc::Receiver<Option<i32>>,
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
                if receiver_alive && events.blocking_send(BackendEvent::Output(chunk)).is_err() {
                    receiver_alive = false;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let code = code_rx.recv().unwrap_or(None);
    let _ = events.blocking_send(BackendEvent::Exited(code));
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

    /* kill 的错误被忽略：子进程可能已退出，而且 portable-pty 的 Windows kill 成功时也会返回 Err */
    fn close(&mut self) -> Result<(), BackendError> {
        if !self.closed {
            self.closed = true;
            let _ = self.killer.kill();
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
    use std::time::Duration;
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

    #[tokio::test]
    async fn terminal_receiver_dropped_stops_quietly() {
        let (tx, rx) = channel(1);
        let mut backend = TerminalFactory.open(&command_params(TWO_ECHOS), tx).unwrap();
        drop(rx);
        /* 读线程发现接收端消失后应安静退出，随后关闭仍然是 Ok */
        std::thread::sleep(Duration::from_millis(500));
        assert!(backend.close().is_ok());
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
