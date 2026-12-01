/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   WebSocket 协议定义：握手、请求、响应、事件与二进制帧的编解码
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

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::serial::PortInfo;
use crate::log::ExportFormat;
use crate::permission::{CoreError, Role};
use crate::session::history::HistoryRead;
use crate::session::{CoreEvent, SessionInfo, WaitCond, WaitOutcome};

/* 协议版本；不兼容的改动才递增，握手时双方必须一致 */
pub const PROTOCOL_VERSION: u32 = 1;

/* 客户端名字的最大字符数；名字会进入日志来源前缀，过长没有意义 */
pub const MAX_NAME_CHARS: usize = 64;

/* 二进制帧类型：实时输出 */
pub const FRAME_OUTPUT: u8 = 0;
/* 二进制帧类型：终端屏幕快照，订阅或 continue 之后的第一帧 */
pub const FRAME_SNAPSHOT: u8 = 1;
/* 二进制帧类型：串口最近输出的回放，订阅或 continue 之后的第一帧 */
pub const FRAME_REPLAY: u8 = 2;

/* Web 服务运行状态不暴露认证令牌或摘要 */
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebClientStatus {
    pub enabled: bool,
    pub require_authentication: bool,
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/* 二进制帧头长度：4 字节 sub id + 1 字节帧类型 */
const FRAME_HEADER_LEN: usize = 5;

/* hello 在线上带 "type":"hello"。ClientHello 本身保持朴素结构体，
 * 序列化时经由这个单变体的内部标签枚举加上 type，反序列化时缺少或写错 type 即失败 */
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HelloWire {
    Hello {
        version: u32,
        name: String,
        role: Role,
        #[serde(default)]
        readonly: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth: Option<Value>,
    },
}

/* 客户端握手消息；连接建立后必须先发送它 */
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "HelloWire", into = "HelloWire")]
pub struct ClientHello {
    pub version: u32,
    pub name: String,
    pub role: Role,
    /* 只读客户端不能改变会话；缺省为 false */
    pub readonly: bool,
    /* 本机连接须省略或传 null；网页端启用认证时传访问令牌 */
    pub auth: Option<Value>,
}

impl From<HelloWire> for ClientHello {
    fn from(wire: HelloWire) -> Self {
        let HelloWire::Hello {
            version,
            name,
            role,
            readonly,
            auth,
        } = wire;
        ClientHello {
            version,
            name,
            role,
            readonly,
            auth,
        }
    }
}

impl From<ClientHello> for HelloWire {
    fn from(hello: ClientHello) -> Self {
        HelloWire::Hello {
            version: hello.version,
            name: hello.name,
            role: hello.role,
            readonly: hello.readonly,
            auth: hello.auth,
        }
    }
}

/* welcome 的线上形式，原因同 HelloWire */
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WelcomeWire {
    Welcome {
        version: u32,
        conn_id: u64,
        server_pid: u32,
    },
}

/* 服务端对 hello 的应答 */
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "WelcomeWire", into = "WelcomeWire")]
pub struct ServerWelcome {
    pub version: u32,
    /* 本连接的 id，日志和事件里用它区分客户端 */
    pub conn_id: u64,
    /* core 进程号，客户端据此判断发现文件是否过期 */
    pub server_pid: u32,
}

impl From<WelcomeWire> for ServerWelcome {
    fn from(wire: WelcomeWire) -> Self {
        let WelcomeWire::Welcome {
            version,
            conn_id,
            server_pid,
        } = wire;
        ServerWelcome {
            version,
            conn_id,
            server_pid,
        }
    }
}

impl From<ServerWelcome> for WelcomeWire {
    fn from(welcome: ServerWelcome) -> Self {
        WelcomeWire::Welcome {
            version: welcome.version,
            conn_id: welcome.conn_id,
            server_pid: welcome.server_pid,
        }
    }
}

/**
 * @brief  校验 hello 消息
 * @param[in] h  客户端发来的 hello
 * @return 合法为 Ok；版本不符、名字为空或超过 64 个字符为 BadRequest
 */
pub fn validate_hello(h: &ClientHello) -> Result<(), CoreError> {
    if h.version != PROTOCOL_VERSION {
        return Err(CoreError::BadRequest(format!(
            "unsupported protocol version {}",
            h.version
        )));
    }
    let chars = h.name.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS {
        return Err(CoreError::BadRequest(format!(
            "name must be 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(())
}

fn empty_object() -> Value {
    json!({})
}

/* 请求体；type 决定变体。session 是会话 id 或名字，由 Manager::find 解析 */
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestBody {
    ListSessions,
    CreateSession {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /* 后端参数，格式由 kind 决定；缺省为 {} */
        #[serde(default = "empty_object")]
        params: Value,
    },
    CloseSession {
        session: String,
    },
    Subscribe {
        session: String,
    },
    Unsubscribe {
        session: String,
    },
    Continue {
        session: String,
    },
    Write {
        session: String,
        /* 原始字节，线上为 base64，因为键盘输入和串口数据不一定是合法 UTF-8 */
        #[serde(with = "crate::log::base64_bytes")]
        data: Vec<u8>,
    },
    Resize {
        session: String,
        cols: u16,
        rows: u16,
    },
    SetInput {
        session: String,
        enabled: bool,
    },
    Screen {
        session: String,
    },
    ReadHistory {
        session: String,
        since: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<usize>,
    },
    Wait {
        session: String,
        since: u64,
        cond: WaitCond,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_max: Option<usize>,
    },
    ListSerialPorts,
    ExportLog {
        session: String,
        #[serde(default)]
        format: ExportFormat,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        include_timestamp: bool,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        include_actor: bool,
    },
    ConfigureWebClient {
        enabled: bool,
        #[serde(default)]
        require_authentication: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_sha256: Option<String>,
    },
    WebClientStatus,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/* 一个带关联 id 的请求；线上是扁平对象，id 与请求体字段在同一层 */
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub body: RequestBody,
}

/* 请求解析失败；尽量带上 id，让服务端能用同一个 id 回错误 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub id: Option<u64>,
    pub message: String,
}

/**
 * @brief  解析客户端发来的文本帧
 * @param[in] text  JSON 文本
 * @return 请求；不是 JSON、缺字段或 type 未知时为 ParseError，能取到 id 时带上 id
 */
pub fn parse_request(text: &str) -> Result<Request, ParseError> {
    let value: Value = serde_json::from_str(text).map_err(|e| ParseError {
        id: None,
        message: format!("invalid json: {e}"),
    })?;
    /* 先单独取 id：后面的结构化解析失败时仍能把错误关联到这次请求 */
    let id = value.get("id").and_then(Value::as_u64);
    serde_json::from_value(value).map_err(|e| ParseError {
        id,
        message: e.to_string(),
    })
}

/* 以下几个结构体只用来固定响应的字段顺序，便于人读和文档对照 */
#[derive(Serialize)]
struct OkWire<'a> {
    id: u64,
    #[serde(rename = "type")]
    ty: &'static str,
    result: &'a Value,
}

#[derive(Serialize)]
struct ErrorWire<'a> {
    id: Option<u64>,
    #[serde(rename = "type")]
    ty: &'static str,
    code: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct EventWire<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    #[serde(flatten)]
    event: &'a CoreEvent,
}

/* 这里序列化的类型都只含字符串键和基本类型，不会失败；
 * 万一失败也不能 panic 拖垮连接，退化为空对象让客户端按解析失败处理 */
fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

/**
 * @brief  构造成功响应
 * @param[in] id      请求 id
 * @param[in] result  结果对象
 * @return JSON 文本 {"id":N,"type":"ok","result":...}
 */
pub fn ok_response(id: u64, result: Value) -> String {
    to_json(&OkWire {
        id,
        ty: "ok",
        result: &result,
    })
}

/**
 * @brief  构造错误响应
 * @param[in] id       请求 id；请求本身无法解析且取不到 id 时为 None
 * @param[in] code     机器可读错误码
 * @param[in] message  给人看的英文说明
 * @return JSON 文本 {"id":N|null,"type":"error","code":"...","message":"..."}
 */
pub fn error_response(id: Option<u64>, code: &str, message: &str) -> String {
    to_json(&ErrorWire {
        id,
        ty: "error",
        code,
        message,
    })
}

/**
 * @brief  把 CoreError 转成错误响应
 * @param[in] id  请求 id
 * @param[in] e   core 错误
 * @return JSON 文本；code 为 e.code()，message 为 e.to_string()
 */
pub fn core_error_response(id: u64, e: &CoreError) -> String {
    error_response(Some(id), e.code(), &e.to_string())
}

/**
 * @brief  把 CoreEvent 序列化成事件消息
 * @param[in] ev  事件
 * @return JSON 文本，在事件字段之外加 "type":"event"，事件消息没有 id
 */
pub fn event_message(ev: &CoreEvent) -> String {
    to_json(&EventWire { ty: "event", event: ev })
}

/**
 * @brief  构造 paused 事件
 * @param[in] session  被暂停推送的会话 id
 * @return JSON 文本；客户端收到后要发 continue 才会恢复，并重新收到快照
 */
pub fn paused_message(session: u32) -> String {
    format!(r#"{{"type":"event","event":"paused","session":{session}}}"#)
}

/**
 * @brief  list_sessions 的结果
 * @param[in] sessions  会话信息
 * @return {"sessions":[...]}
 */
pub fn list_sessions_result(sessions: &[SessionInfo]) -> Value {
    json!({ "sessions": sessions })
}

/**
 * @brief  create_session 的结果
 * @param[in] info      会话信息
 * @param[in] existing  是否命中了已有会话(串口按端口去重)
 * @return {"session":{...},"existing":bool}
 */
pub fn create_session_result(info: &SessionInfo, existing: bool) -> Value {
    json!({ "session": info, "existing": existing })
}

/**
 * @brief  subscribe 的结果
 * @param[in] sub      本连接内分配的订阅 id，二进制帧用它标识会话
 * @param[in] session  会话 id
 * @return {"sub":N,"session":N}
 */
pub fn subscribe_result(sub: u32, session: u32) -> Value {
    json!({ "sub": sub, "session": session })
}

/**
 * @brief  screen 的结果
 * @param[in] text    屏幕文本
 * @param[in] cols    列数
 * @param[in] rows    行数
 * @param[in] cursor  光标 (行, 列)，从 0 开始
 * @return {"text":...,"rows":N,"cols":N,"cursor":[row,col]}
 */
pub fn screen_result(text: &str, cols: u16, rows: u16, cursor: (u16, u16)) -> Value {
    json!({ "text": text, "rows": rows, "cols": cols, "cursor": [cursor.0, cursor.1] })
}

/**
 * @brief  read_history 的结果
 * @param[in] read  历史读取结果
 * @return {"data":base64,"next":N,"truncated":bool}
 */
pub fn history_result(read: &HistoryRead) -> Value {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    json!({ "data": STANDARD.encode(&read.data), "next": read.next, "truncated": read.truncated })
}

/**
 * @brief  wait 的结果
 * @param[in] outcome  等待结果
 * @return {"matched":bool,"reason":"...","next":N}
 */
pub fn wait_result(outcome: &WaitOutcome) -> Value {
    json!(outcome)
}

/**
 * @brief  list_serial_ports 的结果
 * @param[in] ports  串口列表
 * @return {"ports":[{"name":...,"description":...}]}
 */
pub fn serial_ports_result(ports: &[PortInfo]) -> Value {
    json!({ "ports": ports })
}

/**
 * @brief  export_log 的结果
 * @param[in] format   导出格式
 * @param[in] content  导出内容；raw 时是 JSON Lines 文本，本身是合法 UTF-8
 * @return {"format":"text"|"raw","content":"..."}
 */
pub fn export_log_result(format: ExportFormat, content: &str) -> Value {
    json!({ "format": format, "content": content })
}

/**
 * @brief  没有返回数据的请求的结果
 * @return {}
 */
pub fn empty_result() -> Value {
    json!({})
}

/**
 * @brief  编码二进制帧
 * @param[in] sub   订阅 id，大端
 * @param[in] ty    帧类型 FRAME_OUTPUT / FRAME_SNAPSHOT / FRAME_REPLAY
 * @param[in] data  帧负载，原始字节
 * @return [sub:4][ty:1][data]
 */
pub fn encode_frame(sub: u32, ty: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + data.len());
    frame.extend_from_slice(&sub.to_be_bytes());
    frame.push(ty);
    frame.extend_from_slice(data);
    frame
}

/**
 * @brief  解码二进制帧
 * @param[in] frame  收到的整帧字节
 * @return (sub, 帧类型, 负载)；短于 5 字节或帧类型未知为 None
 */
pub fn decode_frame(frame: &[u8]) -> Option<(u32, u8, &[u8])> {
    if frame.len() < FRAME_HEADER_LEN {
        return None;
    }
    let sub = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    let ty = frame[4];
    if !matches!(ty, FRAME_OUTPUT | FRAME_SNAPSHOT | FRAME_REPLAY) {
        return None;
    }
    Some((sub, ty, &frame[FRAME_HEADER_LEN..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionState;

    fn hello(version: u32, name: &str, auth: Option<Value>) -> ClientHello {
        ClientHello {
            version,
            name: name.to_string(),
            role: Role::Ai,
            readonly: false,
            auth,
        }
    }

    /* 每种请求一个样例，同时是 docs/protocol.md 里的示例；字段顺序就是序列化顺序 */
    const REQUEST_EXAMPLES: [&str; 14] = [
        r#"{"id":1,"type":"list_sessions"}"#,
        r#"{"id":2,"type":"create_session","kind":"terminal","name":"build","params":{"program":"bash"}}"#,
        r#"{"id":3,"type":"close_session","session":"build"}"#,
        r#"{"id":4,"type":"subscribe","session":"build"}"#,
        r#"{"id":5,"type":"unsubscribe","session":"build"}"#,
        r#"{"id":6,"type":"continue","session":"build"}"#,
        r#"{"id":7,"type":"write","session":"build","data":"bHMgLWxhCg=="}"#,
        r#"{"id":8,"type":"resize","session":"build","cols":120,"rows":30}"#,
        r#"{"id":9,"type":"set_input","session":"build","enabled":false}"#,
        r#"{"id":10,"type":"screen","session":"build"}"#,
        r#"{"id":11,"type":"read_history","session":"build","since":0,"max":65536}"#,
        r#"{"id":12,"type":"wait","session":"build","since":1024,"cond":{"type":"regex","pattern":"\\$ $"},"timeout_ms":5000}"#,
        r#"{"id":13,"type":"list_serial_ports"}"#,
        r#"{"id":14,"type":"export_log","session":"build","format":"text"}"#,
    ];

    #[test]
    fn hello_roundtrip() {
        let h = ClientHello {
            version: 1,
            name: "agent".to_string(),
            role: Role::Ai,
            readonly: true,
            auth: None,
        };
        let text = serde_json::to_string(&h).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "hello");
        assert_eq!(v["role"], "ai");
        let back: ClientHello = serde_json::from_str(&text).unwrap();
        assert_eq!(back, h);

        /* readonly 与 auth 缺省时取默认值，缺少 type 则不是 hello */
        let min: ClientHello =
            serde_json::from_str(r#"{"type":"hello","version":1,"name":"x","role":"human"}"#).unwrap();
        assert!(!min.readonly);
        assert!(min.auth.is_none());
        assert!(serde_json::from_str::<ClientHello>(r#"{"version":1,"name":"x","role":"ai"}"#).is_err());
    }

    #[test]
    fn welcome_has_type() {
        let w = ServerWelcome {
            version: 1,
            conn_id: 7,
            server_pid: 4242,
        };
        let text = serde_json::to_string(&w).unwrap();
        assert_eq!(text, r#"{"type":"welcome","version":1,"conn_id":7,"server_pid":4242}"#);
        let back: ServerWelcome = serde_json::from_str(&text).unwrap();
        assert_eq!(back, w);
    }

    #[test]
    fn hello_accepts_auth_for_remote_validation_and_rejects_version() {
        assert_eq!(validate_hello(&hello(1, "a", None)), Ok(()));
        assert_eq!(validate_hello(&hello(1, "a", Some(Value::Null))), Ok(()));
        let from_json: ClientHello =
            serde_json::from_str(r#"{"type":"hello","version":1,"name":"a","role":"ai","auth":null}"#).unwrap();
        assert_eq!(validate_hello(&from_json), Ok(()));
        assert_eq!(validate_hello(&hello(1, "a", Some(json!({})))), Ok(()));
        assert_eq!(
            validate_hello(&hello(2, "a", None)),
            Err(CoreError::BadRequest("unsupported protocol version 2".into()))
        );
    }

    #[test]
    fn hello_rejects_bad_names() {
        assert!(matches!(
            validate_hello(&hello(1, "", None)),
            Err(CoreError::BadRequest(_))
        ));
        assert!(matches!(
            validate_hello(&hello(1, &"x".repeat(65), None)),
            Err(CoreError::BadRequest(_))
        ));
        assert_eq!(validate_hello(&hello(1, &"x".repeat(64), None)), Ok(()));
        /* 按字符数而不是字节数计长度 */
        assert_eq!(validate_hello(&hello(1, &"终".repeat(64), None)), Ok(()));
    }

    #[test]
    fn request_write_base64() {
        let req = parse_request(r#"{"id":1,"type":"write","session":"t1","data":"aGk="}"#).unwrap();
        assert_eq!(req.id, 1);
        match req.body {
            RequestBody::Write { session, data } => {
                assert_eq!(session, "t1");
                assert_eq!(data, b"hi");
            }
            other => panic!("unexpected body {other:?}"),
        }
        assert!(parse_request(r#"{"id":1,"type":"write","session":"t1","data":"!!"}"#).is_err());
    }

    #[test]
    fn request_flat_wire_format() {
        let req = Request {
            id: 1,
            body: RequestBody::Write {
                session: "t1".to_string(),
                data: b"hi".to_vec(),
            },
        };
        let text = serde_json::to_string(&req).unwrap();
        assert_eq!(text, r#"{"id":1,"type":"write","session":"t1","data":"aGk="}"#);
        let back = parse_request(&text).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), text);
    }

    #[test]
    fn request_examples_roundtrip() {
        for text in REQUEST_EXAMPLES {
            let req = parse_request(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(serde_json::to_string(&req).unwrap(), text);
        }
    }

    #[test]
    fn request_defaults() {
        let req = parse_request(r#"{"id":2,"type":"create_session","kind":"terminal"}"#).unwrap();
        match req.body {
            RequestBody::CreateSession { kind, name, params } => {
                assert_eq!(kind, "terminal");
                assert_eq!(name, None);
                assert_eq!(params, json!({}));
            }
            other => panic!("unexpected body {other:?}"),
        }
        let req = parse_request(r#"{"id":3,"type":"export_log","session":"t1"}"#).unwrap();
        assert!(matches!(
            req.body,
            RequestBody::ExportLog {
                format: ExportFormat::Text,
                ..
            }
        ));
        let req = parse_request(r#"{"id":4,"type":"read_history","session":"t1","since":5}"#).unwrap();
        assert!(matches!(
            req.body,
            RequestBody::ReadHistory {
                since: 5,
                max: None,
                ..
            }
        ));
    }

    #[test]
    fn wait_request_cond_shape() {
        let text = r#"{"id":1,"type":"wait","session":"t1","since":0,"cond":{"type":"regex","pattern":"ok"},"timeout_ms":1000}"#;
        let req = parse_request(text).unwrap();
        match req.body {
            RequestBody::Wait {
                session,
                since,
                cond: WaitCond::Regex { pattern },
                timeout_ms,
                read_max,
            } => {
                assert_eq!(session, "t1");
                assert_eq!(since, 0);
                assert_eq!(pattern, "ok");
                assert_eq!(timeout_ms, 1000);
                assert_eq!(read_max, None);
            }
            other => panic!("unexpected body {other:?}"),
        }
    }

    #[test]
    fn unknown_type_is_error() {
        let err = parse_request(r#"{"id":9,"type":"format_disk"}"#).unwrap_err();
        assert_eq!(err.id, Some(9));
        assert!(!err.message.is_empty());
        /* 缺字段同样是错误 */
        assert!(parse_request(r#"{"id":1,"type":"resize","session":"t1"}"#).is_err());
    }

    #[test]
    fn parse_request_keeps_id_on_error() {
        let err = parse_request(r#"{"id":7,"type":"nope"}"#).unwrap_err();
        assert_eq!(err.id, Some(7));
        let err = parse_request("not json").unwrap_err();
        assert_eq!(err.id, None);
        let err = parse_request(r#"{"type":"list_sessions"}"#).unwrap_err();
        assert_eq!(err.id, None);
    }

    #[test]
    fn frame_roundtrip() {
        let frame = encode_frame(0x0102_0304, FRAME_SNAPSHOT, b"abc");
        assert_eq!(frame, [1, 2, 3, 4, 1, b'a', b'b', b'c']);
        assert_eq!(decode_frame(&frame), Some((0x0102_0304, FRAME_SNAPSHOT, &b"abc"[..])));
        for ty in [FRAME_OUTPUT, FRAME_SNAPSHOT, FRAME_REPLAY] {
            let frame = encode_frame(9, ty, b"");
            assert_eq!(decode_frame(&frame), Some((9, ty, &b""[..])));
        }
    }

    #[test]
    fn decode_frame_short_is_none() {
        assert_eq!(decode_frame(&[]), None);
        assert_eq!(decode_frame(&[0, 0, 0, 1]), None);
        assert_eq!(decode_frame(&[0, 0, 0, 1, 0]), Some((1, FRAME_OUTPUT, &b""[..])));
    }

    #[test]
    fn decode_frame_unknown_type_is_none() {
        assert_eq!(decode_frame(&[0, 0, 0, 1, 3, b'x']), None);
        assert_eq!(decode_frame(&[0, 0, 0, 1, 255]), None);
    }

    #[test]
    fn error_response_shape() {
        let v: Value = serde_json::from_str(&core_error_response(5, &CoreError::Readonly)).unwrap();
        assert_eq!(v["id"], 5);
        assert_eq!(v["type"], "error");
        assert_eq!(v["code"], "readonly");
        assert_eq!(v["message"], "client is readonly");

        let v: Value = serde_json::from_str(&error_response(None, "bad_request", "oops")).unwrap();
        assert!(v["id"].is_null());
        assert_eq!(v["code"], "bad_request");
    }

    #[test]
    fn ok_response_shape() {
        let text = ok_response(3, json!({"sub": 1}));
        assert_eq!(text, r#"{"id":3,"type":"ok","result":{"sub":1}}"#);
    }

    #[test]
    fn event_message_has_type_event() {
        let ev = CoreEvent::SessionClosed {
            id: 3,
            reason: "exited".to_string(),
        };
        let v: Value = serde_json::from_str(&event_message(&ev)).unwrap();
        assert_eq!(v["type"], "event");
        assert_eq!(v["event"], "session_closed");
        assert_eq!(v["id"], 3);
        assert_eq!(v["reason"], "exited");
        assert!(v.get("id").is_some() && v.as_object().unwrap().len() == 4);
    }

    #[test]
    fn paused_message_shape() {
        assert_eq!(paused_message(4), r#"{"type":"event","event":"paused","session":4}"#);
    }

    #[test]
    fn result_builders_shapes() {
        let info = SessionInfo {
            id: 1,
            name: "t1".to_string(),
            kind: "terminal".to_string(),
            creator: "human:alice".to_string(),
            created_ms: 1,
            clients: 0,
            state: SessionState::Running,
            input_enabled: true,
            size: Some((120, 30)),
            log_path: "t1.jsonl".to_string(),
            summary: "bash".to_string(),
        };
        let v = list_sessions_result(std::slice::from_ref(&info));
        assert_eq!(v["sessions"][0]["name"], "t1");
        assert_eq!(v["sessions"][0]["size"], json!([120, 30]));
        let v = create_session_result(&info, true);
        assert_eq!(v["session"]["id"], 1);
        assert_eq!(v["existing"], true);
        assert_eq!(subscribe_result(2, 1), json!({"sub": 2, "session": 1}));
        assert_eq!(
            screen_result("hi", 80, 24, (3, 5)),
            json!({"text": "hi", "rows": 24, "cols": 80, "cursor": [3, 5]})
        );
        let hist = HistoryRead {
            data: b"hi".to_vec(),
            next: 2,
            truncated: false,
        };
        assert_eq!(
            history_result(&hist),
            json!({"data": "aGk=", "next": 2, "truncated": false})
        );
        let outcome = WaitOutcome {
            matched: true,
            reason: "regex".to_string(),
            next: 9,
        };
        assert_eq!(
            wait_result(&outcome),
            json!({"matched": true, "reason": "regex", "next": 9})
        );
        let port = PortInfo {
            name: "COM3".to_string(),
            description: "USB".to_string(),
        };
        assert_eq!(
            serial_ports_result(&[port]),
            json!({"ports": [{"name": "COM3", "description": "USB"}]})
        );
        assert_eq!(
            export_log_result(ExportFormat::Raw, "x"),
            json!({"format": "raw", "content": "x"})
        );
        assert_eq!(empty_result(), json!({}));
    }
}
