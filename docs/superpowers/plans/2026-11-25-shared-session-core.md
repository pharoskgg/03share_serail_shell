# 共享会话 core 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 用 Rust 实现单个可执行文件 `sharecore`，包含 core 后台进程、MCP 接入层和命令行客户端，让 AI 和人通过 WebSocket 协议共享终端与串口会话，并完整记录、导出交互日志。

**Architecture:** core 进程持有所有会话，每个会话由一个实现 `SessionBackend` trait 的后端（终端 / 串口）产生字节流。会话任务把输出依次写日志、进历史缓冲、喂终端模拟器、分发给各订阅客户端的独立队列。客户端通过 `ws://127.0.0.1:<port>/v1` 连接：文本帧是 JSON 控制消息，二进制帧是会话数据。

**Tech Stack:** Rust stable（`x86_64-pc-windows-gnu`）、tokio、tokio-tungstenite、serde/serde_json、base64、clap、portable-pty、serialport（`default-features = false`）、vt100、regex、chrono、crossterm、fs4、dirs、anyhow、thiserror。

**Spec:** `docs/superpowers/specs/2026-11-25-shared-session-core-design.md`

## Global Constraints

- 只监听 `127.0.0.1`；带 `Origin` 头且不在允许列表中的 WebSocket 握手返回 403，第一阶段允许列表为空。
- 协议路径 `/v1`，`hello.version = 1`，`hello.auth` 必须为 `null`，否则返回 `bad_request`。
- 终端默认：Windows `powershell.exe`，Unix `$SHELL`（缺省 `/bin/sh`），120 列 × 30 行。
- 串口默认：115200、8 数据位、无校验、1 停止位、无流控、自动重连开启，重连间隔 1 秒。
- 历史缓冲每会话 4 MB；客户端队列积压超过 8 MB 或最旧未发数据超过 5 秒即暂停该客户端对该会话的推送。
- 日志：JSON Lines，每块数据立即写入，每 1 秒 fsync；目录 `<home>/logs/`。
- `<home>` = 环境变量 `SHARECORE_HOME`，缺省为 `dirs::data_local_dir()/sharecore`（Windows 即 `%LOCALAPPDATA%\sharecore`）。所有测试都必须设置 `SHARECORE_HOME` 为临时目录。
- 文本视图统一按 UTF-8 解码，非法字节输出为 `\xNN`；core 不转换换行。
- 输入不仲裁；只读客户端写入返回 `readonly`；会话输入关闭时写入返回 `input_disabled`。
- 代码风格（来自 kgg 全局规范，按 Rust 实际情况适配）：
  - 每个 `.rs` 文件开头放公司文件头，公司署名 `Hangzhou Hikrobot Co., Ltd.`，`@author Claude Code`。文件头用 `/* @file` 开头，不用 `/** @file`，因为 rustc 会把 `/**` 当作文档注释，放在 `use` 前会报警告。
  - 注释只用 `/* */`，禁止 `//` 和 `/*!`；公共函数用 `/** */` 写 `@brief`/`@param`/`@return`。注释用中文，说明原因而不是复述代码。
  - 命名遵循 Rust 惯例（类型 `CamelCase`，函数和字段 `snake_case`），不加 `_t` 后缀和匈牙利前缀，否则 rustc 默认告警。
  - 格式用 rustfmt 稳定版，`rustfmt.toml` 设 `max_width = 120`。大括号另起一行的选项只有 nightly 版支持，因此沿用 rustfmt 默认。
  - 4 空格缩进，禁止 Tab。
- 每个任务完成并验证后提交到本地 git，提交信息末尾带 `Co-Authored-By: Claude Code <noreply@anthropic.com>`。
- 执行命令前先 `export PATH="$HOME/.cargo/bin:$PATH"`。

## Review Focus

- 一个 UTF-8 多字节字符或一个 ANSI/OSC 转义序列被拆在两次读取之间：文本视图和 OSC 133 识别都不能出乱码或漏识别。测试放在 Task 1 和 Task 3。
- core 被强杀后留下过期的 `core.json`：客户端必须发现连不上，重新拉起 core，不能一直报错。测试放在 Task 9。
- Windows 上 `com3` 和 `COM3` 是同一个端口：重复打开必须返回同一个会话。测试放在 Task 5。
- 客户端在推送过程中突然断开：会话继续运行，其他客户端照常收到输出，core 不 panic。测试放在 Task 8。
- 没有任何订阅者时程序高速输出（比如输出几十 MB）：内存占用受历史缓冲上限约束，日志完整。测试放在 Task 6。

---

## 文件结构

```
Cargo.toml
rustfmt.toml
src/main.rs                 CLI 入口（clap），分发到各子命令
src/lib.rs                  模块声明
src/paths.rs                <home>、logs、run 目录
src/text.rs                 AnsiStripper、Utf8HexDecoder、TextView
src/log/mod.rs              LogLine、LogRecord、SessionMeta、Direction
src/log/writer.rs           LogWriter
src/log/export.rs           ExportFormat、export()
src/session/history.rs      History 环形缓冲
src/session/osc133.rs       Osc133Parser、ShellMark
src/session/screen.rs       Screen（vt100 封装）
src/session/queue.rs        OutQueue（慢客户端判定）
src/session/mod.rs          Session、Manager、WaitCond
src/backend/mod.rs          SessionBackend、BackendFactory、Registry、BackendEvent、BackendError
src/backend/terminal.rs     TerminalFactory
src/backend/serial.rs       SerialFactory、PortIo、重连
src/permission.rs           ClientInfo、Role、Op、check_permission
src/protocol.rs             请求、响应、事件、二进制帧编解码
src/server/mod.rs           run_server、连接处理
src/server/discovery.rs     core.json、core.lock
src/client.rs               CoreClient（含自动拉起）
src/cli/commands.rs         new / ls / kill / export / logs / ports
src/cli/attach.rs           attach、key_to_bytes
src/mcp/mod.rs              stdio JSON-RPC MCP server
docs/protocol.md            协议文档
tests/common/mod.rs         测试辅助：临时 home、进程内起 server
tests/server_it.rs          多客户端集成测试
tests/cli_it.rs             CLI 与自动拉起测试
tests/mcp_it.rs             MCP 端到端测试
```

---

### Task 1: 工程骨架、依赖冒烟构建、文本工具

**Files:**
- Create: `Cargo.toml`, `rustfmt.toml`, `src/main.rs`, `src/lib.rs`, `src/paths.rs`, `src/text.rs`

**Interfaces:**
- Produces:
  - `paths::home() -> PathBuf`、`paths::log_dir() -> PathBuf`、`paths::run_dir() -> PathBuf`（不存在时创建）
  - `text::AnsiStripper::new()`、`fn push(&mut self, input: &[u8]) -> Vec<u8>`：去掉 CSI、OSC（BEL 或 ESC\ 结尾）、两字节 ESC 序列，状态跨调用保留；保留 `\n`、`\t`，去掉 `\r` 以外的其他 C0 控制符（`\r` 保留）。
  - `text::Utf8HexDecoder::new()`、`fn push(&mut self, input: &[u8]) -> String`、`fn finish(&mut self) -> String`：不完整的尾部字节留到下次；确定非法的字节输出 `\xNN`（两位大写十六进制）。
  - `text::TextView` = 两者串联，`fn push(&mut self, input: &[u8]) -> String`。

- [ ] **Step 1:** 写 `Cargo.toml`（包名 `sharecore`，edition 2021，lib + bin），加入 Tech Stack 中全部依赖；`main.rs` 只打印版本。运行 `cargo build`，期望成功。这一步专门验证 portable-pty、serialport 在 GNU 工具链上能链接。如有依赖链接失败，换同类 crate 并在计划里记一笔。
- [ ] **Step 2:** 在 `src/text.rs` 写测试：
  - `strip_csi_and_osc`：`b"\x1b[31mred\x1b[0m \x1b]0;title\x07ok"` → `b"red ok"`
  - `strip_split_sequence`：先 push `b"a\x1b["`，再 push `b"32mb"` → 合起来 `b"ab"`
  - `decode_split_utf8`：`"中".as_bytes()` 拆成 `[0..1]`、`[1..3]` 两次 push → `""` 然后 `"中"`
  - `decode_invalid_hex`：`[0x61, 0xFF, 0x62]` → `"a\xFFb"`（字面反斜杠）
  - `finish_flushes_partial`：push `[0xE4, 0xB8]` 后 `finish()` → `"\xE4\xB8"`
- [ ] **Step 3:** 运行 `cargo test text::`，期望编译失败或测试失败。
- [ ] **Step 4:** 实现 `text.rs` 和 `paths.rs`。
- [ ] **Step 5:** 运行 `cargo test text::`，期望全部通过。
- [ ] **Step 6:** 提交 `feat: 工程骨架与文本解码工具`。

### Task 2: 日志记录与导出

**Files:**
- Create: `src/log/mod.rs`, `src/log/writer.rs`, `src/log/export.rs`

**Interfaces:**
- Produces:
  - `enum Direction { In, Out }`，serde 序列化为 `"in"` / `"out"`
  - `struct SessionMeta { id: u32, name: String, kind: String, creator: String, created_ms: i64, params: serde_json::Value }`
  - `enum LogLine`，serde `tag = "type"`、小写：`Meta(SessionMeta)`、`Data { ts_ms: i64, dir: Direction, source: String, data: Vec<u8> }`（`data` 用 base64 字符串序列化）、`Event { ts_ms: i64, event: String, detail: serde_json::Value }`
  - `LogWriter::create(dir: &Path, meta: &SessionMeta) -> anyhow::Result<LogWriter>`：文件名 `YYYYMMDD-HHMMSS-<kind>-<name>-<id>.jsonl`，name 中非 `[A-Za-z0-9_-]` 的字符替换为 `_`；首行写 `Meta`
  - `LogWriter::write(&mut self, line: &LogLine) -> anyhow::Result<()>`：每行直接写入文件，不经过用户态缓冲
  - `LogWriter::sync(&mut self) -> anyhow::Result<()>`、`LogWriter::path(&self) -> &Path`
  - `enum ExportFormat { Text, Raw }`，`export(log_path: &Path, format: ExportFormat, out: &mut dyn Write) -> anyhow::Result<()>`
- Text 格式规则：每个输出行以 `[YYYY-MM-DD HH:MM:SS.mmm] <source> <arrow> ` 开头，时间用本地时区。输入的 arrow 是 `>>`，输出是 `<<`。数据经 `TextView` 处理，并去掉 `\r`。同一来源、同一方向的记录如果上一条没有以 `\n` 结束，并且中间没有其他来源的记录插入，就接在同一行后面，不加新前缀。`Event` 行输出为 `[时间] * <event> <detail 的 JSON>`。`Meta` 输出为首行 `# session <id> <name> <kind> created by <creator>`。

- [ ] **Step 1:** 写测试：
  - `writer_roundtrip`：写 Meta + 两条 Data，按行读回反序列化，字段一致，`data` 字段为 base64
  - `export_text_merges_continuation`：device 输出 `"hel"`、`"lo\n"` 两条，然后 `ai:t` 输入 `"ls\r"` → 导出 2 行内容行，第一行以 `device << hello` 结尾，第二行以 `ai:t >> ls` 结尾
  - `export_text_strips_ansi`：输出 `"\x1b[32mok\x1b[0m\n"` → 行尾为 `<< ok`
  - `export_raw_is_identical`：Raw 导出内容与文件字节完全相同
- [ ] **Step 2:** 运行 `cargo test log::`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行 `cargo test log::`，期望通过。
- [ ] **Step 5:** 提交 `feat: 会话日志记录与导出`。

### Task 3: 历史缓冲、OSC 133 识别、屏幕模型、慢客户端队列

**Files:**
- Create: `src/session/history.rs`, `src/session/osc133.rs`, `src/session/screen.rs`, `src/session/queue.rs`

**Interfaces:**
- Produces:
  - `History::new(cap: usize)`、`push(&mut self, data: &[u8])`、`end_offset(&self) -> u64`（累计写入总字节数）、`read_since(&self, since: u64, max: usize) -> HistoryRead`、`snapshot(&self) -> Vec<u8>`
  - `struct HistoryRead { data: Vec<u8>, next: u64, truncated: bool }`：`since` 早于缓冲起点时从起点读并置 `truncated = true`；结果超过 `max` 时只取最后 `max` 字节，也置 `truncated = true`
  - `enum ShellMark { PromptStart, CommandStart, CommandExecuted, CommandFinished(Option<i32>) }`，serde 小写蛇形
  - `Osc133Parser::new()`、`push(&mut self, data: &[u8]) -> Vec<ShellMark>`：识别 `ESC ] 133 ; A|B|C|D[;code] (BEL | ESC \)`，跨调用拆分时也能识别；单个 OSC 超过 1 KB 时丢弃
  - `Screen::new(rows: u16, cols: u16)`、`process(&mut self, data: &[u8])`、`resize(&mut self, rows: u16, cols: u16)`、`text(&self) -> String`、`formatted(&self) -> Vec<u8>`、`cursor(&self) -> (u16, u16)`
  - `OutQueue::new() -> Arc<OutQueue>`、`add(&self, n: usize, now_ms: u64)`、`done(&self, n: usize)`、`should_pause(&self, now_ms: u64) -> bool`。常量 `PAUSE_BYTES = 8 * 1024 * 1024`、`PAUSE_AGE_MS = 5000`。判定规则：积压超过 `PAUSE_BYTES`，或者积压大于 0 且自积压开始已超过 `PAUSE_AGE_MS`

- [ ] **Step 1:** 写测试：
  - `history_wraps`：cap 8，push `b"abcdef"`、`b"ghij"` → `snapshot()` 为 `b"cdefghij"`，`end_offset()` 为 10，`read_since(0, 100)` 的 truncated 为 true、data 为 `b"cdefghij"`、next 为 10
  - `history_tail_limit`：`read_since(2, 3)` → data `b"hij"`、truncated true
  - `osc133_split`：先 push `b"x\x1b]133;D;"`，再 push `b"2\x07y"` → 第二次返回 `[CommandFinished(Some(2))]`
  - `osc133_st_terminator`：`b"\x1b]133;A\x1b\\"` → `[PromptStart]`
  - `screen_text`：`Screen::new(2, 10)` 处理 `b"ab\r\ncd"` → `text()` 的前两行为 `ab` 和 `cd`
  - `queue_pause_by_bytes`：add `PAUSE_BYTES + 1` → `should_pause(0)` 为 true
  - `queue_pause_by_age`：add 10 @0 → `should_pause(4999)` 为 false，`should_pause(5001)` 为 true；done 10 后 `should_pause(9999)` 为 false
- [ ] **Step 2:** 运行 `cargo test session::`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: 历史缓冲、OSC133 识别、屏幕模型与慢客户端判定`。

### Task 4: 后端抽象与终端后端

**Files:**
- Create: `src/backend/mod.rs`, `src/backend/terminal.rs`

**Interfaces:**
- Produces:
```rust
pub enum BackendEvent { Output(Vec<u8>), Exited(Option<i32>), Disconnected(String), Reconnected }
#[derive(thiserror::Error, Debug)]
pub enum BackendError { Unsupported, InvalidParams(String), Busy(String), Io(String) }
pub trait SessionBackend: Send {
    fn kind(&self) -> &'static str;
    fn write(&mut self, data: &[u8]) -> Result<(), BackendError>;
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), BackendError>;
    fn close(&mut self) -> Result<(), BackendError>;
    fn size(&self) -> Option<(u16, u16)>;
}
pub trait BackendFactory: Send + Sync {
    fn kind(&self) -> &'static str;
    fn dedupe_key(&self, params: &serde_json::Value) -> Result<Option<String>, BackendError>;
    fn open(&self, params: &serde_json::Value, events: tokio::sync::mpsc::Sender<BackendEvent>)
        -> Result<Box<dyn SessionBackend>, BackendError>;
}
pub struct Registry;  /* get(&self, kind: &str) -> Option<Arc<dyn BackendFactory>>; register(&mut self, f); with_builtin() */
```
- 读线程用 `events.blocking_send`，通道容量 256，让 PTY 自然形成背压。
- 终端参数：`{ program?, args?: [String], cwd?, env?: {String: String}, cols?: u16, rows?: u16 }`。终端 `dedupe_key` 恒为 `None`。子进程退出时先发完剩余输出，再发 `Exited(code)`。

- [ ] **Step 1:** 写测试 `terminal_echo`（`#[tokio::test]`）：Windows 用 `program = "cmd.exe"`、`args = ["/c", "echo sharecore_ok"]`，Unix 用 `/bin/sh -c "echo sharecore_ok"`。在 10 秒内收集 Output 直到 Exited，拼接后 `TextView` 的结果包含 `sharecore_ok`，并收到 `Exited(Some(0))`。
- [ ] **Step 2:** 写测试 `terminal_write_and_resize`：启动交互式 `cmd.exe`（Unix `/bin/sh`），`write(b"echo w_ok\r")` 后 10 秒内输出包含 `w_ok`；`resize(100, 40)` 返回 Ok，`size()` 为 `Some((100, 40))`；`close()` 后 10 秒内收到 `Exited`。
- [ ] **Step 3:** 写测试 `registry_unknown_kind`：`Registry::with_builtin().get("nope")` 为 None，`get("terminal")` 为 Some。
- [ ] **Step 4:** 运行 `cargo test backend::`，期望失败。
- [ ] **Step 5:** 用 `portable_pty::native_pty_system()` 实现。
- [ ] **Step 6:** 运行，期望通过。
- [ ] **Step 7:** 提交 `feat: 会话后端抽象与终端后端`。

### Task 5: 串口后端

**Files:**
- Create: `src/backend/serial.rs`; Modify: `src/backend/mod.rs`（在 `with_builtin` 注册串口）

**Interfaces:**
- Consumes: Task 4 的 trait。
- Produces:
  - 参数 `{ port: String, baud?: u32, data_bits?: 5|6|7|8, parity?: "none"|"odd"|"even", stop_bits?: 1|2, flow?: "none"|"software"|"hardware", reconnect?: bool }`
  - `dedupe_key` = `"serial:" + 规范化端口名`。Windows 上规范化为大写，并去掉 `\\.\` 前缀；其他平台原样。
  - `pub trait PortIo: std::io::Read + std::io::Write + Send {}`
  - `pub type Opener = Arc<dyn Fn(&SerialParams) -> std::io::Result<Box<dyn PortIo>> + Send + Sync>`
  - `SerialFactory::new()` 使用真实 serialport；`SerialFactory::with_opener(opener)` 供测试注入
  - `pub fn list_ports() -> Vec<PortInfo>`，其中 `PortInfo { name: String, description: String }`
- 行为：读超时 50 ms，超时不算错误。其他读写错误发 `Disconnected(msg)`；如果 `reconnect` 为 true，之后每 1 秒重开一次，成功后发 `Reconnected`；为 false 时发 `Exited(None)`。断开期间 `write` 返回 `Io("disconnected")`。`resize` 返回 `Unsupported`。`close` 让读线程在 200 ms 内退出。打开时端口被占用（`PermissionDenied` / `AccessDenied`）返回 `Busy`。

- [ ] **Step 1:** 写测试（用内存实现的 `PortIo` mock，可在测试里控制读到的数据和注入错误）：
  - `serial_dedupe_case`（只在 Windows 编译）：`{"port":"com3"}` 和 `{"port":"\\\\.\\COM3"}` 的 key 都是 `"serial:COM3"`
  - `serial_params_defaults`：只给 `port` 时解析出 115200 / 8 / none / 1 / none / reconnect=true；`baud: 0` 返回 `InvalidParams`
  - `serial_output_and_write`：mock 读出 `b"boot>"` → 收到 Output；`write(b"x")` 后 mock 收到 `b"x"`
  - `serial_reconnect`：mock 读返回 BrokenPipe → 收到 `Disconnected`；opener 第一次重开失败、第二次成功 → 3 秒内收到 `Reconnected`；断开期间 `write` 返回 `Io`
  - `serial_no_reconnect_exits`：`reconnect=false` 时读错误后收到 `Exited(None)`
- [ ] **Step 2:** 运行 `cargo test serial`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: 串口后端（断线重连、端口去重）`。

### Task 6: 权限检查点与会话管理器

**Files:**
- Create: `src/permission.rs`, `src/session/mod.rs`

**Interfaces:**
- Consumes: Task 2、3、4、5。
- Produces:
  - `enum Role { Ai, Human }`（serde 小写）；`struct ClientInfo { conn_id: u64, name: String, role: Role, readonly: bool }`，`fn source(&self) -> String` 返回 `"ai:<name>"` 或 `"human:<name>"`
  - `enum Op { Create, Close, Write, Resize, SetInput, Read, Export }`，`check_permission(c: &ClientInfo, op: Op) -> Result<(), CoreError>`。只读客户端执行 `Create`、`Close`、`Write`、`Resize`、`SetInput` 时返回 `CoreError::Readonly`，其他一律放行
  - `CoreError`（thiserror）：`NotFound`、`Readonly`、`InputDisabled`、`InvalidParams(String)`、`Busy(String)`、`Unsupported`、`Io(String)`、`BadRequest(String)`；`fn code(&self) -> &'static str` 返回 `not_found`、`readonly`、`input_disabled`、`invalid_params`、`busy`、`unsupported`、`io`、`bad_request`
  - `enum SessionState { Running, Disconnected, Exited }`
  - `struct SessionInfo { id: u32, name: String, kind: String, creator: String, created_ms: i64, clients: usize, state: SessionState, input_enabled: bool, size: Option<(u16, u16)>, log_path: String, summary: String }`，summary 对终端是程序名，对串口是端口名
  - `enum CoreEvent { SessionCreated(SessionInfo), SessionClosed { id: u32, reason: String }, Exited { id: u32, code: Option<i32> }, Disconnected { id: u32, reason: String }, Reconnected { id: u32 }, InputChanged { id: u32, enabled: bool }, Resized { id: u32, cols: u16, rows: u16 }, Command { id: u32, mark: ShellMark } }`，通过 `tokio::sync::broadcast` 发给所有连接
  - `enum OutFrame { Output(Arc<Vec<u8>>), Snapshot(Vec<u8>), Replay(Vec<u8>), Paused }`，每个订阅者一个 `mpsc::UnboundedSender<OutFrame>` 加一个 `Arc<OutQueue>`
  - `enum WaitCond { CommandDone, Quiet { ms: u64 }, Regex { pattern: String } }`；`struct WaitOutcome { matched: bool, reason: String, next: u64 }`，reason 取值 `"command_done"`、`"quiet"`、`"regex"`、`"timeout"`、`"exited"`、`"fallback_quiet"`
  - `Manager::new(registry: Registry, log_dir: PathBuf) -> Arc<Manager>`，以及方法：
    - `async fn create(&self, c: &ClientInfo, kind: &str, name: Option<String>, params: Value) -> Result<(SessionInfo, bool), CoreError>`，bool 表示命中已有会话
    - `fn list(&self) -> Vec<SessionInfo>`
    - `fn find(&self, key: &str) -> Option<Arc<Session>>`：key 先按十进制 id 匹配，再按名字匹配
    - `async fn close(&self, c: &ClientInfo, key: &str) -> Result<(), CoreError>`
    - `fn events(&self) -> broadcast::Receiver<CoreEvent>`
    - `fn session_count_watch(&self) -> watch::Receiver<usize>`
  - `Session` 的方法：
    - `info()`
    - `write(&self, c: &ClientInfo, data: &[u8]) -> Result<(), CoreError>`
    - `resize(&self, c, cols, rows)`
    - `set_input(&self, c, enabled: bool)`
    - `subscribe(&self, conn_id: u64, tx, queue) -> Vec<u8>`：返回初始快照，终端是 `screen.formatted()`，串口是 `history.snapshot()`
    - `unsubscribe(conn_id)`、`resume(conn_id) -> Vec<u8>`
    - `screen_text() -> Option<(String, u16, u16, (u16, u16))>`
    - `read_since(since, max) -> HistoryRead`
    - `async fn wait(&self, since: u64, cond: WaitCond, timeout: Duration) -> Result<WaitOutcome, CoreError>`
- 规则：
  - 默认名字为 `<kind><id>`，id 从 1 递增。创建时名字和已有会话重名返回 `InvalidParams`。
  - 写入顺序：先权限检查，再检查输入开关，然后写后端，最后记 `Data{dir: In, source: c.source()}`。
  - 会话任务处理 `Output` 的顺序：写日志 → 历史缓冲 → 屏幕模型 → OSC133 → 唤醒等待者 → 分发。分发时对 `should_pause` 为真的订阅者发 `Paused` 并标记为暂停，之后跳过它。
  - 每 1 秒执行 `log.sync()`。
  - 收到 `Exited` 后记 Event、广播、从管理器中移除。
  - `CommandDone` 在会话从未出现过 OSC133 时退化为 `Quiet{1500}`，reason 为 `fallback_quiet`。
  - 断开、重连、输入开关变化、尺寸变化都写 `Event` 日志。

- [ ] **Step 1:** 写测试（`#[tokio::test]`，用一个测试内定义的 `FakeFactory`，`kind = "fake"`：write 的数据原样回显为 Output；`dedupe_key` 取 `params["key"]`）：
  - `readonly_cannot_write`：只读客户端 write 返回 `Readonly`
  - `input_disabled_blocks_all`：`set_input(false)` 后可写客户端 write 返回 `InputDisabled`；`set_input(true)` 后成功
  - `dedupe_returns_existing`：两次以相同 key 创建，第二次返回同一 id，bool 为 true
  - `log_records_sources`：ai 客户端和 human 客户端各写一次，日志文件里有两条 `in` 记录，source 分别为 `ai:a` 和 `human:h`，另有回显的 `out` 记录
  - `two_subscribers_both_receive`：两个订阅者都收到回显
  - `paused_subscriber_does_not_block_other`：订阅者 A 的接收端从不读、其队列被人为 `add(PAUSE_BYTES + 1)`，此时写入 → A 收到 `Paused`，B 仍收到 Output；A 调 `resume` 后拿到快照
  - `dropped_subscriber_is_removed`：丢弃订阅者的接收端后继续写入不 panic，`info().clients` 变为 0
  - `high_rate_no_subscribers_bounded`：fake 回显 20 MB 数据 → `read_since(0, usize::MAX).data.len() <= 4 MB`，日志文件中 out 数据总长 20 MB
  - `wait_regex_and_timeout`：写 `b"hello"` 后 `wait(Regex "hel+o")` 的 matched 为 true；`wait(Regex "zzz", 200ms)` 的 reason 为 `timeout`
  - `wait_command_done_fallback`：没有 OSC133 时 `CommandDone` 的 reason 为 `fallback_quiet`
- [ ] **Step 2:** 运行 `cargo test session::tests`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: 会话管理器与权限检查点`。

### Task 7: 协议定义与协议文档

**Files:**
- Create: `src/protocol.rs`, `docs/protocol.md`

**Interfaces:**
- Produces:
  - `ClientHello { version: u32, name: String, role: Role, readonly: bool, auth: Option<Value> }`，JSON 带 `"type":"hello"`
  - `ServerWelcome { version: u32, conn_id: u64, server_pid: u32 }`，带 `"type":"welcome"`
  - `Request { id: u64, body: RequestBody }`，`RequestBody` 用 serde `tag = "type"`、蛇形命名：
    - `ListSessions`
    - `CreateSession { kind, name: Option<String>, params: Value }`
    - `CloseSession { session: String }`
    - `Subscribe { session }`、`Unsubscribe { session }`、`Continue { session }`
    - `Write { session, data: Vec<u8> /* base64 */ }`
    - `Resize { session, cols, rows }`
    - `SetInput { session, enabled }`
    - `Screen { session }`
    - `ReadHistory { session, since: u64, max: Option<usize> }`
    - `Wait { session, since: u64, cond: WaitCond, timeout_ms: u64 }`
    - `ListSerialPorts`
    - `ExportLog { session, format: "text"|"raw" }`
  - 响应：`{"id":N,"type":"ok","result":{...}}` 或 `{"id":N,"type":"error","code":"<CoreError::code>","message":"..."}`；事件：`{"type":"event","event":"<蛇形名>",...字段}`
  - 二进制帧：`[sub_id: u32 大端][frame_type: u8: 0=output 1=snapshot 2=replay][data]`；`encode_frame(sub: u32, ty: u8, data: &[u8]) -> Vec<u8>`、`decode_frame(&[u8]) -> Option<(u32, u8, &[u8])>`
  - `Subscribe` 的结果是 `{"sub": u32}`，sub 是本连接内分配的短 id；快照随后以 `frame_type = 1` 的二进制帧发出
  - `Paused` 以事件 `{"event":"paused","session":id}` 发给对应客户端
- [ ] **Step 1:** 写测试：`hello_roundtrip`、`request_write_base64`（`data` 字段为 base64 字符串）、`frame_roundtrip`、`decode_frame_short_is_none`（少于 5 字节返回 None）、`unknown_type_is_error`。
- [ ] **Step 2:** 运行，期望失败。
- [ ] **Step 3:** 实现，并写 `docs/protocol.md`：内容包括连接与握手、全部请求和结果字段的示例 JSON、事件列表、二进制帧格式、错误码、Origin 规则。这份文档是写给以后的客户端开发者的。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: WebSocket 协议定义与文档`。

### Task 8: WebSocket 服务、发现文件、单实例、空闲退出

**Files:**
- Create: `src/server/mod.rs`, `src/server/discovery.rs`, `tests/common/mod.rs`, `tests/server_it.rs`

**Interfaces:**
- Consumes: Task 6、7。
- Produces:
  - `struct ServerOptions { home: PathBuf, port: u16, allowed_origins: Vec<String>, idle_exit: bool }`
  - `async fn run_server(opts: ServerOptions) -> anyhow::Result<()>`
  - `struct Discovery { port: u16, pid: u32, version: String }`；`discovery::read(run_dir) -> Option<Discovery>`；写入时先写临时文件再改名；`discovery::acquire_lock(run_dir) -> anyhow::Result<std::fs::File>`，用 fs4 加排他锁，失败表示已有 core 在运行
- 行为：
  - 握手阶段检查 Origin，只接受 `/v1` 路径。首帧必须是 `hello`，否则发送 error 后关闭连接。
  - 每个连接有一个读任务和一个写任务；订阅帧通过 OutQueue 计量。
  - 连接断开时取消该连接的全部订阅。
  - 空闲退出：`idle_exit` 为 true 时，会话数由大于 0 变为 0 时退出；会话数和连接数同时为 0 并持续 30 秒时也退出（防止自动拉起后无人使用一直挂着）。退出时删除 `core.json`。
- `tests/common`：`start_server(home) -> (port, JoinHandle)`，进程内运行 `run_server`，`port = 0`，等 `core.json` 出现后读出端口；另有简单的 WS 测试客户端辅助函数。

- [ ] **Step 1:** 写集成测试 `tests/server_it.rs`（终端用 `cmd.exe` / `/bin/sh` 交互式）：
  - `two_clients_share_terminal`：A（ai）创建会话，A 和 B（human）都订阅；A 写 `echo from_a\r`，B 写 `echo from_b\r` → 两个客户端各自在 10 秒内收到的二进制输出都同时包含 `from_a` 和 `from_b`
  - `readonly_client_rejected`：只读客户端发 write，收到 `code == "readonly"`
  - `input_off_rejects`：set_input false 后写入，收到 `input_disabled`
  - `origin_rejected`：握手带 `Origin: http://evil.example` 的连接失败（HTTP 403）；不带 Origin 的连接成功
  - `client_drop_mid_stream`：B 订阅后直接断开 TCP，A 继续写入并能收到输出，`list_sessions` 中 clients 为 1
  - `log_has_both_sources`：上面的场景结束后 `export_log text` 的结果同时包含 `ai:` 和 `human:` 前缀的输入行
  - `idle_exit_after_last_close`：`idle_exit = true`，创建再关闭会话 → `run_server` 在 3 秒内返回，`core.json` 被删除
  - `second_instance_fails_lock`：已有锁时 `acquire_lock` 返回 Err
- [ ] **Step 2:** 运行 `cargo test --test server_it`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: WebSocket 服务、发现文件与空闲退出`。

### Task 9: 客户端库、自动拉起、CLI 基本命令

**Files:**
- Create: `src/client.rs`, `src/cli/commands.rs`; Modify: `src/main.rs`; Test: `tests/cli_it.rs`

**Interfaces:**
- Produces:
  - `CoreClient::connect(home: &Path, hello: ClientHello, autostart: bool) -> anyhow::Result<CoreClient>`：读 `core.json` 并尝试连接；文件不存在或连接失败时，如果 `autostart` 为 true，就以 `current_exe() server` 启动独立的后台进程（Windows 使用 `CREATE_NO_WINDOW | DETACHED_PROCESS`，并把 `SHARECORE_HOME` 传给子进程），然后每 100 ms 轮询一次，最多 5 秒
  - `async fn request(&self, body: RequestBody) -> Result<Value, ClientError>`，其中 `ClientError::Core { code, message }` / `ClientError::Io`
  - `fn events(&self) -> broadcast::Receiver<Value>`、`fn frames(&self) -> mpsc::UnboundedReceiver<(u32, u8, Vec<u8>)>`（只能取一次）
  - CLI：
    - `new terminal [--name N] [--program P] [--cwd D] [-- ARGS...]`
    - `new serial --port P [--baud B] [--data-bits] [--parity] [--stop-bits] [--flow] [--no-reconnect] [--name N]`
    - `ls [--json]`，列为：ID、NAME、KIND、TARGET（summary）、CREATOR、CREATED（本地时间）、CLIENTS、STATE
    - `kill <session>`
    - `export <session|log-path> [--format text|raw] [-o FILE]`：先按会话查找，找不到且参数是存在的文件则直接读文件导出
    - `logs`：列出 `<home>/logs` 下的文件，最新的在前
    - `ports`
  - `sharecore server` 子命令：`run_server(ServerOptions { idle_exit: true, port: 0, .. })`
- [ ] **Step 1:** 写测试 `tests/cli_it.rs`（用 `env!("CARGO_BIN_EXE_sharecore")`，每个测试使用独立的临时 `SHARECORE_HOME`）：
  - `autostart_and_ls`：`new terminal --name t1` 成功（自动拉起 core）；`ls` 的输出包含 `t1` 和 `terminal`；`kill t1` 后 core 在 3 秒内退出（`core.json` 消失）
  - `stale_discovery_restarts`：手写一个 `core.json` 指向未被监听的端口 → `ls` 仍然成功，并且 `core.json` 中的端口被更新
  - `export_closed_session_by_path`：`new` 后 `kill`，`logs` 输出中至少有一个路径；对该路径执行 `export` 成功，输出包含 `# session`
- [ ] **Step 2:** 运行 `cargo test --test cli_it`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: 客户端库、自动拉起与 CLI 基本命令`。

### Task 10: `attach` 命令

**Files:**
- Create: `src/cli/attach.rs`; Modify: `src/main.rs`

**Interfaces:**
- Produces:
  - `attach <session> [-r] [--name N]`，以 human 身份连接，名字缺省为本机用户名
  - `fn key_to_bytes(ev: &crossterm::event::KeyEvent) -> Option<Vec<u8>>`：可打印字符按 UTF-8 输出；Enter → `\r`；Backspace → `\x7f`；Tab → `\t`；Esc → `\x1b`；方向键 → `\x1b[A/B/C/D`；Home/End → `\x1b[H` / `\x1b[F`；Delete → `\x1b[3~`；PageUp/PageDown → `\x1b[5~` / `\x1b[6~`；Ctrl+字母 → 字母值 & 0x1f；F1–F4 → `\x1bOP`…`\x1bOS`
  - 脱离：先按 `Ctrl+]`（0x1d），再按 `d` 脱离；连按两次 `Ctrl+]` 发送一个 0x1d；`Ctrl+]` 后按其他键则两者都原样发送
  - 粘贴事件（`Event::Paste`）原样发送；本地终端尺寸变化且会话是终端时发 resize；attach 时先按本地尺寸发一次 resize（"谁最后设置用谁的"）
  - 只读模式下丢弃所有按键（脱离键除外）
  - 会话退出或关闭时恢复终端并以退出码 0 退出；收到 paused 事件时自动发 `continue`
- [ ] **Step 1:** 写单元测试 `key_to_bytes_*`：覆盖 `'a'`、`'中'`、Enter、Ctrl+C（`\x03`）、Up、Delete、F1 各一个断言；`detach_state_machine`：输入序列 `[Ctrl+], d]` → Detach；`[Ctrl+], Ctrl+]]` → 发送 `[0x1d]`；`[Ctrl+], 'x']` → 发送 `[0x1d, b'x']`。
- [ ] **Step 2:** 运行，期望失败。
- [ ] **Step 3:** 实现（脱离状态机写成独立的纯函数结构，便于测试）。
- [ ] **Step 4:** 运行，期望通过。手动验证：`sharecore new terminal --name m1`，在另一个窗口执行 `sharecore attach m1`，输入 `dir` 有输出；按 `Ctrl+]` 再按 `d` 能脱离。
- [ ] **Step 5:** 提交 `feat: attach 命令`。

### Task 11: MCP 接入层

**Files:**
- Create: `src/mcp/mod.rs`; Modify: `src/main.rs`; Test: `tests/mcp_it.rs`

**Interfaces:**
- Produces：`sharecore mcp [--name N]`（名字缺省为 `claude`），以 ai 身份 autostart 连接。stdio 上按行传输 JSON-RPC 2.0，支持 `initialize`（回显客户端的 protocolVersion，capabilities 为 `{"tools":{}}`，serverInfo 的 name 为 `sharecore`）、`notifications/initialized`、`ping`、`tools/list`、`tools/call`。工具和参数如下：
  - `list_sessions {}`
  - `open_session { kind, name?, params? }`
  - `close_session { session }`
  - `write { session, text?, data_base64?, enter?: bool }`：text 和 data_base64 必须且只能给一个；enter 为 true 时在末尾追加 `\r`
  - `read { session, wait?: { type: "command_done"|"quiet"|"regex", ms?, pattern? }, timeout_ms?: 默认 10000, max_bytes?: 默认 65536 }`：返回自上次 read 以来的新输出。每个 MCP 进程为每个会话记录一个偏移量，首次读取从 0 开始。返回文本经过 `TextView` 处理，附带 `next`、`truncated`、`wait_reason`、会话状态
  - `screen { session }`
  - `set_input { session, enabled }`
  - `list_serial_ports {}`
  - `export_log { session, format?: "text"|"raw" }`
- 工具出错时返回 `isError: true`，内容为 `<code>: <message>`。工具的 description 用中文写清用途，并说明"人可以通过 `sharecore ls` / `sharecore attach` 看到 AI 的会话"。
- [ ] **Step 1:** 写测试 `tests/mcp_it.rs`：启动 `sharecore mcp` 子进程（临时 home），依次执行 initialize → tools/list（包含 9 个工具名）→ open_session terminal（Windows 用 `cmd.exe`）→ `write { text: "echo mcp_ok", enter: true }` → `read { wait: {type: "regex", pattern: "mcp_ok\\s*\\r?\\n"} }`，返回文本包含 `mcp_ok` → `export_log` 文本包含 `ai:claude >>` → close_session。
- [ ] **Step 2:** 运行 `cargo test --test mcp_it`，期望失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 运行，期望通过。
- [ ] **Step 5:** 提交 `feat: MCP 接入层`。

### Task 12: 收尾验证

- [ ] **Step 1:** 运行 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`，期望全部通过。
- [ ] **Step 2:** 运行 `rustup target add x86_64-unknown-linux-gnu` 后执行 `cargo check --target x86_64-unknown-linux-gnu`，期望通过（验证 Linux 可编译）。
- [ ] **Step 3:** 端到端手动验证：在项目 `.mcp.json` 之外，用 `sharecore mcp` 跑一遍 tools 调用；同时在另一个窗口 `sharecore attach`，能实时看到 AI 的输入和输出；`sharecore export` 能看到双方来源。
- [ ] **Step 4:** 写 `README.md`：内容包括构建、子命令、接入 Claude Code 的 MCP 配置示例、日志位置。
- [ ] **Step 5:** 提交 `docs: README 与收尾`。
