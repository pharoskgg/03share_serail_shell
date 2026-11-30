/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   集成测试公共代码：进程内启动 core，以及一个简单的 WebSocket 测试客户端
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 *  2026/11/30  |V1.1.0  |Claude Code         |TestHome 等 CLI 测试辅助从 cli_it 移入，供 mcp_it 共用
 * @warning
 */

/* 每个集成测试文件各自编译一份本模块，不是每个文件都会用到全部辅助函数 */
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use sharecore::protocol::decode_frame;
use sharecore::server::discovery;
use sharecore::server::{run_server, ServerOptions};
use sharecore::text::TextView;

/* 单个测试的总时限；ConPTY 或 shell 卡住时让测试失败而不是挂死 */
pub const LIMIT: Duration = Duration::from_secs(10);

#[cfg(windows)]
pub const SHELL: &str = "cmd.exe";
#[cfg(unix)]
pub const SHELL: &str = "/bin/sh";

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/**
 * @brief  进程内启动 core，等到发现文件出现
 * @param[in] home       core 的 home 目录，每个测试独立
 * @param[in] idle_exit  是否启用空闲退出
 * @return (监听端口, run_server 的任务句柄)
 */
pub async fn start_server(home: &Path, idle_exit: bool) -> (u16, JoinHandle<anyhow::Result<()>>) {
    let opts = ServerOptions {
        home: home.to_path_buf(),
        port: 0,
        allowed_origins: Vec::new(),
        idle_exit,
    };
    let handle = tokio::spawn(run_server(opts));
    let run_dir = home.join("run");
    for _ in 0..100 {
        if let Some(d) = discovery::read(&run_dir) {
            return (d.port, handle);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("core.json did not appear within 5 s");
}

/**
 * @brief  停止进程内的 core
 * @param[in] handle  start_server 返回的句柄
 */
pub async fn stop_server(handle: JoinHandle<anyhow::Result<()>>) {
    handle.abort();
    let _ = handle.await;
    /* 后端在 blocking 线程里异步关闭，留一点时间让 shell 进程真正退出，避免残留 */
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/**
 * @brief  拼接 WebSocket 地址
 * @param[in] port  端口
 * @param[in] path  路径，如 "/v1"
 * @return ws URL
 */
pub fn url(port: u16, path: &str) -> String {
    format!("ws://127.0.0.1:{port}{path}")
}

/**
 * @brief  创建交互式终端会话的请求体
 * @param[in] name  会话名
 * @return 请求 JSON(不含 id)
 */
pub fn create_terminal(name: &str) -> Value {
    json!({"type": "create_session", "kind": "terminal", "name": name, "params": {"program": SHELL}})
}

/**
 * @brief  write 请求体
 * @param[in] session  会话
 * @param[in] data     原始字节
 * @return 请求 JSON(不含 id)
 */
pub fn write_body(session: &str, data: &[u8]) -> Value {
    json!({"type": "write", "session": session, "data": STANDARD.encode(data)})
}

/* 收到的一个二进制帧 */
pub struct Frame {
    pub sub: u32,
    pub ty: u8,
    pub data: Vec<u8>,
}

/* 测试客户端；收到的事件、二进制帧和暂时用不上的应答都归档，按需取用 */
pub struct Client {
    pub ws: Ws,
    pub conn_id: u64,
    next_id: u64,
    pub events: Vec<Value>,
    pub frames: Vec<Frame>,
    /* 每个 sub 一个 TextView，去掉转义序列后便于按子串断言 */
    texts: HashMap<u32, (TextView, String)>,
    responses: Vec<Value>,
}

impl Client {
    /**
     * @brief  连接并完成握手
     * @param[in] port  端口
     * @param[in] name  客户端名
     * @param[in] role  "ai" 或 "human"
     * @return 已握手的客户端
     */
    pub async fn connect(port: u16, name: &str, role: &str) -> Client {
        Self::connect_with(port, name, role, false).await
    }

    /**
     * @brief  连接并完成握手，可指定只读
     * @param[in] port      端口
     * @param[in] name      客户端名
     * @param[in] role      "ai" 或 "human"
     * @param[in] readonly  是否只读
     * @return 已握手的客户端
     */
    pub async fn connect_with(port: u16, name: &str, role: &str, readonly: bool) -> Client {
        let (mut ws, _) = connect_async(url(port, "/v1")).await.expect("connect");
        let hello = json!({"type": "hello", "version": 1, "name": name, "role": role, "readonly": readonly});
        ws.send(Message::Text(hello.to_string())).await.expect("send hello");
        let welcome = loop {
            match timeout(LIMIT, ws.next()).await.expect("welcome timeout") {
                Some(Ok(Message::Text(t))) => break serde_json::from_str::<Value>(&t).expect("welcome json"),
                Some(Ok(_)) => continue,
                other => panic!("no welcome: {other:?}"),
            }
        };
        assert_eq!(welcome["type"], "welcome", "{welcome}");
        Client {
            ws,
            conn_id: welcome["conn_id"].as_u64().expect("conn_id"),
            next_id: 1,
            events: Vec::new(),
            frames: Vec::new(),
            texts: HashMap::new(),
            responses: Vec::new(),
        }
    }

    /* 收一条消息并按类别归档：事件进 events，应答进 responses，二进制帧进 frames；超时或连接结束直接 panic */
    async fn pump(&mut self) {
        loop {
            let msg = timeout(LIMIT, self.ws.next())
                .await
                .expect("timed out waiting for message");
            match msg {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).expect("text json");
                    if v["type"] == "event" {
                        self.events.push(v);
                    } else {
                        self.responses.push(v);
                    }
                    return;
                }
                Some(Ok(Message::Binary(b))) => {
                    self.record_frame(&b);
                    return;
                }
                Some(Ok(_)) => continue,
                other => panic!("connection ended: {other:?}"),
            }
        }
    }

    fn record_frame(&mut self, raw: &[u8]) {
        let (sub, ty, data) = decode_frame(raw).expect("bad frame");
        let entry = self
            .texts
            .entry(sub)
            .or_insert_with(|| (TextView::new(), String::new()));
        let text = entry.0.push(data);
        entry.1.push_str(&text);
        self.frames.push(Frame {
            sub,
            ty,
            data: data.to_vec(),
        });
    }

    /**
     * @brief  发送请求，不等应答
     * @param[in] body  请求 JSON，id 由本函数填写
     * @return 分配的 id
     */
    pub async fn send(&mut self, mut body: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        body["id"] = json!(id);
        self.ws.send(Message::Text(body.to_string())).await.expect("send");
        id
    }

    /**
     * @brief  等待指定 id 的应答
     * @param[in] id  请求 id
     * @return 应答 JSON(ok 或 error)
     */
    pub async fn response(&mut self, id: u64) -> Value {
        loop {
            if let Some(pos) = self.responses.iter().position(|r| r["id"] == id) {
                return self.responses.remove(pos);
            }
            self.pump().await;
        }
    }

    /**
     * @brief  按到达顺序取下一条应答
     * @return 应答 JSON
     */
    pub async fn next_response(&mut self) -> Value {
        while self.responses.is_empty() {
            self.pump().await;
        }
        self.responses.remove(0)
    }

    /**
     * @brief  当前已归档的帧数；用于在订阅应答到达时检查此前没有该 sub 的帧
     * @param[in] sub  订阅 id
     * @return 帧数
     */
    pub fn frame_count(&self, sub: u32) -> usize {
        self.frames.iter().filter(|f| f.sub == sub).count()
    }

    /**
     * @brief  发送请求并等待应答
     * @param[in] body  请求 JSON
     * @return 应答 JSON
     */
    pub async fn request(&mut self, body: Value) -> Value {
        let id = self.send(body).await;
        self.response(id).await
    }

    /**
     * @brief  发送请求并断言成功
     * @param[in] body  请求 JSON
     * @return result 字段
     */
    pub async fn ok(&mut self, body: Value) -> Value {
        let r = self.request(body).await;
        assert_eq!(r["type"], "ok", "{r}");
        r["result"].clone()
    }

    /**
     * @brief  订阅会话
     * @param[in] session  会话名
     * @return sub id
     */
    pub async fn subscribe(&mut self, session: &str) -> u32 {
        let r = self.ok(json!({"type": "subscribe", "session": session})).await;
        r["sub"].as_u64().expect("sub") as u32
    }

    /**
     * @brief  等到某个 sub 的文本包含全部子串
     * @param[in] sub      订阅 id
     * @param[in] needles  子串
     * @return 该 sub 至今的文本
     */
    pub async fn wait_text(&mut self, sub: u32, needles: &[&str]) -> String {
        loop {
            if let Some((_, text)) = self.texts.get(&sub) {
                if needles.iter().all(|n| text.contains(n)) {
                    return text.clone();
                }
            }
            self.pump().await;
        }
    }

    /**
     * @brief  等到某个 sub 至少收到 n 个帧
     * @param[in] sub  订阅 id
     * @param[in] n    帧数
     */
    pub async fn wait_frames(&mut self, sub: u32, n: usize) {
        while self.frames.iter().filter(|f| f.sub == sub).count() < n {
            self.pump().await;
        }
    }
}

/* 单次 CLI 调用的时限，超时则杀掉子进程并让测试失败 */
pub const CLI_LIMIT: Duration = Duration::from_secs(15);
/* core 在最后一个会话关闭后应当退出的时限 */
pub const EXIT_LIMIT: Duration = Duration::from_secs(5);

/* 一次 CLI 调用的结果 */
pub struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/* 每个测试独立的 home；Drop 时兜底清理，保证任何失败路径都不会遗留 core 进程 */
pub struct TestHome {
    dir: tempfile::TempDir,
}

impl TestHome {
    pub fn new() -> TestHome {
        TestHome {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn core_json(&self) -> PathBuf {
        self.path().join("run").join("core.json")
    }

    pub fn cli(&self, args: &[&str]) -> Out {
        run_cli(self.path(), args)
    }

    /* 断言 CLI 成功并返回 stdout */
    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert_eq!(
            out.code,
            Some(0),
            "args {args:?}\nstdout: {}\nstderr: {}",
            out.stdout,
            out.stderr
        );
        out.stdout
    }

    /* 等 core.json 消失，即 core 已经空闲退出 */
    pub fn wait_core_gone(&self) -> bool {
        let start = Instant::now();
        while start.elapsed() < EXIT_LIMIT {
            if !self.core_json().exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !self.core_json().exists()
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        if !self.core_json().exists() {
            return;
        }
        /* 测试中途失败：关掉所有会话让 core 空闲退出，仍不退出就按 pid 强杀 */
        let out = run_cli_lenient(self.path(), &["ls", "--json"]);
        if let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&out) {
            for item in list {
                if let Some(id) = item["id"].as_u64() {
                    let _ = run_cli_lenient(self.path(), &["kill", &id.to_string()]);
                }
            }
        }
        if self.wait_core_gone() {
            return;
        }
        if let Some(pid) = fs::read_to_string(self.core_json())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v["pid"].as_u64())
        {
            kill_pid(pid);
        }
    }
}

fn kill_pid(pid: u64) {
    #[cfg(windows)]
    let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).output();
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

/* 输出重定向到临时文件而不是管道：自动拉起的 core 即使意外继承了句柄，也不会让读管道的一方等不到 EOF */
pub fn run_cli(home: &Path, args: &[&str]) -> Out {
    let out_path = home.join(format!("out-{}.txt", unique()));
    let err_path = home.join(format!("err-{}.txt", unique()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_sharecore"))
        .args(args)
        .env("SHARECORE_HOME", home)
        .stdin(Stdio::null())
        .stdout(File::create(&out_path).unwrap())
        .stderr(File::create(&err_path).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > CLI_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("cli {args:?} timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Out {
        code: status.code(),
        stdout: String::from_utf8_lossy(&fs::read(&out_path).unwrap()).into_owned(),
        stderr: String::from_utf8_lossy(&fs::read(&err_path).unwrap()).into_owned(),
    }
}

/* Drop 里用，失败时不 panic */
fn run_cli_lenient(home: &Path, args: &[&str]) -> String {
    std::panic::catch_unwind(|| run_cli(home, args).stdout).unwrap_or_default()
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}
