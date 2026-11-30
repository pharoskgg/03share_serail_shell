/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   core 客户端库：发现并连接 core（必要时自动拉起）、握手、请求应答关联、事件与二进制帧分发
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

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::paths::HOME_ENV;
use crate::permission::Role;
use crate::protocol::{decode_frame, ClientHello, Request, RequestBody, ServerWelcome, PROTOCOL_VERSION};
use crate::server::discovery;

/* 单次连接尝试的超时；core 只监听本机，正常情况下立即成功或立即被拒绝 */
pub const CONNECT_TIMEOUT_MS: u64 = 2000;
/* 自动拉起后轮询发现文件的间隔 */
pub const AUTOSTART_POLL_MS: u64 = 100;
/* 自动拉起后等待 core 就绪的总时限 */
pub const AUTOSTART_TIMEOUT_MS: u64 = 5000;
/* 等待 welcome 的时限；连上了不是 core 的端口时不能一直挂着 */
const HANDSHAKE_TIMEOUT_MS: u64 = 5000;
/* 事件广播通道容量；消费太慢的接收者会收到 Lagged，而不是拖住读任务 */
const EVENT_CAPACITY: usize = 1024;
/* close 等待 Close 帧发出的上限 */
const CLOSE_WAIT_MS: u64 = 1000;

/* Windows 子进程创建标志：CREATE_NO_WINDOW | DETACHED_PROCESS。
 * DETACHED_PROCESS 让 core 没有控制台，因此不随调用方的控制台关闭而结束，也不会弹窗；
 * 两者同时设置时 CREATE_NO_WINDOW 会被忽略，保留它只是为了意图明确 */
#[cfg(windows)]
const CORE_CREATION_FLAGS: u32 = 0x0800_0000 | 0x0000_0008;

/* Windows 句柄继承控制；std 的 CreateProcess 固定以 bInheritHandles=TRUE 创建子进程 */
#[cfg(windows)]
mod win_handles {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    /* HANDLE_FLAG_INHERIT */
    const HANDLE_FLAG_INHERIT: u32 = 1;
    /* INVALID_HANDLE_VALUE 即 -1 */
    const INVALID_HANDLE_VALUE: isize = -1;

    /* kernel32 已由 std 通过 GNU 导入库链接，这里只声明函数，不需要 raw-dylib */
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(h: *mut c_void, mask: u32, flags: u32) -> i32;
    }

    fn clear_inherit(handle: *mut c_void) {
        if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
            return;
        }
        /* SAFETY: 句柄来自 std 的标准流，在进程存活期间有效；SetHandleInformation 只修改该句柄的
         * 继承标志，不会释放或移动句柄，传入无效句柄时只是返回 0。失败不影响正确性，忽略返回值 */
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }

    /**
     * @brief  取消本进程 stdin、stdout、stderr 的可继承标志
     * @note   不取消的话，被拉起的 core 会继承管道写端，`sharecore ls | cat` 这类调用要等 core 退出才收到 EOF；
     *         CLI 自己从不需要把标准流交给子进程，所以事后也不恢复
     */
    pub fn clear_std_inherit() {
        clear_inherit(std::io::stdin().as_raw_handle());
        clear_inherit(std::io::stdout().as_raw_handle());
        clear_inherit(std::io::stderr().as_raw_handle());
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type FrameItem = (u32, u8, Vec<u8>);
type Responder = oneshot::Sender<Result<Value, ClientError>>;

/* 客户端错误：Core 是 core 返回的 error 应答，Io 是连接层面的失败 */
#[derive(thiserror::Error, Debug)]
pub enum ClientError {
    #[error("{code}: {message}")]
    Core { code: String, message: String },
    #[error("io error: {0}")]
    Io(String),
}

fn closed_error() -> ClientError {
    ClientError::Io("connection closed".to_string())
}

/* 读任务与请求方共享的状态 */
struct Shared {
    pending: Mutex<HashMap<u64, Responder>>,
    /* 读任务结束后置位；请求在登记后检查它，避免登记晚于清空而永远等不到应答 */
    closed: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Responder>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn complete(&self, id: u64, result: Result<Value, ClientError>) {
        let responder = self.lock().remove(&id);
        if let Some(tx) = responder {
            let _ = tx.send(result);
        }
    }

    /* 连接结束：先置位再清空，与 request 的“登记后检查”配合，任何时序下都不会漏掉等待者 */
    fn fail_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let drained: Vec<Responder> = self.lock().drain().map(|(_, tx)| tx).collect();
        for tx in drained {
            let _ = tx.send(Err(closed_error()));
        }
    }
}

/* 连接尝试的失败分类：Down 值得继续等待(core 还没起来)，Rejected 是 core 明确拒绝，重试没有意义 */
enum Attempt {
    Down(anyhow::Error),
    Rejected(anyhow::Error),
}

/* 与 core 的一条连接 */
pub struct CoreClient {
    conn_id: u64,
    server_pid: u32,
    next_id: AtomicU64,
    shared: Arc<Shared>,
    out: mpsc::UnboundedSender<Message>,
    events: broadcast::Sender<Value>,
    frames: Option<mpsc::UnboundedReceiver<FrameItem>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

/**
 * @brief  构造 hello 消息
 * @param[in] role      角色
 * @param[in] name      客户端名字，1 到 64 个字符
 * @param[in] readonly  是否只读
 * @return 使用当前协议版本的 hello
 */
pub fn hello_for(role: Role, name: String, readonly: bool) -> ClientHello {
    ClientHello {
        version: PROTOCOL_VERSION,
        name,
        role,
        readonly,
        auth: None,
    }
}

/**
 * @brief  默认客户端名：环境变量 USERNAME，其次 USER，都没有则为 "cli"
 * @return 客户端名；空值视为未设置，并截断到协议允许的 64 个字符
 */
pub fn default_client_name() -> String {
    let name = ["USERNAME", "USER"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "cli".to_string());
    name.chars().take(crate::protocol::MAX_NAME_CHARS).collect()
}

impl CoreClient {
    /**
     * @brief  连接 core；找不到可用的 core 且允许时，自动拉起一个
     * @param[in] home       core 的 home 目录，发现文件在 home/run/core.json
     * @param[in] hello      握手消息
     * @param[in] autostart  true 时以当前可执行文件加 `server` 参数拉起 core，因此调用方必须是 sharecore 本身
     * @return 已完成握手的连接；core 未运行且不允许拉起、拉起后超时、或被 core 拒绝时为错误
     */
    pub async fn connect(home: &Path, hello: ClientHello, autostart: bool) -> anyhow::Result<CoreClient> {
        let run_dir = home.join("run");
        let mut last_error = None;
        if let Some(found) = discovery::read(&run_dir) {
            match Self::try_connect(found.port, &hello).await {
                Ok(client) => return Ok(client),
                Err(Attempt::Rejected(e)) => return Err(e),
                Err(Attempt::Down(e)) => last_error = Some(e),
            }
        }
        if !autostart {
            return Err(match last_error {
                Some(e) => e.context("core is not running"),
                None => anyhow!("core is not running (no discovery file in {})", run_dir.display()),
            });
        }

        spawn_core(home)?;
        /* 两个客户端同时拉起时，落败的 server 进程会以 already running 退出，这里继续轮询即可，
         * 成功的标准是连上了 core，不关心是谁启动的 */
        let deadline = Instant::now() + Duration::from_millis(AUTOSTART_TIMEOUT_MS);
        loop {
            tokio::time::sleep(Duration::from_millis(AUTOSTART_POLL_MS)).await;
            if let Some(found) = discovery::read(&run_dir) {
                /* 最后一次尝试也受总时限约束，否则连接加握手最多还会多等 7 s */
                let remaining = deadline.saturating_duration_since(Instant::now());
                match timeout(remaining, Self::try_connect(found.port, &hello)).await {
                    Ok(Ok(client)) => return Ok(client),
                    Ok(Err(Attempt::Rejected(e))) => return Err(e),
                    Ok(Err(Attempt::Down(e))) => last_error = Some(e),
                    Err(_) => last_error = Some(anyhow!("connect to core timed out")),
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let reason = last_error.map_or_else(|| "no discovery file appeared".to_string(), |e| format!("{e:#}"));
        bail!("core did not become ready within {AUTOSTART_TIMEOUT_MS} ms: {reason}")
    }

    async fn try_connect(port: u16, hello: &ClientHello) -> Result<CoreClient, Attempt> {
        let url = format!("ws://127.0.0.1:{port}/v1");
        let mut ws = match timeout(Duration::from_millis(CONNECT_TIMEOUT_MS), connect_async(url.as_str())).await {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return Err(Attempt::Down(anyhow!("connect {url}: {e}"))),
            Err(_) => return Err(Attempt::Down(anyhow!("connect {url}: timed out"))),
        };
        let welcome = match timeout(Duration::from_millis(HANDSHAKE_TIMEOUT_MS), handshake(&mut ws, hello)).await {
            Ok(result) => result?,
            Err(_) => return Err(Attempt::Down(anyhow!("handshake with {url} timed out"))),
        };
        Ok(Self::start(ws, welcome))
    }

    fn start(ws: Ws, welcome: ServerWelcome) -> CoreClient {
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let (out, out_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (frames_tx, frames_rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(reader_loop(
            stream,
            Arc::clone(&shared),
            events.clone(),
            frames_tx,
            out.clone(),
        ));
        let writer = tokio::spawn(writer_loop(sink, out_rx, Arc::clone(&shared)));
        CoreClient {
            conn_id: welcome.conn_id,
            server_pid: welcome.server_pid,
            next_id: AtomicU64::new(1),
            shared,
            out,
            events,
            frames: Some(frames_rx),
            reader,
            writer,
        }
    }

    /**
     * @brief  发送请求并等待应答
     * @param[in] body  请求体，id 由客户端自动分配
     * @return core 应答里的 result；core 返回 error 为 ClientError::Core，连接断开为 ClientError::Io
     */
    pub async fn request(&self, body: RequestBody) -> Result<Value, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let text = serde_json::to_string(&Request { id, body })
            .map_err(|e| ClientError::Io(format!("encode request: {e}")))?;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.shared.lock();
            pending.insert(id, tx);
            if self.shared.closed.load(Ordering::SeqCst) {
                pending.remove(&id);
                return Err(closed_error());
            }
        }
        if self.out.send(Message::Text(text)).is_err() {
            self.shared.lock().remove(&id);
            return Err(closed_error());
        }
        rx.await.unwrap_or_else(|_| Err(closed_error()))
    }

    /**
     * @brief  订阅 core 推送的事件
     * @return 事件接收端，只能收到订阅之后到达的事件；消费太慢时会收到 Lagged
     */
    pub fn events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    /**
     * @brief  取走二进制帧接收端
     * @return (sub, 帧类型, 数据)的接收端；只能取一次，之后为 None
     */
    pub fn take_frames(&mut self) -> Option<mpsc::UnboundedReceiver<FrameItem>> {
        self.frames.take()
    }

    /**
     * @brief  本连接在 core 里的 id
     * @return welcome 里的 conn_id
     */
    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /* 同一个会话编号可在不同 core 进程中重复出现。 */
    pub(crate) fn server_pid(&self) -> u32 {
        self.server_pid
    }

    /**
     * @brief  发送 WebSocket Close 并结束后台任务
     */
    pub async fn close(mut self) {
        let _ = self.out.send(Message::Close(None));
        /* 写任务发完 Close 帧就会退出；限时等待，对端卡住时不拖住调用方 */
        let _ = timeout(Duration::from_millis(CLOSE_WAIT_MS), &mut self.writer).await;
    }
}

impl Drop for CoreClient {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/* 发 hello 并等 welcome；等待期间忽略 ping/pong */
async fn handshake(ws: &mut Ws, hello: &ClientHello) -> Result<ServerWelcome, Attempt> {
    let text = serde_json::to_string(hello).map_err(|e| Attempt::Rejected(anyhow!("encode hello: {e}")))?;
    ws.send(Message::Text(text))
        .await
        .map_err(|e| Attempt::Down(anyhow!("send hello: {e}")))?;
    loop {
        let message = match ws.next().await {
            Some(Ok(message)) => message,
            Some(Err(e)) => return Err(Attempt::Down(anyhow!("handshake: {e}"))),
            None => return Err(Attempt::Down(anyhow!("connection closed during handshake"))),
        };
        match message {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(&text)
                    .map_err(|e| Attempt::Down(anyhow!("handshake: invalid json from server: {e}")))?;
                return match value["type"].as_str() {
                    Some("welcome") => {
                        serde_json::from_value(value).map_err(|e| Attempt::Down(anyhow!("handshake: bad welcome: {e}")))
                    }
                    Some("error") => Err(Attempt::Rejected(anyhow!(
                        "{}: {}",
                        value["code"].as_str().unwrap_or("unknown"),
                        value["message"].as_str().unwrap_or("")
                    ))),
                    _ => Err(Attempt::Down(anyhow!("handshake: unexpected message from server"))),
                };
            }
            Message::Close(_) => return Err(Attempt::Down(anyhow!("connection closed during handshake"))),
            _ => {}
        }
    }
}

/* 读任务：应答按 id 交给等待者，事件进广播，二进制帧进帧通道；结束时让所有等待者失败 */
async fn reader_loop(
    mut stream: SplitStream<Ws>,
    shared: Arc<Shared>,
    events: broadcast::Sender<Value>,
    frames: mpsc::UnboundedSender<FrameItem>,
    out: mpsc::UnboundedSender<Message>,
) {
    while let Some(message) = stream.next().await {
        match message {
            Ok(Message::Text(text)) => route_text(&text, &shared, &events),
            Ok(Message::Binary(data)) => {
                /* 未知帧类型或过短的帧按协议忽略 */
                if let Some((sub, ty, payload)) = decode_frame(&data) {
                    let _ = frames.send((sub, ty, payload.to_vec()));
                }
            }
            /* 读写已拆开，库不会自动回 pong，需要经写任务回复，否则 core 的保活会判定我们已断开 */
            Ok(Message::Ping(payload)) => {
                let _ = out.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    shared.fail_all();
}

fn route_text(text: &str, shared: &Shared, events: &broadcast::Sender<Value>) {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    match value["type"].as_str() {
        /* 没有接收者时 send 返回错误，属正常情况 */
        Some("event") => {
            let _ = events.send(value);
        }
        Some("ok") => {
            if let Some(id) = value["id"].as_u64() {
                let result = value.get_mut("result").map(Value::take).unwrap_or(Value::Null);
                shared.complete(id, Ok(result));
            }
        }
        Some("error") => {
            if let Some(id) = value["id"].as_u64() {
                let code = value["code"].as_str().unwrap_or("unknown").to_string();
                let message = value["message"].as_str().unwrap_or("").to_string();
                shared.complete(id, Err(ClientError::Core { code, message }));
            }
        }
        _ => {}
    }
}

/* 写任务：所有出站消息串行化，发出 Close 或写失败后结束 */
async fn writer_loop(mut sink: SplitSink<Ws, Message>, mut rx: mpsc::UnboundedReceiver<Message>, shared: Arc<Shared>) {
    while let Some(message) = rx.recv().await {
        let is_close = matches!(message, Message::Close(_));
        if sink.send(message).await.is_err() {
            shared.fail_all();
            return;
        }
        if is_close {
            break;
        }
    }
    let _ = sink.close().await;
}

/* 拉起独立的后台 core：不等待、不继承标准流，脱离当前进程组，调用方退出后 core 仍然存活 */
fn spawn_core(home: &Path) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("locate the current executable")?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("server")
        .env(HOME_ENV, home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        win_handles::clear_std_inherit();
        command.creation_flags(CORE_CREATION_FLAGS);
    }
    /* Unix 不需要处理句柄继承：Stdio::null 会替换 fd 0 到 2，std 打开的其余 fd 都带 CLOEXEC */
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().context("start core process")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{encode_frame, FRAME_OUTPUT};
    use crate::server::{run_server, ServerOptions};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    const LIMIT: Duration = Duration::from_secs(10);

    fn test_hello() -> ClientHello {
        hello_for(Role::Human, "unit".to_string(), false)
    }

    /* 进程内启动真实 core，等到发现文件出现 */
    async fn start_real_core(home: &Path) -> JoinHandle<anyhow::Result<()>> {
        let handle = tokio::spawn(run_server(ServerOptions {
            home: home.to_path_buf(),
            port: 0,
            allowed_origins: Vec::new(),
            idle_exit: false,
        }));
        for _ in 0..100 {
            if discovery::read(&home.join("run")).is_some() {
                return handle;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("core.json did not appear");
    }

    /* 假 core：只监听并写发现文件，测试脚本自己决定如何应答 */
    async fn fake_listen(home: &Path) -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let run_dir = home.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        discovery::write(
            &run_dir,
            &discovery::Discovery::current(listener.local_addr().unwrap().port()),
        )
        .unwrap();
        listener
    }

    /* 接受一个连接并完成握手 */
    async fn fake_accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        assert!(hello.into_text().unwrap().contains("\"type\":\"hello\""));
        let welcome = ServerWelcome {
            version: PROTOCOL_VERSION,
            conn_id: 7,
            server_pid: 1,
        };
        ws.send(Message::Text(serde_json::to_string(&welcome).unwrap()))
            .await
            .unwrap();
        ws
    }

    #[tokio::test]
    async fn concurrent_requests_get_their_own_results() {
        let home = tempfile::tempdir().unwrap();
        let core = start_real_core(home.path()).await;
        let client = CoreClient::connect(home.path(), test_hello(), false).await.unwrap();

        let (sessions, ports) = timeout(LIMIT, async {
            tokio::join!(
                client.request(RequestBody::ListSessions),
                client.request(RequestBody::ListSerialPorts)
            )
        })
        .await
        .unwrap();
        assert!(sessions.unwrap()["sessions"].is_array());
        assert!(ports.unwrap()["ports"].is_array());
        assert!(client.conn_id() > 0);

        client.close().await;
        core.abort();
    }

    #[tokio::test]
    async fn error_response_maps_to_core_error() {
        let home = tempfile::tempdir().unwrap();
        let core = start_real_core(home.path()).await;
        let client = CoreClient::connect(home.path(), test_hello(), false).await.unwrap();

        let err = timeout(
            LIMIT,
            client.request(RequestBody::CloseSession {
                session: "nope".to_string(),
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        match &err {
            ClientError::Core { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(err.to_string().starts_with("not_found: "), "{err}");

        client.close().await;
        core.abort();
    }

    #[tokio::test]
    async fn pending_requests_fail_when_connection_drops() {
        let home = tempfile::tempdir().unwrap();
        let listener = fake_listen(home.path()).await;
        let server = tokio::spawn(async move {
            let mut ws = fake_accept(&listener).await;
            /* 收到请求后不应答，直接丢弃连接 */
            let _request = ws.next().await;
        });

        let client = CoreClient::connect(home.path(), test_hello(), false).await.unwrap();
        assert_eq!(client.conn_id(), 7);
        let first = timeout(LIMIT, client.request(RequestBody::ListSessions)).await.unwrap();
        assert!(
            matches!(&first, Err(ClientError::Io(m)) if m == "connection closed"),
            "{first:?}"
        );
        /* 连接结束之后再发请求也要立即失败，而不是永远等待 */
        let second = timeout(LIMIT, client.request(RequestBody::ListSessions)).await.unwrap();
        assert!(matches!(second, Err(ClientError::Io(_))));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn events_and_frames_are_routed_separately() {
        let home = tempfile::tempdir().unwrap();
        let listener = fake_listen(home.path()).await;
        let server = tokio::spawn(async move {
            let mut ws = fake_accept(&listener).await;
            let request: Value = serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
            let event = json!({"type": "event", "event": "resized", "id": 1, "cols": 100, "rows": 40});
            ws.send(Message::Text(event.to_string())).await.unwrap();
            ws.send(Message::Binary(encode_frame(5, FRAME_OUTPUT, b"abc")))
                .await
                .unwrap();
            /* 短于 5 字节的帧应被忽略 */
            ws.send(Message::Binary(vec![1, 2])).await.unwrap();
            let reply = json!({"id": request["id"], "type": "ok", "result": {"echo": true}});
            ws.send(Message::Text(reply.to_string())).await.unwrap();
            /* 保持连接直到客户端断开 */
            while ws.next().await.is_some() {}
        });

        let mut client = CoreClient::connect(home.path(), test_hello(), false).await.unwrap();
        let mut events = client.events();
        let mut frames = client.take_frames().unwrap();
        assert!(client.take_frames().is_none());

        let result = timeout(LIMIT, client.request(RequestBody::ListSessions))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, json!({"echo": true}));
        let event = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
        assert_eq!(event["event"], "resized");
        let frame = timeout(LIMIT, frames.recv()).await.unwrap().unwrap();
        assert_eq!(frame, (5, FRAME_OUTPUT, b"abc".to_vec()));
        assert!(frames.try_recv().is_err());

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_without_core_and_without_autostart_fails() {
        let home = tempfile::tempdir().unwrap();
        let err = CoreClient::connect(home.path(), test_hello(), false)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("not running"), "{err}");

        /* 发现文件指向没有监听的端口，同样视为未运行 */
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        let run_dir = home.path().join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        discovery::write(&run_dir, &discovery::Discovery::current(port)).unwrap();
        let err = CoreClient::connect(home.path(), test_hello(), false)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("not running"), "{err}");
    }

    #[tokio::test]
    async fn rejected_hello_reports_code_and_message() {
        let home = tempfile::tempdir().unwrap();
        let core = start_real_core(home.path()).await;
        let mut hello = test_hello();
        hello.version = 99;
        let err = CoreClient::connect(home.path(), hello, false).await.err().unwrap();
        assert!(err.to_string().starts_with("bad_request: "), "{err}");
        core.abort();
    }
}
