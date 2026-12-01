/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   单个 WebSocket 连接：握手检查、hello、按序处理请求、订阅转发与事件推送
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::forward::{forward, snapshot_type, Ctl, ForwardSpec, Outbound};
use super::web_client::{self, WebClientConfig};
use super::Shared;
use crate::backend::serial::list_ports;
use crate::permission::{check_permission, ClientInfo, CoreError, Op};
use crate::protocol::{
    core_error_response, create_session_result, empty_result, encode_frame, error_response, event_message,
    export_log_result, history_result, list_sessions_result, ok_response, parse_request, screen_result,
    serial_ports_result, subscribe_result, validate_hello, wait_result, ClientHello, RequestBody, ServerWelcome,
    PROTOCOL_VERSION,
};
use crate::session::queue::OutQueue;
use crate::session::{Manager, Session};

/* 握手(HTTP 升级加 hello)的时限；连上却什么都不发的客户端不能一直占着连接 */
pub const HELLO_TIMEOUT_SECS: u64 = 10;
/* 出站通道容量；有界是流控的关键，写不出去时上游会等待而不是无限缓存 */
pub const OUTBOUND_CAP: usize = 256;
/* read_history 未给 max 时的上限 */
pub const HISTORY_READ_DEFAULT: usize = 1024 * 1024;
/* read_history 的 max 上限；一个响应是一整条 JSON，太大会长时间占住出站通道 */
pub const HISTORY_READ_MAX: usize = 4 * 1024 * 1024;
/* 控制通道只承载 continue，重复的 continue 合并即可 */
const CTL_CAP: usize = 4;
/* hello 失败后等写任务把错误发出去的时限 */
const CLOSE_FLUSH_SECS: u64 = 2;

/* 进程内唯一的连接 id，从 1 开始 */
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/* 句柄被丢弃时中止任务；连接任务被 abort 时它派生的任务也要一起结束，否则写任务会留住 socket */
struct TaskGuard(JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/* 一个订阅的连接侧状态 */
struct SubState {
    /* 当前 sub id；只用于调试输出，帧头里的 sub 由转发任务自己持有 */
    #[allow(dead_code)]
    sub: u32,
    ctl: mpsc::Sender<Ctl>,
    task: JoinHandle<()>,
}

/* 已握手连接的状态；Drop 时取消全部订阅，连接无论怎样结束都不会在会话里留下订阅者 */
struct Conn {
    shared: Arc<Shared>,
    manager: Arc<Manager>,
    client: ClientInfo,
    remote: bool,
    out: mpsc::Sender<Outbound>,
    subs: HashMap<u32, SubState>,
    next_sub: u32,
    waits: JoinSet<()>,
    events: Option<TaskGuard>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        for (session_id, state) in self.subs.drain() {
            state.task.abort();
            if let Some(session) = self.manager.find(&session_id.to_string()) {
                session.unsubscribe(self.client.conn_id);
            }
        }
        self.waits.abort_all();
        self.events.take();
        self.manager.discard_client_pending_input(self.client.conn_id);
    }
}

/* 握手回调：只接受 /v1；带 Origin 且不在允许列表的(浏览器页面)一律 403 */
fn check_handshake(req: &Request, allowed_origins: &[String], require_origin: bool) -> Result<(), StatusCode> {
    if req.uri().path() != "/v1" {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut origins = req.headers().get_all("origin").iter();
    let Some(origin) = origins.next() else {
        return if require_origin {
            Err(StatusCode::FORBIDDEN)
        } else {
            Ok(())
        };
    };
    if origins.next().is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let allowed = origin
        .to_str()
        .map(|o| allowed_origins.iter().any(|a| a == o))
        .unwrap_or(false);
    if !allowed {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn reject(status: StatusCode) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(status.canonical_reason().unwrap_or("rejected").to_string()));
    *resp.status_mut() = status;
    resp
}

/**
 * @brief  处理一个 TCP 连接直到它结束
 * @param[in] stream  已接受的 TCP 连接
 * @param[in] shared  服务共享状态
 */
pub async fn handle_connection(stream: TcpStream, shared: Arc<Shared>) {
    handle_connection_inner(stream, shared, None).await;
}

#[derive(Clone)]
struct RemoteConnection {
    config: WebClientConfig,
    origin: String,
    shutdown: watch::Receiver<bool>,
}

pub(super) async fn handle_web_connection(
    stream: TcpStream,
    shared: Arc<Shared>,
    config: WebClientConfig,
    origin: String,
    shutdown: watch::Receiver<bool>,
) {
    handle_connection_inner(
        stream,
        shared,
        Some(RemoteConnection {
            config,
            origin,
            shutdown,
        }),
    )
    .await;
}

async fn handle_connection_inner(stream: TcpStream, shared: Arc<Shared>, remote: Option<RemoteConnection>) {
    let origins = remote
        .as_ref()
        .map(|access| vec![access.origin.clone()])
        .unwrap_or_else(|| shared.allowed_origins.clone());
    /* 回调的返回类型由 tungstenite 规定，Err 只能是完整的 HTTP 响应，无法按 clippy 建议装箱 */
    #[allow(clippy::result_large_err)]
    let require_origin = remote.is_some();
    let callback = move |req: &Request, resp: Response| {
        check_handshake(req, &origins, require_origin)
            .map(|_| resp)
            .map_err(reject)
    };
    let ws = match timeout(
        Duration::from_secs(HELLO_TIMEOUT_SECS),
        tokio_tungstenite::accept_hdr_async(stream, callback),
    )
    .await
    {
        Ok(Ok(ws)) => ws,
        _ => return,
    };
    let (sink, mut incoming) = ws.split();
    let (out, out_rx) = mpsc::channel(OUTBOUND_CAP);
    let mut writer = TaskGuard(tokio::spawn(write_loop(sink, out_rx)));
    let mut shutdown = shared.shutdown.subscribe();

    /* 还没握手完成的连接没有排队的应答可送，收到退出信号直接结束，不让它拖住 core 退出 */
    let hello = tokio::select! {
        result = timeout(Duration::from_secs(HELLO_TIMEOUT_SECS), read_hello(&mut incoming)) => result,
        _ = wait_shutdown(&mut shutdown) => return,
    };
    let mut hello = match hello {
        Ok(Some(Ok(hello))) => hello,
        Ok(None) => return,
        Ok(Some(Err(e))) => return reject_hello(&out, &mut writer, &e).await,
        Err(_) => {
            let e = CoreError::BadRequest("hello timeout".into());
            return reject_hello(&out, &mut writer, &e).await;
        }
    };

    if let Some(access) = &remote {
        if access.config.require_authentication && !valid_remote_token(&hello, &access.config) {
            let e = CoreError::BadRequest("invalid authentication".into());
            return reject_hello(&out, &mut writer, &e).await;
        }
        /* 网页端只能使用 Human 身份，避免远程客户端伪装成 AI */
        hello.role = crate::permission::Role::Human;
    } else if matches!(&hello.auth, Some(auth) if !auth.is_null()) {
        let e = CoreError::BadRequest("auth not supported for local clients".into());
        return reject_hello(&out, &mut writer, &e).await;
    }

    let client = ClientInfo {
        conn_id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
        name: hello.name,
        role: hello.role,
        readonly: hello.readonly,
    };
    let welcome = ServerWelcome {
        version: PROTOCOL_VERSION,
        conn_id: client.conn_id,
        server_pid: std::process::id(),
    };
    let welcome = serde_json::to_string(&welcome).unwrap_or_default();
    if out.send(Outbound::Text(welcome)).await.is_err() {
        return;
    }
    /* 事件任务在 welcome 入队之后才启动，客户端收到的第一条消息一定是 welcome */
    let events = TaskGuard(tokio::spawn(event_loop(shared.manager.events(), out.clone())));
    let mut conn = Conn {
        shared: Arc::clone(&shared),
        manager: Arc::clone(&shared.manager),
        client,
        remote: remote.is_some(),
        out,
        subs: HashMap::new(),
        next_sub: 1,
        waits: JoinSet::new(),
        events: Some(events),
    };

    let mut draining = false;
    loop {
        /* 回收已结束的 wait 任务，长连接上 JoinSet 才不会无限增长 */
        while conn.waits.try_join_next().is_some() {}
        tokio::select! {
            /* select 的分支体在被选中后一定跑完，所以收到退出信号时正在处理的请求会先把应答入队 */
            _ = wait_shutdown(&mut shutdown) => {
                draining = true;
                break;
            }
            _ = wait_remote_shutdown(&remote) => break,
            msg = incoming.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    if !conn.on_text(&text).await {
                        break;
                    }
                }
                Some(Ok(Message::Binary(_))) => {
                    let e = CoreError::BadRequest("binary messages are not accepted".into());
                    if !conn.push_text(error_response(None, e.code(), &e.to_string())).await {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                /* ping/pong 由 tungstenite 自动应答 */
                Some(Ok(_)) => {}
            },
            /* 写任务结束说明 socket 已不可写，连接到此为止 */
            _ = &mut writer.0 => break,
        }
    }
    if draining {
        conn.drain(&mut writer).await;
    }
}

async fn wait_remote_shutdown(remote: &Option<RemoteConnection>) {
    if let Some(access) = remote {
        let mut shutdown = access.shutdown.clone();
        wait_shutdown(&mut shutdown).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn valid_remote_token(hello: &ClientHello, config: &WebClientConfig) -> bool {
    let Some(provided) = hello.auth.as_ref().and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(expected) = config.token_sha256.as_deref() else {
        return false;
    };
    let digest = sha256_hex(provided.as_bytes());
    constant_time_equal(digest.as_bytes(), expected.as_bytes())
}

pub(crate) fn sha256_hex(value: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value);
    format!("{digest:x}")
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= usize::from(*left.get(index).unwrap_or(&0) ^ *right.get(index).unwrap_or(&0));
    }
    difference == 0
}

/* 等到服务发出退出信号；信号已经发出时立即返回。
 * 取值的 Ref 在语句末尾就丢弃，不跨越 await，future 才能保持 Send */
async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/* hello 失败：发错误、发关闭，再给写任务一点时间把它们写出去 */
async fn reject_hello(out: &mpsc::Sender<Outbound>, writer: &mut TaskGuard, e: &CoreError) {
    let _ = out
        .send(Outbound::Text(error_response(None, e.code(), &e.to_string())))
        .await;
    let _ = out.send(Outbound::Close).await;
    let _ = timeout(Duration::from_secs(CLOSE_FLUSH_SECS), &mut writer.0).await;
}

/* 读取首条文本消息并校验；连接在此之前结束返回 None */
async fn read_hello<S>(incoming: &mut S) -> Option<Result<ClientHello, CoreError>>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    loop {
        match incoming.next().await? {
            Ok(Message::Text(text)) => {
                let hello = serde_json::from_str::<ClientHello>(&text)
                    .map_err(|e| CoreError::BadRequest(format!("expected hello: {e}")))
                    .and_then(|h| validate_hello(&h).map(|_| h));
                return Some(hello);
            }
            Ok(Message::Binary(_)) => return Some(Err(CoreError::BadRequest("expected hello".into()))),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

/* 唯一持有 WebSocket 发送端的任务；帧写进 socket 之后才 done，OutQueue 统计的是真正未发出的字节 */
async fn write_loop<S>(mut sink: S, mut rx: mpsc::Receiver<Outbound>)
where
    S: Sink<Message> + Unpin,
{
    while let Some(item) = rx.recv().await {
        match item {
            Outbound::Text(text) => {
                if sink.send(Message::Text(text)).await.is_err() {
                    return;
                }
            }
            Outbound::Frame { data, ack } => {
                if sink.send(Message::Binary(data)).await.is_err() {
                    return;
                }
                if let Some((queue, n)) = ack {
                    queue.done(n);
                }
            }
            Outbound::Close => {
                let _ = sink.close().await;
                return;
            }
        }
    }
}

/* 把广播事件转发给本连接；落后时告诉客户端丢了多少条，让它自己 list_sessions 重新同步 */
async fn event_loop(mut events: broadcast::Receiver<crate::session::CoreEvent>, out: mpsc::Sender<Outbound>) {
    loop {
        let text = match events.recv().await {
            Ok(ev) => event_message(&ev),
            Err(broadcast::error::RecvError::Lagged(n)) => {
                format!(r#"{{"type":"event","event":"events_lagged","missed":{n}}}"#)
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if out.send(Outbound::Text(text)).await.is_err() {
            return;
        }
    }
}

impl Conn {
    /* 服务退出时先停掉订阅转发和事件推送。会话全部结束时，先送出已唤醒的 wait 应答，再发关闭帧。
     * 客户端不读数据时写任务会卡住，由服务端的 SHUTDOWN_DRAIN_MS 超时中止兜底 */
    async fn drain(&mut self, writer: &mut TaskGuard) {
        for state in self.subs.values() {
            state.task.abort();
        }
        self.events.take();
        if *self.manager.session_count_watch().borrow() == 0 {
            while self.waits.join_next().await.is_some() {}
        } else {
            self.waits.abort_all();
        }
        if self.out.send(Outbound::Close).await.is_ok() {
            let _ = (&mut writer.0).await;
        }
    }

    async fn push_text(&self, text: String) -> bool {
        self.out.send(Outbound::Text(text)).await.is_ok()
    }

    fn find(&self, key: &str) -> Result<Arc<Session>, CoreError> {
        self.manager.find(key).ok_or(CoreError::NotFound)
    }

    /* 处理一条请求；返回 false 表示出站通道已关闭，连接应结束 */
    async fn on_text(&mut self, text: &str) -> bool {
        let req = match parse_request(text) {
            Ok(req) => req,
            Err(e) => return self.push_text(error_response(e.id, "bad_request", &e.message)).await,
        };
        let id = req.id;
        match self.dispatch(id, req.body).await {
            Some(Ok(result)) => self.push_text(ok_response(id, result)).await,
            Some(Err(e)) => self.push_text(core_error_response(id, &e)).await,
            /* subscribe 与 wait 已自行发出应答 */
            None => true,
        }
    }

    /* 同一连接的请求在这里依次 await，保证两次 write 按到达顺序进入设备；只有 wait 另起任务 */
    async fn dispatch(&mut self, id: u64, body: RequestBody) -> Option<Result<Value, CoreError>> {
        let c = &self.client;
        let result = match body {
            RequestBody::ListSessions => Ok(list_sessions_result(&self.manager.list())),
            RequestBody::CreateSession { kind, name, params } => self
                .manager
                .create(c, &kind, name, params)
                .await
                .map(|(info, existing)| create_session_result(&info, existing)),
            RequestBody::CloseSession { session } => self.manager.close(c, &session).await.map(|_| empty_result()),
            RequestBody::Subscribe { session } => {
                return match self.subscribe(id, &session).await {
                    Ok(()) => None,
                    Err(e) => Some(Err(e)),
                };
            }
            RequestBody::Unsubscribe { session } => self.find(&session).map(|s| {
                s.unsubscribe(c.conn_id);
                if let Some(state) = self.subs.remove(&s.info().id) {
                    state.task.abort();
                }
                empty_result()
            }),
            RequestBody::Continue { session } => self.find(&session).map(|s| {
                if let Some(state) = self.subs.get(&s.info().id) {
                    /* 通道满说明已有 continue 在排队，再发一个也只会被忽略 */
                    let _ = state.ctl.try_send(Ctl::Continue);
                }
                empty_result()
            }),
            RequestBody::Write { session, data } => match self.find(&session) {
                Ok(s) => s.write(c, &data).await.map(|_| empty_result()),
                Err(e) => Err(e),
            },
            RequestBody::Resize { session, cols, rows } => match self.find(&session) {
                Ok(s) => s.resize(c, cols, rows).await.map(|_| empty_result()),
                Err(e) => Err(e),
            },
            RequestBody::SetInput { session, enabled } => self
                .find(&session)
                .and_then(|s| s.set_input(c, enabled))
                .map(|_| empty_result()),
            RequestBody::Screen { session } => self.find(&session).and_then(|s| {
                let (text, cols, rows, cursor) = s.screen_text().ok_or(CoreError::Unsupported)?;
                Ok(screen_result(&text, cols, rows, cursor))
            }),
            RequestBody::ReadHistory { session, since, max } => self.find(&session).map(|s| {
                let max = max.unwrap_or(HISTORY_READ_DEFAULT).min(HISTORY_READ_MAX);
                history_result(&s.read_since(since, max))
            }),
            RequestBody::Wait {
                session,
                since,
                cond,
                timeout_ms,
                read_max,
            } => {
                return match check_permission(c, Op::Read).and_then(|_| self.find(&session)) {
                    Ok(s) => {
                        let out = self.out.clone();
                        self.waits.spawn(async move {
                            let text = match s.wait(since, cond, Duration::from_millis(timeout_ms)).await {
                                Ok(outcome) => {
                                    let mut result = wait_result(&outcome);
                                    if let Some(max) = read_max {
                                        /* 即使会话已经移出会话表，这个等待任务仍持有它。 */
                                        let (history, state) = s.read_with_state(since, max.min(HISTORY_READ_MAX));
                                        result["history"] = history_result(&history);
                                        result["state"] = serde_json::json!(state);
                                        result["next"] = serde_json::json!(history.next);
                                    }
                                    ok_response(id, result)
                                }
                                Err(e) => core_error_response(id, &e),
                            };
                            let _ = out.send(Outbound::Text(text)).await;
                        });
                        None
                    }
                    Err(e) => Some(Err(e)),
                };
            }
            RequestBody::ListSerialPorts => {
                /* 枚举串口会查询系统设备表，可能较慢，不能占住 runtime 线程 */
                let ports = tokio::task::spawn_blocking(list_ports).await.unwrap_or_default();
                Ok(serial_ports_result(&ports))
            }
            RequestBody::ExportLog {
                session,
                format,
                include_timestamp,
                include_actor,
            } => match check_permission(c, Op::Export) {
                Ok(()) => match self.find(&session) {
                    Ok(s) => {
                        export_log(
                            s.info().log_path,
                            format,
                            crate::log::ExportOptions {
                                include_timestamp,
                                include_actor,
                            },
                        )
                        .await
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            },
            RequestBody::ConfigureWebClient {
                enabled,
                require_authentication,
                token_sha256,
            } => {
                if self.remote || c.role != crate::permission::Role::Human {
                    Err(CoreError::Unsupported)
                } else {
                    match check_permission(c, Op::SetInput) {
                        Ok(()) => {
                            configure_web_client(&self.shared, enabled, require_authentication, token_sha256).await
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            RequestBody::WebClientStatus => serde_json::to_value(self.shared.web_status.borrow().clone())
                .map_err(|error| CoreError::Io(format!("encode Web client status: {error}"))),
        };
        Some(result)
    }

    /* 订阅：先发 ok，再发快照，最后才启动转发任务；在此之前的新输出留在 rx 里，所以不丢不重 */
    async fn subscribe(&mut self, id: u64, key: &str) -> Result<(), CoreError> {
        check_permission(&self.client, Op::Read)?;
        let session = self.find(key)?;
        let info = session.info();
        if let Some(old) = self.subs.remove(&info.id) {
            old.task.abort();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let queue = OutQueue::new();
        let conn_id = self.client.conn_id;
        let snapshot = session.subscribe(conn_id, tx, Arc::clone(&queue));
        let sub = self.next_sub;
        self.next_sub += 1;
        let snapshot_ty = snapshot_type(info.size.is_some());

        let ok = self.push_text(ok_response(id, subscribe_result(sub, info.id))).await
            && self
                .out
                .send(Outbound::Frame {
                    data: encode_frame(sub, snapshot_ty, &snapshot),
                    ack: None,
                })
                .await
                .is_ok();
        if !ok {
            /* 出站通道已关闭，连接正在结束；不留下订阅者 */
            session.unsubscribe(conn_id);
            return Ok(());
        }

        let (ctl_tx, ctl_rx) = mpsc::channel(CTL_CAP);
        let spec = ForwardSpec {
            sub,
            session_id: info.id,
            snapshot_ty,
            queue,
        };
        let resume_session = Arc::clone(&session);
        let task = tokio::spawn(forward(spec, rx, ctl_rx, self.out.clone(), move || {
            resume_session.resume(conn_id)
        }));
        self.subs.insert(info.id, SubState { sub, ctl: ctl_tx, task });
        Ok(())
    }
}

async fn configure_web_client(
    shared: &Arc<Shared>,
    enabled: bool,
    require_authentication: bool,
    token_sha256: Option<String>,
) -> Result<Value, CoreError> {
    let _config_guard = shared.web_config_lock.lock().await;
    let config = if !enabled {
        WebClientConfig::default()
    } else if require_authentication {
        let digest =
            token_sha256.filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let Some(token_sha256) = digest else {
            return Err(CoreError::InvalidParams("认证令牌摘要无效".into()));
        };
        WebClientConfig {
            enabled: true,
            require_authentication: true,
            token_sha256: Some(token_sha256.to_ascii_lowercase()),
        }
    } else {
        WebClientConfig {
            enabled: true,
            require_authentication: false,
            token_sha256: None,
        }
    };

    let previous = shared.web_config.borrow().clone();
    let changed = previous.config != config;

    /* 禁用或收紧认证时先切换运行状态；持久化失败也不能让旧的宽松 listener 继续服务。 */
    let restrictive = changed
        && (!config.enabled
            || (previous.config.enabled
                && config.require_authentication
                && (!previous.config.require_authentication || previous.config.token_sha256 != config.token_sha256)));
    let mut revision = previous.revision;
    if restrictive {
        revision = previous.revision.saturating_add(1);
        shared.web_config.send_replace(web_client::WebClientSnapshot {
            config: config.clone(),
            revision,
        });
    }

    let home = shared.home.clone();
    let to_save = config.clone();
    let save_result = tokio::task::spawn_blocking(move || web_client::save_config(&home, &to_save))
        .await
        .map_err(|error| CoreError::Io(format!("save Web client config: {error}")))?
        .map_err(|error| CoreError::Io(format!("save Web client config: {error}")));
    if let Err(error) = save_result {
        return Err(error);
    }

    if changed && !restrictive {
        revision = previous.revision.saturating_add(1);
        shared.web_config.send_replace(web_client::WebClientSnapshot {
            config: config.clone(),
            revision,
        });
    }
    let mut applied = shared.web_applied_revision.subscribe();
    timeout(
        Duration::from_secs(15),
        applied.wait_for(|applied| *applied >= revision),
    )
    .await
    .map_err(|_| CoreError::Io("等待局域网网页服务应用配置超时".into()))?
    .map_err(|error| CoreError::Io(format!("等待局域网网页服务应用配置失败：{error}")))?;
    Ok(serde_json::json!({
        "enabled": config.enabled,
        "require_authentication": config.require_authentication
    }))
}

/* 日志可能很大，读文件与格式化放到 blocking 线程 */
async fn export_log(
    log_path: String,
    format: crate::log::ExportFormat,
    options: crate::log::ExportOptions,
) -> Result<Value, CoreError> {
    let content = tokio::task::spawn_blocking(move || {
        let mut buf = Vec::new();
        crate::log::export_with_options(Path::new(&log_path), format, options, &mut buf).map(|_| buf)
    })
    .await
    .map_err(|e| CoreError::Io(format!("export task failed: {e}")))?
    .map_err(|e| CoreError::Io(format!("export log: {e}")))?;
    Ok(export_log_result(format, &String::from_utf8_lossy(&content)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &str, origin: Option<&str>) -> Request {
        let mut b = Request::builder().uri(format!("ws://127.0.0.1{path}"));
        if let Some(o) = origin {
            b = b.header("Origin", o);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn handshake_rules() {
        let none: Vec<String> = Vec::new();
        assert!(check_handshake(&request("/v1", None), &none, false).is_ok());
        assert_eq!(
            check_handshake(&request("/v2", None), &none, false),
            Err(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            check_handshake(&request("/v1", Some("http://evil.example")), &none, false),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(reject(StatusCode::FORBIDDEN).status(), StatusCode::FORBIDDEN);
        let allowed = vec!["http://ok.example".to_string()];
        assert!(check_handshake(&request("/v1", Some("http://ok.example")), &allowed, false).is_ok());
        assert_eq!(
            check_handshake(&request("/v1", None), &allowed, true),
            Err(StatusCode::FORBIDDEN)
        );
    }
}
