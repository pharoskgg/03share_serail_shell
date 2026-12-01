/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   MCP 接入层：stdio 上的 JSON-RPC 2.0 服务，以 ai 身份连接 core，把会话操作暴露为 MCP 工具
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

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;

use crate::client::{hello_for, ClientError, CoreClient};
use crate::log::ExportFormat;
use crate::paths;
use crate::permission::Role;
use crate::protocol::{RequestBody, MAX_NAME_CHARS};
use crate::session::WaitCond;
use crate::text::TextView;

/* initialize 没有带 protocolVersion 时回的版本 */
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/* read 的默认等待时限与上限；wait 在 core 里阻塞，上限避免一次调用把 AI 的整轮对话拖死 */
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
/* read 默认单次返回的字节数 */
const DEFAULT_MAX_BYTES: usize = 65_536;
/* quiet 条件缺省的静默时长 */
const DEFAULT_QUIET_MS: u64 = 500;
/* export_log 缺省最多返回的字符数；日志可能很大，整段塞进 AI 的上下文没有意义 */
const DEFAULT_MAX_CHARS: usize = 200_000;
/* MCP 串口文本写入是否默认追加回车；VS Code 会通过用户级 MCP 环境变量设置 */
const SERIAL_APPEND_ENTER_ENV: &str = "SHARECORE_SERIAL_APPEND_ENTER";
const DEFAULT_SERIAL_APPEND_ENTER: bool = true;
/* 历史缓冲丢弃了较早输出时加在文本前的提示 */
const TRUNCATED_NOTICE: &str = "[sharecore: 较早的输出已被历史缓冲丢弃]";

/* JSON-RPC 错误码 */
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/* 告诉 AI 这个服务是什么以及怎么用；MCP 客户端会把它放进系统提示 */
const INSTRUCTIONS: &str = "sharecore 为你提供可由人同时观看的终端和串口会话。用 open_session 创建会话，\
人可以用 `sharecore ls` 列出、用 `sharecore attach <name>` 实时查看并输入。\
read 只返回自上次 read 以来的新输出；执行命令后请优先用 read 的 wait 参数等待结果，不要反复轮询。";

/* 工具调用失败的两类：Params 对应 JSON-RPC 的 -32602，其余都是正常应答里的 isError */
#[derive(Debug)]
enum ToolFail {
    Params(String),
    Tool(String),
    Client(ClientError),
}

impl From<ClientError> for ToolFail {
    fn from(e: ClientError) -> Self {
        ToolFail::Client(e)
    }
}

/* 语义错误统一用 `invalid_params: ...` 的形式，与 core 的错误码风格一致 */
fn invalid(message: &str) -> ToolFail {
    ToolFail::Tool(format!("invalid_params: {message}"))
}

/* 一个已解析、已校验参数的工具调用 */
#[derive(Debug)]
enum ToolCall {
    ListSessions,
    Open {
        kind: String,
        name: Option<String>,
        params: Value,
    },
    Close {
        session: String,
    },
    Write {
        session: String,
        text: Option<String>,
        data_base64: Option<String>,
        enter: Option<bool>,
    },
    Read {
        session: String,
        wait: Option<WaitCond>,
        timeout_ms: u64,
        max_bytes: usize,
    },
    Screen {
        session: String,
    },
    SetInput {
        session: String,
        enabled: bool,
    },
    ListSerialPorts,
    Export {
        session: String,
        format: ExportFormat,
        max_chars: usize,
    },
}

/* 模型有时会把会话 id 当数字传，宽松接受数字和字符串 */
fn string_or_int<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Key {
        Text(String),
        Id(u64),
    }
    Ok(match Key::deserialize(d)? {
        Key::Text(s) => s,
        Key::Id(n) => n.to_string(),
    })
}

#[derive(Deserialize)]
struct SessionArgs {
    #[serde(deserialize_with = "string_or_int")]
    session: String,
}

#[derive(Deserialize)]
struct OpenArgs {
    kind: String,
    name: Option<String>,
    params: Option<Value>,
}

#[derive(Deserialize)]
struct WriteArgs {
    #[serde(deserialize_with = "string_or_int")]
    session: String,
    text: Option<String>,
    data_base64: Option<String>,
    enter: Option<bool>,
}

#[derive(Deserialize)]
struct WaitArgs {
    #[serde(rename = "type")]
    ty: String,
    ms: Option<u64>,
    pattern: Option<String>,
}

#[derive(Deserialize)]
struct ReadArgs {
    #[serde(deserialize_with = "string_or_int")]
    session: String,
    wait: Option<WaitArgs>,
    timeout_ms: Option<u64>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
struct SetInputArgs {
    #[serde(deserialize_with = "string_or_int")]
    session: String,
    enabled: bool,
}

#[derive(Deserialize)]
struct ExportArgs {
    #[serde(deserialize_with = "string_or_int")]
    session: String,
    format: Option<ExportFormat>,
    max_chars: Option<usize>,
}

fn parse_args<T: serde::de::DeserializeOwned>(tool: &str, args: &Value) -> Result<T, ToolFail> {
    serde_json::from_value(args.clone()).map_err(|e| ToolFail::Params(format!("invalid arguments for {tool}: {e}")))
}

/**
 * @brief  把 read 的 wait 参数映射为 core 的等待条件
 * @param[in] wait  工具参数里的 wait 对象
 * @return command_done / quiet(缺省 500 ms) / regex；类型未知或 regex 缺 pattern 为 Params 错误
 */
fn wait_cond(wait: &WaitArgs) -> Result<WaitCond, ToolFail> {
    match wait.ty.as_str() {
        "command_done" => Ok(WaitCond::CommandDone),
        "quiet" => Ok(WaitCond::Quiet {
            ms: wait.ms.unwrap_or(DEFAULT_QUIET_MS),
        }),
        "regex" => match &wait.pattern {
            Some(pattern) => Ok(WaitCond::Regex {
                pattern: pattern.clone(),
            }),
            None => Err(ToolFail::Params("wait.type regex requires pattern".into())),
        },
        other => Err(ToolFail::Params(format!(
            "unknown wait.type {other:?}, expected command_done, quiet or regex"
        ))),
    }
}

/**
 * @brief  组装 write 要发送的字节
 * @param[in] text         文本，按 UTF-8 发送
 * @param[in] data_base64  原始字节的 base64
 * @param[in] enter        为 true 时在末尾追加 `\r`
 * @return 要写入的字节；text 与 data_base64 必须且只能给一个，base64 非法时为语义错误
 */
fn build_write_data(text: Option<String>, data_base64: Option<String>, enter: bool) -> Result<Vec<u8>, ToolFail> {
    let mut data = match (text, data_base64) {
        (Some(text), None) => text.into_bytes(),
        (None, Some(encoded)) => STANDARD
            .decode(encoded.trim())
            .map_err(|e| invalid(&format!("data_base64 is not valid base64: {e}")))?,
        _ => return Err(invalid("give exactly one of text/data_base64")),
    };
    if enter {
        /* core 不转换换行；终端的回车键是 \r，不是 \n */
        data.push(b'\r');
    }
    Ok(data)
}

impl ToolCall {
    /**
     * @brief  从 tools/call 的 params 解析并校验一次工具调用
     * @param[in] params  tools/call 的 params，含 name 与 arguments
     * @return 工具调用；缺 name、未知工具、参数缺失或类型错误为 Params，text/data_base64 冲突为语义错误
     */
    fn from_params(params: &Value) -> Result<ToolCall, ToolFail> {
        let name = params["name"]
            .as_str()
            .ok_or_else(|| ToolFail::Params("missing tool name".into()))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err(ToolFail::Params("arguments must be an object".into())),
        };
        Self::parse(name, &args)
    }

    fn parse(name: &str, args: &Value) -> Result<ToolCall, ToolFail> {
        Ok(match name {
            "list_sessions" => ToolCall::ListSessions,
            "list_serial_ports" => ToolCall::ListSerialPorts,
            "open_session" => {
                let a: OpenArgs = parse_args(name, args)?;
                ToolCall::Open {
                    kind: a.kind,
                    name: a.name,
                    params: a.params.unwrap_or_else(|| json!({})),
                }
            }
            "close_session" => ToolCall::Close {
                session: parse_args::<SessionArgs>(name, args)?.session,
            },
            "screen" => ToolCall::Screen {
                session: parse_args::<SessionArgs>(name, args)?.session,
            },
            "write" => {
                let a: WriteArgs = parse_args(name, args)?;
                if a.text.is_some() == a.data_base64.is_some() {
                    return Err(invalid("give exactly one of text/data_base64"));
                }
                ToolCall::Write {
                    session: a.session,
                    text: a.text,
                    data_base64: a.data_base64,
                    enter: a.enter,
                }
            }
            "read" => {
                let a: ReadArgs = parse_args(name, args)?;
                ToolCall::Read {
                    wait: a.wait.as_ref().map(wait_cond).transpose()?,
                    timeout_ms: a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS),
                    max_bytes: a.max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1),
                    session: a.session,
                }
            }
            "set_input" => {
                let a: SetInputArgs = parse_args(name, args)?;
                ToolCall::SetInput {
                    session: a.session,
                    enabled: a.enabled,
                }
            }
            "export_log" => {
                let a: ExportArgs = parse_args(name, args)?;
                ToolCall::Export {
                    session: a.session,
                    format: a.format.unwrap_or_default(),
                    max_chars: a.max_chars.unwrap_or(DEFAULT_MAX_CHARS).max(1),
                }
            }
            other => return Err(ToolFail::Params(format!("unknown tool: {other}"))),
        })
    }

    /* 只重试查询。断线前的状态修改可能已经生效，重连后的会话编号也可能指向新会话。 */
    fn retry_safe(&self) -> bool {
        !matches!(
            self,
            ToolCall::Write { .. } | ToolCall::Open { .. } | ToolCall::Close { .. } | ToolCall::SetInput { .. }
        )
    }
}

/**
 * @brief  export_log 的截断：内容超长时保留尾部，因为最近的输出最有用
 * @param[in] content    导出内容
 * @param[in] max_chars  最多保留的字符数
 * @return 未超长时原样返回；否则为提示行加尾部，按字符边界截取，不会切开多字节字符
 */
fn truncate_tail(content: &str, max_chars: usize) -> String {
    let total = content.chars().count();
    if total <= max_chars {
        return content.to_string();
    }
    let dropped = total - max_chars;
    let start = content.char_indices().nth(dropped).map_or(content.len(), |(i, _)| i);
    format!("[sharecore: 已截断前 {dropped} 个字符]\n{}", &content[start..])
}

/* 每个会话的读取进度；偏移与文本视图必须一起前进，否则被拆开的 UTF-8 字符或转义序列会在两次 read 之间丢失 */
struct ReadState {
    offset: u64,
    view: TextView,
}

impl ReadState {
    fn new() -> Self {
        ReadState {
            offset: 0,
            view: TextView::new(),
        }
    }

    /**
     * @brief  把一段历史输出并入读取进度
     * @param[in] data       read_history 返回的原始字节
     * @param[in] next       core 给出的下一次读取偏移
     * @param[in] truncated  数据前部有缺口(被缓冲挤出或被 max 裁掉)
     * @param[in] flush      会话已结束且数据读尽，输出解码器里残留的不完整字节
     * @return 本次新增的可见文本；末尾被拆开的多字节字符留在视图里，等下一次再补全
     */
    fn apply(&mut self, data: &[u8], next: u64, truncated: bool, flush: bool) -> String {
        if truncated {
            /* 缺口之后的数据可能从字符或转义序列中间开始，沿用旧的解码状态只会产生乱码 */
            self.view = TextView::new();
        }
        let mut text = self.view.push(data);
        if flush {
            text.push_str(&self.view.finish());
        }
        self.offset = next;
        text
    }
}

/**
 * @brief  组装 read 的返回文本
 * @param[in] text       本次新增的可见文本
 * @param[in] truncated  是否有缺口
 * @param[in] footer     页脚 JSON
 * @return 可选的缺口提示、正文、页脚；页脚独占一行
 */
fn format_read(text: &str, truncated: bool, footer: &Value) -> String {
    let mut out = String::new();
    if truncated {
        out.push_str(TRUNCATED_NOTICE);
        out.push('\n');
    }
    out.push_str(text);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&footer.to_string());
    out
}

/* list_sessions 结果里本层关心的字段 */
struct SessionBrief {
    id: u32,
    name: String,
    kind: String,
    state: String,
    created_ms: Option<i64>,
}

/* core 重启后会从 1 重新分配编号，进程号也可能被操作系统复用。 */
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ReadKey {
    server_pid: u32,
    session_id: u32,
    created_ms: Option<i64>,
}

impl SessionBrief {
    fn read_key(&self, client: &CoreClient) -> ReadKey {
        ReadKey {
            server_pid: client.server_pid(),
            session_id: self.id,
            created_ms: self.created_ms,
        }
    }
}

fn parse_sessions(result: &Value) -> Vec<SessionBrief> {
    result["sessions"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|s| {
                    Some(SessionBrief {
                        id: u32::try_from(s["id"].as_u64()?).ok()?,
                        name: s["name"].as_str()?.to_string(),
                        kind: s["kind"].as_str().unwrap_or("unknown").to_string(),
                        state: s["state"].as_str().unwrap_or("unknown").to_string(),
                        created_ms: s["created_ms"].as_i64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/* 与 core 的 Manager::find 同序：先按十进制 id，再按名字 */
fn pick_session<'a>(list: &'a [SessionBrief], key: &str) -> Option<&'a SessionBrief> {
    if let Ok(id) = key.parse::<u32>() {
        if let Some(found) = list.iter().find(|s| s.id == id) {
            return Some(found);
        }
    }
    list.iter().find(|s| s.name == key)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

async fn list_sessions(client: &CoreClient) -> Result<Vec<SessionBrief>, ToolFail> {
    Ok(parse_sessions(&client.request(RequestBody::ListSessions).await?))
}

fn resolve_session<'a>(list: &'a [SessionBrief], key: &str) -> Result<&'a SessionBrief, ToolFail> {
    pick_session(list, key).ok_or_else(|| ToolFail::Tool(format!("not_found: no session {key:?}")))
}

/* 所有 tools/call 任务共享的状态 */
struct Server {
    name: String,
    home: PathBuf,
    serial_append_enter: bool,
    /* 懒连接；tokio 的锁允许持有它跨越连接过程，让并发的第一次调用只连一次 */
    conn: Mutex<Option<Arc<CoreClient>>>,
    reads: Mutex<HashMap<ReadKey, Arc<Mutex<ReadState>>>>,
}

impl Server {
    fn new(name: String) -> Server {
        let serial_append_enter = match std::env::var(SERIAL_APPEND_ENTER_ENV) {
            Ok(value) => match value.parse::<bool>() {
                Ok(enabled) => enabled,
                Err(_) => {
                    eprintln!("sharecore mcp: {SERIAL_APPEND_ENTER_ENV} 无效，使用默认值 true");
                    DEFAULT_SERIAL_APPEND_ENTER
                }
            },
            Err(_) => DEFAULT_SERIAL_APPEND_ENTER,
        };
        Server {
            name,
            home: paths::home(),
            serial_append_enter,
            conn: Mutex::new(None),
            reads: Mutex::new(HashMap::new()),
        }
    }

    /* 取得到 core 的连接，没有则连接，必要时拉起 core。 */
    async fn client(&self) -> Result<Arc<CoreClient>, ToolFail> {
        let mut guard = self.conn.lock().await;
        if let Some(client) = guard.as_ref() {
            return Ok(Arc::clone(client));
        }
        let hello = hello_for(Role::Ai, self.name.clone(), false);
        let client = CoreClient::connect(&self.home, hello, true)
            .await
            .map_err(|e| ToolFail::Tool(format!("core_unavailable: {e:#}")))?;
        let client = Arc::new(client);
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    /* 连接已断开：丢掉缓存的连接，下一次调用重连 */
    async fn invalidate(&self, dead: &Arc<CoreClient>) {
        let mut guard = self.conn.lock().await;
        if guard.as_ref().is_some_and(|c| Arc::ptr_eq(c, dead)) {
            *guard = None;
        }
    }

    async fn execute(&self, call: &ToolCall) -> Result<String, ToolFail> {
        let mut retried = false;
        loop {
            let client = self.client().await?;
            match self.run(&client, call).await {
                Err(ToolFail::Client(ClientError::Io(message))) => {
                    self.invalidate(&client).await;
                    if !retried && call.retry_safe() {
                        retried = true;
                        continue;
                    }
                    return Err(ToolFail::Client(ClientError::Io(message)));
                }
                other => return other,
            }
        }
    }

    async fn run(&self, client: &CoreClient, call: &ToolCall) -> Result<String, ToolFail> {
        match call {
            ToolCall::ListSessions => Ok(pretty(&client.request(RequestBody::ListSessions).await?)),
            ToolCall::ListSerialPorts => Ok(pretty(&client.request(RequestBody::ListSerialPorts).await?)),
            ToolCall::Open { kind, name, params } => {
                let result = client
                    .request(RequestBody::CreateSession {
                        kind: kind.clone(),
                        name: name.clone(),
                        params: params.clone(),
                    })
                    .await?;
                let shown = result["session"]["name"].as_str().unwrap_or("<name>");
                Ok(format!(
                    "{}\n人可以用 sharecore attach {shown} 实时查看",
                    pretty(&result)
                ))
            }
            ToolCall::Close { session } => {
                let list = list_sessions(client).await?;
                let session = resolve_session(&list, session)?;
                let id = session.id;
                client
                    .request(RequestBody::CloseSession {
                        session: id.to_string(),
                    })
                    .await?;
                self.reads.lock().await.remove(&session.read_key(client));
                Ok(format!("已关闭会话 {id}"))
            }
            ToolCall::Write {
                session,
                text,
                data_base64,
                enter,
            } => {
                let sessions = list_sessions(client).await?;
                let session_info = resolve_session(&sessions, session)?;
                let append_enter =
                    enter.unwrap_or(self.serial_append_enter && session_info.kind == "serial" && text.is_some());
                let data = build_write_data(text.clone(), data_base64.clone(), append_enter)?;
                client
                    .request(RequestBody::Write {
                        session: session_info.id.to_string(),
                        data: data.clone(),
                    })
                    .await?;
                Ok(pretty(&json!({ "written": data.len() })))
            }
            ToolCall::Screen { session } => {
                let result = client
                    .request(RequestBody::Screen {
                        session: session.clone(),
                    })
                    .await?;
                let footer = json!({"rows": result["rows"], "cols": result["cols"], "cursor": result["cursor"]});
                Ok(format!("{}\n{footer}", result["text"].as_str().unwrap_or("")))
            }
            ToolCall::SetInput { session, enabled } => {
                client
                    .request(RequestBody::SetInput {
                        session: session.clone(),
                        enabled: *enabled,
                    })
                    .await?;
                Ok(pretty(&json!({ "input_enabled": enabled })))
            }
            ToolCall::Export {
                session,
                format,
                max_chars,
            } => {
                let result = client
                    .request(RequestBody::ExportLog {
                        session: session.clone(),
                        format: *format,
                        include_timestamp: true,
                        include_actor: true,
                    })
                    .await?;
                Ok(truncate_tail(result["content"].as_str().unwrap_or(""), *max_chars))
            }
            ToolCall::Read {
                session,
                wait,
                timeout_ms,
                max_bytes,
            } => self.read(client, session, wait.as_ref(), *timeout_ms, *max_bytes).await,
        }
    }

    async fn read(
        &self,
        client: &CoreClient,
        session: &str,
        wait: Option<&WaitCond>,
        timeout_ms: u64,
        max_bytes: usize,
    ) -> Result<String, ToolFail> {
        let (id, mut state, read_state) = {
            /* 列出会话和更新缓存一起排队，避免较早的列表应答清掉较新的读进度。 */
            let mut reads = self.reads.lock().await;
            let list = list_sessions(client).await?;
            let alive: HashSet<_> = list.iter().map(|s| s.read_key(client)).collect();
            reads.retain(|key, _| alive.contains(key));
            let session = resolve_session(&list, session)?;
            let progress = reads
                .entry(session.read_key(client))
                .or_insert_with(|| Arc::new(Mutex::new(ReadState::new())));
            (session.id, session.state.clone(), Arc::clone(progress))
        };
        /* 整个 wait + read_history + 更新偏移期间持锁，同一会话的并发 read 才不会重复或乱序返回数据 */
        let mut st = read_state.lock().await;
        let key = id.to_string();

        let mut wait_reason = None;
        let mut history = None;
        if let Some(cond) = wait {
            let outcome = client
                .request(RequestBody::Wait {
                    session: key.clone(),
                    since: st.offset,
                    cond: cond.clone(),
                    timeout_ms,
                    read_max: Some(max_bytes),
                })
                .await?;
            wait_reason = outcome["reason"].as_str().map(str::to_string);
            if wait_reason.as_deref() == Some("exited") {
                state = "exited".to_string();
            } else if let Some(current) = outcome["state"].as_str() {
                state = current.to_string();
            }
            history = outcome.get("history").cloned();
        }

        let history = match history {
            Some(history) => history,
            /* 未等待或旧版 core 未返回随附历史时，继续使用 read_history。 */
            None => {
                client
                    .request(RequestBody::ReadHistory {
                        session: key,
                        since: st.offset,
                        max: Some(max_bytes),
                    })
                    .await?
            }
        };
        let data = STANDARD
            .decode(history["data"].as_str().unwrap_or(""))
            .map_err(|e| ToolFail::Tool(format!("io: bad history data: {e}")))?;
        let next = history["next"].as_u64().unwrap_or(st.offset);
        let truncated = history["truncated"].as_bool().unwrap_or(false);
        /* 历史只会裁掉头部。会话结束后，末尾的半个字符不会再被补全。 */
        let flush = state == "exited";
        let text = st.apply(&data, next, truncated, flush);

        let footer = json!({"next": next, "truncated": truncated, "wait_reason": wait_reason, "state": state});
        Ok(format_read(&text, truncated, &footer))
    }
}

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tool_result(text: &str, is_error: bool) -> Value {
    let mut result = json!({"content": [{"type": "text", "text": text}]});
    if is_error {
        result["isError"] = json!(true);
    }
    result
}

fn initialize_result(params: &Value) -> Value {
    let version = params["protocolVersion"].as_str().unwrap_or(DEFAULT_PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "sharecore", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn session_prop() -> Value {
    json!({"type": "string", "description": "会话 id 或名字"})
}

/* tools/list 的内容；描述写明用途，并让 AI 知道人能通过 sharecore ls / attach 看到同一个会话 */
fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_sessions",
            "description": "列出 core 里的所有终端和串口会话，含 id、名字、类型、状态。人可以通过 sharecore ls 看到同样的列表。",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "open_session",
            "description": "创建终端或串口会话，人可以用 sharecore attach <name> 实时查看。串口按端口去重，已存在时返回 existing 为 true。\
    terminal 的 params: program(缺省系统默认 shell)、args(字符串数组)、cwd、env(字符串对象)、cols(缺省 120)、rows(缺省 30)。\
    serial 的 params: port(必填)、baud(115200)、data_bits(8)、parity(none/odd/even，缺省 none)、stop_bits(1)、flow(none/software/hardware，缺省 none)、reconnect(缺省 true)。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["terminal", "serial"], "description": "会话类型"},
                    "name": {"type": "string", "description": "会话名，缺省由 core 生成"},
                    "params": {"type": "object", "description": "后端参数，见工具描述"}
                },
                "required": ["kind"]
            }
        },
        {
            "name": "close_session",
            "description": "关闭会话并结束其中的程序或释放串口。",
            "inputSchema": {
                "type": "object",
                "properties": {"session": session_prop()},
                "required": ["session"]
            }
        },
        {
            "name": "write",
            "description": "向会话写入输入，text 与 data_base64 必须且只能给一个。串口 text 是否默认追加回车由 MCP 配置控制（默认开启；VS Code 可设置 sharecore.serialDefaults.appendEnter），终端 text 缺省不追加；data_base64 缺省按原始字节发送。enter 显式设为 true/false 时覆盖默认行为。写入不会返回输出，write 后用 read 配合 wait 等待结果。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": session_prop(),
                    "text": {"type": "string", "description": "按 UTF-8 发送的文本"},
                    "data_base64": {"type": "string", "description": "原始字节的 base64，用于控制字符或二进制数据"},
                    "enter": {"type": "boolean", "description": "显式设为 true 时末尾追加 \\r，设为 false 时不追加；未提供时串口 text 按 MCP 配置决定(缺省开启)，终端 text 与 data_base64 默认不追加"}
                },
                "required": ["session"]
            }
        },
        {
            "name": "read",
            "description": "读取会话自上次 read 以来的新输出，首次读取从头开始；已去掉转义序列，结尾附带 next、truncated、wait_reason、state。\
    给出 wait 时先等待条件成立或超时再读取，write 后用它代替轮询。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": session_prop(),
                    "wait": {
                        "type": "object",
                        "description": "等待条件：command_done 等命令结束(需要 shell 集成)，quiet 等连续 ms 毫秒无输出(缺省 500)，regex 等输出匹配 pattern",
                        "properties": {
                            "type": {"type": "string", "enum": ["command_done", "quiet", "regex"]},
                            "ms": {"type": "integer", "minimum": 0},
                            "pattern": {"type": "string"}
                        },
                        "required": ["type"]
                    },
                    "timeout_ms": {"type": "integer", "minimum": 0, "description": "wait 的时限，缺省 10000，最大 120000"},
                    "max_bytes": {"type": "integer", "minimum": 1, "description": "单次最多返回的字节数，缺省 65536，超出时保留最新的部分"}
                },
                "required": ["session"]
            }
        },
        {
            "name": "screen",
            "description": "返回终端会话当前屏幕的文本，以及行数、列数和光标位置。适合全屏程序(vim、top)，普通输出用 read。",
            "inputSchema": {
                "type": "object",
                "properties": {"session": session_prop()},
                "required": ["session"]
            }
        },
        {
            "name": "set_input",
            "description": "开启或关闭会话的输入。关闭后所有客户端(含人)都不能写入，用于让人专心观看。",
            "inputSchema": {
                "type": "object",
                "properties": {"session": session_prop(), "enabled": {"type": "boolean"}},
                "required": ["session", "enabled"]
            }
        },
        {
            "name": "list_serial_ports",
            "description": "列出本机可用的串口及其描述。",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "export_log",
            "description": "导出会话的完整日志，含 AI 与人的输入来源(如 ai:claude >>)。内容超过 max_chars 时只保留尾部。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": session_prop(),
                    "format": {"type": "string", "enum": ["text", "raw"], "description": "text 为可读文本(缺省)，raw 为 JSON Lines 原始记录"},
                    "max_chars": {"type": "integer", "minimum": 1, "description": "最多返回的字符数，缺省 200000"}
                },
                "required": ["session"]
            }
        }
    ])
}

/* 一行输入的处理结果 */
#[derive(Debug)]
enum Action {
    /* 立即应答 */
    Reply(Value),
    /* 通知或客户端发来的应答，不需要回复 */
    Silent,
    /* 已校验的 tools/call 要异步访问 core。 */
    ToolCall { id: Value, call: ToolCall },
}

/**
 * @brief  解析并分发一行 JSON-RPC 输入
 * @param[in] line  stdin 的一行，非空
 * @return 立即可得的应答、无需回复，或需要异步执行的 tools/call
 */
fn dispatch(line: &str) -> Action {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Action::Reply(rpc_error(&Value::Null, PARSE_ERROR, "parse error"));
    };
    let Some(object) = message.as_object() else {
        return Action::Reply(rpc_error(&Value::Null, INVALID_REQUEST, "invalid request"));
    };
    let id = object.get("id").cloned();
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        /* 没有 method 的带 id 消息是客户端对我们的应答；本服务从不向客户端发请求，忽略即可 */
        if object.contains_key("result") || object.contains_key("error") {
            return Action::Silent;
        }
        return Action::Reply(rpc_error(
            &id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "invalid request: missing method",
        ));
    };
    /* JSON-RPC 规定没有 id 的是通知，无论方法是什么都不能回复 */
    let Some(id) = id else {
        return Action::Silent;
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Action::Reply(rpc_ok(&id, initialize_result(&params))),
        "ping" => Action::Reply(rpc_ok(&id, json!({}))),
        "tools/list" => Action::Reply(rpc_ok(&id, json!({ "tools": tool_definitions() }))),
        "tools/call" => match ToolCall::from_params(&params) {
            Ok(call) => Action::ToolCall { id, call },
            Err(error) => Action::Reply(tool_reply(&id, Err(error))),
        },
        other => Action::Reply(rpc_error(&id, METHOD_NOT_FOUND, &format!("method not found: {other}"))),
    }
}

fn tool_reply(id: &Value, result: Result<String, ToolFail>) -> Value {
    match result {
        Ok(text) => rpc_ok(id, tool_result(&text, false)),
        Err(ToolFail::Params(message)) => rpc_error(id, INVALID_PARAMS, &message),
        Err(ToolFail::Tool(message)) => rpc_ok(id, tool_result(&message, true)),
        Err(ToolFail::Client(e)) => rpc_ok(id, tool_result(&e.to_string(), true)),
    }
}

/**
 * @brief  运行 MCP 服务，直到 stdin 关闭
 * @param[in] name  客户端名，进入日志来源 `ai:<name>`；超过 64 个字符的部分被截掉
 * @return stdin 关闭后为 Ok；stdout 只写 JSON-RPC，诊断信息只写 stderr
 */
pub async fn run(name: String) -> anyhow::Result<()> {
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let server = Arc::new(Server::new(name));

    /* 所有输出经同一个写任务，行与行之间不会交错 */
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    /* stdin 顺序入队，由同一个任务逐条写入。等待输出的 read 仍可并行执行。 */
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<(Value, ToolCall)>();
    let write_worker = {
        let server = Arc::clone(&server);
        let out = out_tx.clone();
        tokio::spawn(async move {
            while let Some((id, call)) = write_rx.recv().await {
                let reply = tool_reply(&id, server.execute(&call).await);
                let _ = out.send(reply.to_string());
            }
        })
    };

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks: JoinSet<()> = JoinSet::new();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                eprintln!("sharecore mcp: stdin read failed: {e}");
                break;
            }
        };
        /* 回收已结束的任务，长期运行时不让 JoinSet 越积越多 */
        while tasks.try_join_next().is_some() {}
        if line.trim().is_empty() {
            continue;
        }
        match dispatch(&line) {
            Action::Reply(reply) => {
                let _ = out_tx.send(reply.to_string());
            }
            Action::Silent => {}
            Action::ToolCall {
                id,
                call: call @ ToolCall::Write { .. },
            } => {
                let _ = write_tx.send((id, call));
            }
            Action::ToolCall { id, call } => {
                let server = Arc::clone(&server);
                let out = out_tx.clone();
                tasks.spawn(async move {
                    let reply = tool_reply(&id, server.execute(&call).await);
                    let _ = out.send(reply.to_string());
                });
            }
        }
    }

    /* stdin 已关闭，没人等应答了：取消在途调用，关闭连接，让写任务把已排队的行写完 */
    tasks.abort_all();
    write_worker.abort();
    while tasks.join_next().await.is_some() {}
    let _ = write_worker.await;
    drop(out_tx);
    let _ = writer.await;
    let client = server.conn.lock().await.take();
    if let Some(client) = client.and_then(|c| Arc::try_unwrap(c).ok()) {
        client.close().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(fail: ToolFail) -> String {
        match fail {
            ToolFail::Tool(m) | ToolFail::Params(m) => m,
            ToolFail::Client(e) => e.to_string(),
        }
    }

    #[test]
    fn write_requires_exactly_one_payload() {
        let both = build_write_data(Some("x".into()), Some("eA==".into()), false).unwrap_err();
        assert!(matches!(&both, ToolFail::Tool(m) if m.starts_with("invalid_params: give exactly one")));
        let neither = build_write_data(None, None, true).unwrap_err();
        assert!(matches!(neither, ToolFail::Tool(_)));

        /* 同样的校验经由 tools/call 参数解析走一遍：必须是 isError 而不是 -32602 */
        let params = json!({"name": "write", "arguments": {"session": "s", "text": "x", "data_base64": "eA=="}});
        assert!(matches!(ToolCall::from_params(&params), Err(ToolFail::Tool(_))));
    }

    #[test]
    fn write_data_enter_and_base64() {
        assert_eq!(build_write_data(Some("ls".into()), None, true).unwrap(), b"ls\r");
        assert_eq!(build_write_data(Some("ls".into()), None, false).unwrap(), b"ls");
        assert_eq!(build_write_data(None, Some("AQL/".into()), false).unwrap(), [1, 2, 255]);
        let bad = build_write_data(None, Some("***".into()), false).unwrap_err();
        assert!(text_of(bad).contains("base64"));
    }

    #[test]
    fn wait_cond_mapping() {
        let to_json = |ty: &str, ms: Option<u64>, pattern: Option<&str>| {
            let wait = WaitArgs {
                ty: ty.into(),
                ms,
                pattern: pattern.map(str::to_string),
            };
            wait_cond(&wait).map(|c| serde_json::to_value(c).unwrap())
        };
        assert_eq!(
            to_json("command_done", None, None).unwrap(),
            json!({"type": "command_done"})
        );
        assert_eq!(
            to_json("quiet", None, None).unwrap(),
            json!({"type": "quiet", "ms": 500})
        );
        assert_eq!(
            to_json("quiet", Some(80), None).unwrap(),
            json!({"type": "quiet", "ms": 80})
        );
        assert_eq!(
            to_json("regex", None, Some("ok$")).unwrap(),
            json!({"type": "regex", "pattern": "ok$"})
        );
        assert!(matches!(to_json("regex", None, None), Err(ToolFail::Params(_))));
        assert!(matches!(to_json("later", None, None), Err(ToolFail::Params(_))));
    }

    #[test]
    fn read_defaults_and_timeout_clamp() {
        let call = ToolCall::parse("read", &json!({"session": 3})).unwrap();
        assert!(matches!(
            call,
            ToolCall::Read { ref session, wait: None, timeout_ms: 10_000, max_bytes: 65_536 } if session == "3"
        ));
        let call = ToolCall::parse("read", &json!({"session": "a", "timeout_ms": 999_999})).unwrap();
        assert!(matches!(
            call,
            ToolCall::Read {
                timeout_ms: 120_000,
                ..
            }
        ));
    }

    #[test]
    fn parse_rejects_bad_params() {
        for params in [
            json!({"name": "read", "arguments": {}}),
            json!({"name": "set_input", "arguments": {"session": "s", "enabled": "yes"}}),
            json!({"name": "nope", "arguments": {}}),
            json!({"arguments": {}}),
            json!({"name": "read", "arguments": 5}),
            json!({"name": "export_log", "arguments": {"session": "s", "format": "xml"}}),
        ] {
            assert!(
                matches!(ToolCall::from_params(&params), Err(ToolFail::Params(_))),
                "{params}"
            );
        }
        /* arguments 缺省视为空对象 */
        assert!(ToolCall::from_params(&json!({"name": "list_sessions"})).is_ok());
    }

    #[test]
    fn truncate_tail_keeps_tail_on_char_boundary() {
        assert_eq!(truncate_tail("abc", 3), "abc");
        let out = truncate_tail("一二三四五六", 2);
        assert_eq!(out, "[sharecore: 已截断前 4 个字符]\n五六");
        let out = truncate_tail("ab中文cd", 3);
        assert!(out.starts_with("[sharecore: 已截断前 3 个字符]\n"), "{out}");
        assert!(out.ends_with("文cd"), "{out}");
    }

    #[test]
    fn split_utf8_char_survives_across_reads() {
        let bytes = "中".as_bytes();
        let mut st = ReadState::new();
        assert_eq!(st.apply(&bytes[..1], 1, false, false), "");
        assert_eq!(st.offset, 1);
        assert_eq!(st.apply(&bytes[1..], 3, false, false), "中");
        assert_eq!(st.offset, 3);
    }

    #[test]
    fn truncated_read_resets_view_and_flush_emits_leftover() {
        let bytes = "中".as_bytes();
        let mut st = ReadState::new();
        assert_eq!(st.apply(&bytes[..1], 1, false, false), "");
        /* 有缺口：之前悬着的半个字符不能与缺口后的数据拼在一起 */
        assert_eq!(st.apply(b"ok", 9, true, false), "ok");
        assert_eq!(st.offset, 9);
        /* 会话结束后不会再有后续字节，残留字节以 \xNN 呈现而不是消失 */
        assert_eq!(st.apply(&bytes[..1], 10, false, true), "\\xE4");

        let footer = json!({"next": 9});
        let text = format_read("ok", true, &footer);
        assert_eq!(text, format!("{TRUNCATED_NOTICE}\nok\n{footer}"));
        assert_eq!(format_read("", false, &footer), footer.to_string());
        assert_eq!(format_read("a\n", false, &footer), format!("a\n{footer}"));
    }

    #[test]
    fn pick_session_prefers_id_then_name() {
        let list = vec![
            SessionBrief {
                id: 1,
                name: "2".into(),
                kind: "terminal".into(),
                state: "running".into(),
                created_ms: None,
            },
            SessionBrief {
                id: 2,
                name: "b".into(),
                kind: "serial".into(),
                state: "running".into(),
                created_ms: None,
            },
        ];
        assert_eq!(pick_session(&list, "2").unwrap().id, 2);
        assert_eq!(pick_session(&list, "b").unwrap().id, 2);
        assert!(pick_session(&list, "9").is_none());
        let parsed = parse_sessions(&json!({"sessions": [{"id": 4, "name": "x", "state": "exited"}]}));
        assert_eq!((parsed[0].id, parsed[0].state.as_str()), (4, "exited"));
    }

    #[test]
    fn dispatch_handles_protocol_methods() {
        let Action::Reply(init) = dispatch(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#) else {
            panic!("initialize must reply");
        };
        assert_eq!(init["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "sharecore");

        assert!(matches!(
            dispatch(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Action::Silent
        ));
        let Action::Reply(unknown) = dispatch(r#"{"jsonrpc":"2.0","id":"a","method":"zzz"}"#) else {
            panic!();
        };
        assert_eq!(
            (unknown["error"]["code"].as_i64(), &unknown["id"]),
            (Some(-32601), &json!("a"))
        );
        let Action::Reply(garbage) = dispatch("not json") else {
            panic!();
        };
        assert_eq!(garbage["error"]["code"], -32700);
        assert!(garbage["id"].is_null());
        assert!(matches!(
            dispatch(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_sessions"}}"#),
            Action::ToolCall {
                call: ToolCall::ListSessions,
                ..
            }
        ));
    }

    #[test]
    fn tool_list_has_nine_tools_with_schemas() {
        let tools = tool_definitions();
        let mut names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert_eq!(t["inputSchema"]["type"], "object");
                assert!(!t["description"].as_str().unwrap().is_empty());
                t["name"].as_str().unwrap()
            })
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "close_session",
                "export_log",
                "list_serial_ports",
                "list_sessions",
                "open_session",
                "read",
                "screen",
                "set_input",
                "write"
            ]
        );
    }
}
