/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   MCP 集成测试：启动真实的 `sharecore mcp` 子进程，经 stdin/stdout 按行收发 JSON-RPC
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

mod common;

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::{TestHome, SHELL};

/* 等一条应答的时限 */
const RESPONSE_LIMIT: Duration = Duration::from_secs(15);
/* stdin 关闭后进程应当退出的时限 */
const EXIT_LIMIT: Duration = Duration::from_secs(5);

/* 构造一个输出 needle 与键入文本不同的命令：回显里是转义写法，只有真正执行后才会出现完整的 needle */
#[cfg(windows)]
fn echo_command(prefix: &str, suffix: &str) -> String {
    format!("echo {prefix}^{suffix}")
}
#[cfg(unix)]
fn echo_command(prefix: &str, suffix: &str) -> String {
    format!("echo {prefix}''{suffix}")
}

/* 被测的 mcp 子进程，以及一个按行收发的 JSON-RPC 小客户端 */
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn spawn(home: &Path) -> Mcp {
        /* stderr 落到文件而不是管道：诊断信息不会因为没人读而写满管道，失败时也能事后查看 */
        let stderr = File::create(home.join("mcp-stderr.txt")).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_sharecore"))
            .arg("mcp")
            .env("SHARECORE_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin,
            lines,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    /* 收一条 stdout 行；每一行都必须是 jsonrpc 2.0 的 JSON，这同时断言了 stdout 没有混入日志 */
    fn recv_within(&mut self, limit: Duration) -> Option<Value> {
        match self.lines.recv_timeout(limit) {
            Ok(line) => {
                let value: Value =
                    serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout line is not JSON: {e}: {line:?}"));
                assert_eq!(value["jsonrpc"], "2.0", "{line}");
                Some(value)
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => panic!("mcp stdout closed unexpectedly"),
        }
    }

    fn recv(&mut self) -> Value {
        self.recv_within(RESPONSE_LIMIT)
            .expect("timed out waiting for a response")
    }

    fn notify(&mut self, method: &str) {
        self.send_raw(&json!({"jsonrpc": "2.0", "method": method}).to_string());
    }

    /* 发请求并取下一条应答；这些测试一次只有一个请求在途，所以应答必须与 id 对应 */
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string());
        let response = self.recv();
        assert_eq!(response["id"], id, "{response}");
        response
    }

    /* 调工具；返回 (isError, 文本) */
    fn tool(&mut self, name: &str, arguments: Value) -> (bool, String) {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(response["error"].is_null(), "{response}");
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text content: {response}"))
            .to_string();
        (result["isError"].as_bool().unwrap_or(false), text)
    }

    fn tool_ok(&mut self, name: &str, arguments: Value) -> String {
        let (is_error, text) = self.tool(name, arguments);
        assert!(!is_error, "{name} failed: {text}");
        text
    }

    /* 关闭 stdin 并等进程以 0 退出 */
    fn finish(&mut self) {
        self.stdin = None;
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(0), "mcp exit status");
                return;
            }
            assert!(start.elapsed() < EXIT_LIMIT, "mcp did not exit after stdin EOF");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn initialize(mcp: &mut Mcp) -> Value {
    mcp.request(
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "it", "version": "0"}}),
    )
}

#[test]
fn mcp_end_to_end() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());

    let init = initialize(&mut mcp);
    let result = &init["result"];
    assert_eq!(result["protocolVersion"], "2025-03-26", "{init}");
    assert!(result["capabilities"]["tools"].is_object(), "{init}");
    assert_eq!(result["serverInfo"]["name"], "sharecore", "{init}");
    assert!(
        result["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("sharecore attach")),
        "{init}"
    );

    /* 通知不得有应答 */
    mcp.notify("notifications/initialized");
    assert!(
        mcp.recv_within(Duration::from_millis(500)).is_none(),
        "a notification must not be answered"
    );

    let list = mcp.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools array");
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    let mut expected = [
        "list_sessions",
        "open_session",
        "close_session",
        "write",
        "read",
        "screen",
        "set_input",
        "list_serial_ports",
        "export_log",
    ];
    expected.sort_unstable();
    assert_eq!(names, expected);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()), "{tool}");
    }

    let opened = mcp.tool_ok(
        "open_session",
        json!({"kind": "terminal", "name": "mcp1", "params": {"program": SHELL}}),
    );
    assert!(opened.contains("mcp1"), "{opened}");
    assert!(opened.contains("sharecore attach mcp1"), "{opened}");
    assert!(mcp.tool_ok("list_sessions", json!({})).contains("mcp1"));

    /* text 与 data_base64 同时给出是语义错误，应是 isError 而不是协议错误 */
    let (is_error, text) = mcp.tool("write", json!({"session": "mcp1", "text": "x", "data_base64": "eA=="}));
    assert!(is_error && text.contains("invalid_params"), "{text}");

    let written = mcp.tool_ok(
        "write",
        json!({"session": "mcp1", "text": echo_command("mcp", "_ok"), "enter": true}),
    );
    assert!(written.contains("written"), "{written}");

    let read = mcp.tool_ok(
        "read",
        json!({"session": "mcp1", "wait": {"type": "regex", "pattern": "mcp_ok\\s*\\r?\\n"}, "timeout_ms": 10000}),
    );
    assert!(read.contains("mcp_ok"), "{read}");
    assert!(read.contains("\"wait_reason\":\"regex\""), "{read}");
    assert!(read.contains("\"truncated\":false"), "{read}");

    /* 偏移已推进：再读一次不应重复返回已读内容 */
    let again = mcp.tool_ok("read", json!({"session": "mcp1"}));
    assert!(!again.contains("mcp_ok"), "{again}");

    let screen = mcp.tool_ok("screen", json!({"session": "mcp1"}));
    assert!(screen.contains("\"rows\""), "{screen}");

    /* 关闭输入后 AI 写入应当被 core 拒绝，且表现为 isError */
    mcp.tool_ok("set_input", json!({"session": "mcp1", "enabled": false}));
    let (is_error, text) = mcp.tool("write", json!({"session": "mcp1", "text": "x"}));
    assert!(is_error && text.contains("input_disabled"), "{text}");
    mcp.tool_ok("set_input", json!({"session": "mcp1", "enabled": true}));

    assert!(mcp.tool_ok("list_serial_ports", json!({})).contains("ports"));

    let exported = mcp.tool_ok("export_log", json!({"session": "mcp1"}));
    assert!(exported.contains("ai:claude >>"), "{exported}");

    mcp.tool_ok("close_session", json!({"session": "mcp1"}));
    mcp.finish();
    assert!(
        home.wait_core_gone(),
        "core.json still exists after the last session closed"
    );
}

#[test]
fn mcp_writes_follow_stdin_order() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());
    mcp.tool_ok(
        "open_session",
        json!({"kind": "terminal", "name": "ordered", "params": {"program": SHELL}}),
    );

    /* 一次送入整批请求，模拟客户端并发写入，不等待上一条应答。 */
    let count = 48;
    let batch: Vec<String> = (0..count)
        .map(|i| {
            json!({"jsonrpc": "2.0", "id": 100 + i, "method": "tools/call", "params": {
                "name": "write", "arguments": {"session": "ordered", "text": format!("{i:02},")}
            }})
            .to_string()
        })
        .collect();
    mcp.send_raw(&batch.join("\n"));
    for _ in 0..count {
        let reply = mcp.recv();
        assert_eq!(reply["result"]["isError"], Value::Null, "{reply}");
        assert_eq!(reply["error"], Value::Null, "{reply}");
    }

    let raw = mcp.tool_ok("export_log", json!({"session": "ordered", "format": "raw"}));
    let writes: Vec<Vec<u8>> = raw
        .lines()
        .filter_map(
            |line| match serde_json::from_str::<sharecore::log::LogLine>(line).unwrap() {
                sharecore::log::LogLine::Data {
                    dir: sharecore::log::Direction::In,
                    source,
                    data,
                    ..
                } if source == "ai:claude" => Some(data),
                _ => None,
            },
        )
        .collect();
    let expected: Vec<Vec<u8>> = (0..count).map(|i| format!("{i:02},").into_bytes()).collect();
    assert_eq!(writes, expected);
    /* 自动拉起的 core 仍有活会话，此时 MCP 退出也必须让 stdout 的读端收到 EOF。 */
    mcp.finish();
    assert!(matches!(
        mcp.lines.recv_timeout(EXIT_LIMIT),
        Err(RecvTimeoutError::Disconnected)
    ));
    assert!(home.ok(&["ls"]).contains("ordered"));
    home.ok(&["kill", "ordered"]);
    assert!(home.wait_core_gone());
}

#[test]
fn mcp_read_starts_over_when_core_reuses_session_id() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());
    mcp.tool_ok(
        "open_session",
        json!({"kind": "terminal", "name": "old", "params": {"program": SHELL}}),
    );
    let old_command = format!("echo {} && {}", "x".repeat(512), echo_command("old", "_marker"));
    mcp.tool_ok("write", json!({"session": 1, "text": old_command, "enter": true}));
    let old = mcp.tool_ok(
        "read",
        json!({"session": 1, "wait": {"type": "regex", "pattern": "old_marker"}, "timeout_ms": 5_000}),
    );
    assert!(old.contains("old_marker"), "{old}");
    let footer: Value = serde_json::from_str(old.lines().last().unwrap()).unwrap();
    assert!(footer["next"].as_u64().unwrap() >= 512, "{old}");

    /* 由另一客户端关闭旧会话，保留 MCP 进程及其读取进度。 */
    home.ok(&["kill", "old"]);
    assert!(home.wait_core_gone());
    home.ok(&["new", "terminal", "--name", "fresh", "--program", SHELL]);
    let list: Value = serde_json::from_str(&home.ok(&["ls", "--json"])).unwrap();
    assert_eq!(list[0]["id"], 1);

    /* 用只读调用触发自动重连，再通过新连接写入标记。 */
    let probe = mcp.tool_ok("list_sessions", json!({}));
    assert!(probe.contains("fresh"), "{probe}");
    mcp.tool_ok(
        "write",
        json!({"session": 1, "text": echo_command("fresh", "_marker"), "enter": true}),
    );
    let fresh = mcp.tool_ok(
        "read",
        json!({"session": 1, "wait": {"type": "regex", "pattern": "fresh_marker"}, "timeout_ms": 5_000}),
    );
    assert!(fresh.contains("fresh_marker"), "{fresh}");

    mcp.tool_ok("close_session", json!({"session": "fresh"}));
    mcp.finish();
    assert!(home.wait_core_gone());
}

#[test]
fn mcp_wait_returns_output_when_last_session_exits() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());
    mcp.tool_ok(
        "open_session",
        json!({"kind":"terminal", "name":"ending", "params":{"program":SHELL}}),
    );
    mcp.send_raw(
        &json!({"jsonrpc":"2.0", "id":50, "method":"tools/call", "params":{
            "name":"read", "arguments":{"session":"ending", "wait":{"type":"regex", "pattern":"never_match_729"}, "timeout_ms":10_000}
        }})
        .to_string(),
    );
    /* 给 core 时间登记等待，然后由同一个 MCP 进程写入退出命令。 */
    assert!(mcp.recv_within(Duration::from_millis(200)).is_none());
    let command = format!("{} && exit", echo_command("final", "_output"));
    mcp.send_raw(
        &json!({"jsonrpc":"2.0", "id":51, "method":"tools/call", "params":{
            "name":"write", "arguments":{"session":"ending", "text":command, "enter":true}
        }})
        .to_string(),
    );
    let mut replies = [mcp.recv(), mcp.recv()];
    replies.sort_unstable_by_key(|v| v["id"].as_u64().unwrap());
    let [read, write] = replies;
    assert_eq!(write["id"], 51);
    assert_eq!(write["result"]["isError"], Value::Null, "{write}");
    assert_eq!(read["id"], 50);
    assert_eq!(read["result"]["isError"], Value::Null, "{read}");
    let text = read["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("final_output"), "{text}");
    let footer: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(footer["wait_reason"], "exited");
    assert_eq!(footer["state"], "exited");
    mcp.finish();
    assert!(home.wait_core_gone());
}

#[test]
fn mcp_errors() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());
    initialize(&mut mcp);

    let unknown = mcp.request("no/such_method", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");

    mcp.send_raw("not json");
    let garbage = mcp.recv();
    assert_eq!(garbage["error"]["code"], -32700, "{garbage}");
    assert!(garbage["id"].is_null(), "{garbage}");

    let ping = mcp.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}), "{ping}");

    let unknown_tool = mcp.request("tools/call", json!({"name": "no_such_tool", "arguments": {}}));
    assert_eq!(unknown_tool["error"]["code"], -32602, "{unknown_tool}");
    let missing_arg = mcp.request("tools/call", json!({"name": "read", "arguments": {}}));
    assert_eq!(missing_arg["error"]["code"], -32602, "{missing_arg}");
    let wrong_type = mcp.request(
        "tools/call",
        json!({"name": "set_input", "arguments": {"session": "x", "enabled": "yes"}}),
    );
    assert_eq!(wrong_type["error"]["code"], -32602, "{wrong_type}");

    /* 先建一个会话让 core 保持运行，再对不存在的会话 read；最后关掉它，core 随之退出 */
    mcp.tool_ok(
        "open_session",
        json!({"kind": "terminal", "name": "e1", "params": {"program": SHELL}}),
    );
    let (is_error, text) = mcp.tool("read", json!({"session": "nope"}));
    assert!(is_error && text.contains("not_found"), "{text}");

    mcp.tool_ok("close_session", json!({"session": "e1"}));
    mcp.finish();
    assert!(
        home.wait_core_gone(),
        "core.json still exists after the last session closed"
    );
}

#[test]
fn mcp_exits_on_stdin_eof() {
    let home = TestHome::new();
    let mut mcp = Mcp::spawn(home.path());
    /* 只握手不调工具：此时不应拉起 core，EOF 后直接退出 */
    initialize(&mut mcp);
    mcp.finish();
    assert!(!home.core_json().exists(), "initialize must not start the core");
}
