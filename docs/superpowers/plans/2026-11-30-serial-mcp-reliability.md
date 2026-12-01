# ShareCore 串口与 MCP 可靠性实施计划

> **实施方式：** kgg 已选择 Native，由当前会话按任务顺序直接实施。每个任务提交一次。

**目标：** 修复串口 Agent 输入、串口发送速率和多终端 Attach 问题，提供可编辑的串口默认参数，并让用户选择 Claude Code 或 Codex 做一次用户级 MCP 接入。

**架构：** Rust core 在 MCP 层为串口文本写入补默认回车，在串口后端按 8 字节 / 15 毫秒节流。VS Code 每个 Pseudoterminal 使用独立 WebSocket 客户端；串口默认参数保存在应用级设置；AI 接入通过选择器调用 Claude 或 Codex 原生 CLI 写入用户级配置。

**技术栈：** Rust、Tokio、TypeScript、VS Code Extension API、Claude Code CLI、Codex CLI、Cargo、npm、VSIX。

**设计稿：** [2026-11-30-serial-mcp-reliability-design.md](../specs/2026-11-30-serial-mcp-reliability-design.md)（kgg 已批准）

## 全局约束

- 新增用户界面文字、文档与代码注释使用中文。
- 不增加 VS Code Terminal 面板或终端下拉菜单入口；沿用左侧 ShareCore 会话视图和命令面板。
- MCP 串口 `write.text` 缺省追加 `\r`；应用级 `sharecore.serialDefaults.appendEnter` 控制默认行为，`enter` 可单次覆盖；`data_base64` 缺省保持原始字节。
- 所有串口写入跨多次调用累计；每发送完 8 字节暂停 15 毫秒，包括最后一组恰为 8 字节的写入。
- 每个 VS Code Terminal Attach 独占一个 `CoreClient`；管理视图仍使用扩展级共享客户端。
- `sharecore.serialDefaults.*` 与 `sharecore.home` 使用应用级范围，避免工作区间默认值和数据目录不一致。
- Claude 使用 User 作用域；Codex 使用用户级配置；只修改用户从选择器选中的客户端。
- 不新增或运行测试套件。按任务执行 TypeScript 编译、Rust release 构建和最终 Windows x64 VSIX 打包。

## 重点复核

1. MCP `write` 的文本与 base64、终端与串口、`enter` 显式 true/false 和未提供四种组合须保持各自语义。
2. 串口写入部分成功、跨 8 字节边界和末尾完整 8 字节时仍保持字节顺序，并准确执行等待。
3. 多个终端 Attach 同一会话时，关闭、退出或重连其中一个不能取消其他终端的订阅。
4. 串口默认端口不存在或参数被单次覆盖时，不得阻止用户选择有效值或修改用户级默认值。
5. Claude/Codex CLI 不存在、Windows 脚本包装器、同名配置冲突和替换失败时，原配置须保留或给出恢复信息。

---

### 任务 1：为 MCP 串口文本写入补回车并限制发送速率

**文件：**

- 修改：`src/mcp/mod.rs`
- 修改：`src/backend/serial.rs`

**接口：**

- MCP `write` 执行阶段按会话类型决定默认回车：串口文本缺省追加 `\r`，终端文本缺省不追加；显式 `enter` 优先；base64 缺省不追加。
- `SerialBackend::write(&mut self, data: &[u8])` 跨多次调用累计为 8 字节一段发送，每段完整写出后暂停 15 毫秒再继续，包括最后一个完整 8 字节段。

- [x] **步骤 1：** 让 `ToolCall::Write` 保留原始 `text` / `data_base64` 来源和 `enter: Option<bool>`；执行写入前解析会话类型，再构造实际字节。
- [x] **步骤 2：** 更新 `write` 工具说明，明确串口文本默认追加回车、终端缺省不追加、base64 保持原始字节，以及 `enter` 的覆盖语义。
- [x] **步骤 3：** 在 `SerialBackend::write` 增加跨调用的 8 字节累计边界和 15 毫秒等待；每段共享现有部分写入、超时与断线处理，等待期间不持有串口链路锁。
- [x] **步骤 4：** 执行 Rust release 构建和插件 TypeScript 编译，检查结果成功。
- [x] **步骤 5：** 提交，提交说明：`fix: 修复 Agent 串口写入回车与节流`。

### 任务 2：隔离同一会话的多个 VS Code Terminal 订阅

**文件：**

- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/src/sessionTerminal.ts`

**接口：**

- 扩展级 `CoreClient` 继续服务会话列表和创建/关闭命令。
- 每个 `SharedSessionTerminal` 使用新建的 `CoreClient`，Terminal 关闭时取消该终端的订阅并释放该客户端。

- [x] **步骤 1：** 在打开会话 Terminal 时创建独立 `CoreClient`，并将其传给 `SharedSessionTerminal`。
- [x] **步骤 2：** 将 Terminal 关闭、会话结束和订阅失败的清理路径收敛到该终端自己的订阅与客户端；同时确保扩展停用时释放每个 Terminal 客户端，不得释放扩展级管理客户端。
- [x] **步骤 3：** 执行 `npm --prefix vscode-extension run compile`，检查 TypeScript 编译成功。
- [x] **步骤 4：** 提交，提交说明：`fix: 隔离多个 Attach 终端连接`。

### 任务 3：增加可修改的串口默认配置

**文件：**

- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/src/sessionCreation.ts`
- 修改：`vscode-extension/src/extension.ts`

**接口：**

- 新增应用级 `sharecore.serialDefaults` 配置：`port`、`baudRate`、`dataBits`、`parity`、`stopBits`、`flow`、`reconnect`。
- 注册 `sharecore.configureSerialDefaults` 命令，打开对应的 VS Code 用户设置。
- `createSerialSession` 从配置读取初始值；用户可在创建流程中覆盖单次会话参数。

- [x] **步骤 1：** 在扩展清单声明上述设置及默认值（115200、8、none、1、none、自动重连；默认端口为空），并限定为应用级。
- [x] **步骤 2：** 修改串口端口与参数 QuickPick，使设置值成为默认选项；默认端口不在当前列表时仍允许选择其他端口。
- [x] **步骤 3：** 注册“配置串口默认参数”命令，打开 `sharecore.serialDefaults` 设置页。
- [x] **步骤 4：** 执行 `npm --prefix vscode-extension run compile`，检查 TypeScript 编译成功。
- [x] **步骤 5：** 提交，提交说明：`feat: 增加可编辑的串口默认参数`。

### 任务 4：支持 Claude Code 或 Codex 的用户级 MCP 接入

**文件：**

- 修改：`vscode-extension/src/claudeMcp.ts`
- 新建：`vscode-extension/src/codexMcp.ts`
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/package.json`

**接口：**

- 新增 `sharecore.connectMcp` 与 `sharecore.disconnectMcp` 命令；用户选择 Claude Code 或 Codex。
- Claude 注册/移除限制在 User 作用域；Codex 使用 `codex mcp add/remove` 的用户级配置。
- 新增 `sharecore.codexPath`；`sharecore.claudePath`、`sharecore.codexPath` 与 `sharecore.home` 使用应用级设置。

- [x] **步骤 1：** 增加客户端选择器和统一连接/断开命令，不再要求打开或选择工作区。
- [x] **步骤 2：** 将 Claude 接入从项目 Local 改为 User 作用域；同配置时幂等，冲突时确认替换，失败时恢复旧配置或给出备份恢复说明。
- [x] **步骤 3：** 实现 Codex 用户级接入：用 `codex mcp get --json` 检查同名项，调用 `codex mcp add` 注册；可由 CLI 原样恢复的冲突项在确认后替换，含 CLI 无法原样恢复自定义选项的条目先停止并提示手动备份处理，失败时恢复或说明恢复方式。
- [x] **步骤 4：** 将 `SHARECORE_HOME` 与插件 `sharecore.home` 保持一致，分别以 `--env` / `--env KEY=VALUE` 传给被选客户端。
- [x] **步骤 5：** 在 Windows 解析 Claude/Codex CLI 包装器到可直接启动的程序，不经 shell 拼接命令参数。
- [x] **步骤 6：** 执行 TypeScript 编译，检查新增客户端模块和命令成功编译。
- [x] **步骤 7：** 提交，提交说明：`feat: 增加 Claude 与 Codex 用户级 MCP 接入`。

### 任务 5：更新中文说明并生成 Windows x64 VSIX

**文件：**

- 修改：`vscode-extension/README.md`
- 修改：根目录 `README.md`
- 修改：`docs/superpowers/plans/2026-11-30-serial-mcp-reliability.md`

- [x] **步骤 1：** 更新插件说明，写清串口默认回车、8 字节 / 15 毫秒发送节流、多 Attach 独立工作、串口默认设置编辑和 Claude/Codex 用户级接入。
- [x] **步骤 2：** 更新根 README，说明一台机器只需为所选客户端接入一次；提醒 Claude 同名项目级配置优先于 User 配置。
- [x] **步骤 3：** 核对默认参数、`enter` 覆盖和用户级配置作用范围的文档与实现一致；确认不把 Terminal detach 描述为关闭会话。
- [x] **步骤 4：** 执行 `npm --prefix vscode-extension run compile` 与 `node scripts/package-vsix.mjs --target win32-x64`；确认生成 Windows x64 VSIX。
- [x] **步骤 5：** 核对 VSIX 中包含 `bin/win32-x64/sharecore.exe`、扩展编译产物和运行时依赖；确认 Git 工作区不跟踪构建产物。
- [x] **步骤 6：** 提交，提交说明：`docs: 更新串口与全局 MCP 使用说明`。

### 后续修正：配置自动回车、修复旧 core 缓存并自动升级运行中 core

**文件：**

- 修改：`src/mcp/mod.rs`
- 修改：`Cargo.toml`、`Cargo.lock`
- 修改：`vscode-extension/package.json`、`vscode-extension/package-lock.json`
- 修改：`vscode-extension/src/claudeMcp.ts`、`vscode-extension/src/codexMcp.ts`
- 修改：`vscode-extension/src/runtime.ts`、`vscode-extension/src/coreClient.ts`
- 修改：根目录与插件 README、设计稿

- [x] **步骤 1：** 增加应用级 `sharecore.serialDefaults.appendEnter`，默认开启；Claude/Codex MCP 启动环境接收配置，`write.enter` 显式值仍优先。
- [x] **步骤 2：** 提取 core 时用二进制哈希隔离缓存；版本不匹配时关闭旧 core 的会话并自动重启新版本。
- [x] **步骤 3：** 将 Cargo 与扩展版本号一并升至 `0.1.2`，更新说明并注明升级会结束旧会话。
- [x] **步骤 4：** 执行 Rust release 构建、TypeScript 编译和 Windows x64 VSIX 打包；不运行测试。

