# ShareCore VS Code 插件实施计划

状态：kgg 已于 2026-11-30 批准

> 实施者按任务顺序完成，每步保留可独立编译或打包的结果。使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 执行；是否采用子代理在本计划审阅后确定。

**目标：** 交付一套 VS Code 桌面插件，并在各目标平台的 VSIX 中内置对应的 sharecore release 二进制。

**架构：** TypeScript 扩展通过 Node WebSocket 直接连接 sharecore v1 协议。会话树用于查看、创建、attach 和关闭；VS Code `Pseudoterminal` 承载终端/串口会话。插件把目标平台二进制从 VSIX 复制到稳定的全局存储目录，并用 Claude Code CLI 为当前项目注册 Local MCP server。

**技术栈：** TypeScript、VS Code Extension API、Node.js、`ws`、`@vscode/vsce`、Rust `cargo build --release`。

**设计稿：** `docs/superpowers/specs/2026-11-30-vscode-extension-design.md`（kgg 已批准）

## 全局约束

- 新增界面、README、计划和代码注释使用中文。
- VSIX 首版目标为 `win32-x64`、`linux-x64`、`darwin-x64`、`darwin-arm64`。
- 每个平台专用 VSIX 只携带该目标的 release core；调试二进制不得进入安装包。
- Rust 构建使用仓库现有 `Cargo.lock` 和 `cargo build --release --locked`。
- 使用 sharecore WebSocket v1 和 MCP 工具，不改变 core 会话协议或工具 schema。
- core 只监听 `127.0.0.1`；客户端不发送 `Origin`；扩展关闭/Terminal dispose 只 detach，不关闭会话。
- Claude 接入使用 `claude mcp add --scope local` 注册当前项目配置；不写工作区 `.mcp.json`，不代替用户接受 Claude 的审批或信任提示。
- `sharecore.home` 非空时优先作为 home；否则继承 `SHARECORE_HOME`，再按平台默认目录查找 `run/core.json`。
- 本地交付生成 Windows x64 VSIX；其余三个平台由目标平台构建任务生成 VSIX。只打包，不发布到 Marketplace。
- 沿用仓库本地提交习惯：每个完成的独立任务提交一次，不推送远端。

## 实现时重点复核

1. 发现文件缺失或过期、core 已被另一客户端启动、两个扩展实例同时启动时，插件都应最终连接到唯一 core，不因竞争启动覆盖发现文件。
2. 二进制输出帧可能在 UTF-8 多字节字符中间切分；终端显示需保持增量解码状态，detach 与重连不应让会话本身丢失数据。
3. `paused`、`events_lagged`、串口断开/重连、终端退出事件必须分别走恢复或状态刷新路径，不能误关其他会话。
4. Claude CLI 路径包含空格、命令不存在、同名 MCP 已存在、core 文件被 MCP 进程占用时，要给出可操作提示并保留原配置。
5. VSIX 必须匹配 Rust 目标平台：路径/文件名错误、release 二进制缺失或目标不匹配时，打包步骤失败，不生成缺少 core 的包。

---

## 文件布局

| 文件 | 职责 |
|---|---|
| `vscode-extension/package.json` | VS Code 扩展清单、命令、视图、设置、依赖与构建脚本 |
| `vscode-extension/tsconfig.json` | TypeScript 编译设置 |
| `vscode-extension/.vscodeignore` | 排除源码依赖和构建中间文件，只保留运行时文件与目标二进制 |
| `vscode-extension/src/extension.ts` | 激活扩展、注册命令和视图、管理生命周期 |
| `vscode-extension/src/protocol.ts` | sharecore v1 消息、会话类型与二进制帧类型 |
| `vscode-extension/src/runtime.ts` | 解析目标平台、提取内置 core 到稳定全局路径 |
| `vscode-extension/src/coreClient.ts` | core 发现/启动、WebSocket 握手、请求应答与事件/帧分发 |
| `vscode-extension/src/sessionProvider.ts` | 会话 TreeView 数据源与刷新 |
| `vscode-extension/src/sessionTerminal.ts` | `Pseudoterminal` attach、输入、resize、detach |
| `vscode-extension/src/sessionCreation.ts` | 新建终端/串口的 VS Code 输入流程 |
| `vscode-extension/src/claudeMcp.ts` | core 解压、Claude CLI 注册/断开及冲突处理 |
| `scripts/package-vsix.mjs` | 构建目标 Rust 二进制、暂存二进制并生成平台 VSIX |
| `.github/workflows/package-vsix.yml` | 四目标构建矩阵并上传 VSIX 工件，不执行发布 |
| `vscode-extension/README.md` | 中文安装、操作、Claude 接入和故障排查说明 |
| `.gitignore` | 忽略插件 node_modules、dist、暂存二进制和生成的 VSIX |

实现中可以增减私有辅助文件，但上述对外接口和模块职责保持稳定。

---

### Task 1：建立 VS Code 扩展骨架

**文件：**

- 新建：`vscode-extension/package.json`
- 新建：`vscode-extension/package-lock.json`
- 新建：`vscode-extension/tsconfig.json`
- 新建：`vscode-extension/.vscodeignore`
- 新建：`vscode-extension/src/extension.ts`
- 修改：`.gitignore`

**接口：**

- 产出：扩展入口 `activate(context: vscode.ExtensionContext): void` 与 `deactivate(): Promise<void>`。
- 产出：`npm run compile` 执行 TypeScript 编译，入口产物为 `dist/extension.js`。
- 产出：扩展命令前缀固定为 `sharecore.*`，视图 id 固定为 `sharecore.sessions`。

- [x] **步骤 1：** 建立扩展清单，声明 `main`、`engines.vscode`、桌面 Node 扩展种类、命令/视图占位和中文显示名称。
- [x] **步骤 2：** 加入 `typescript`、`@types/node`、`@types/vscode`、`ws`、`@types/ws` 与 `@vscode/vsce`，锁定依赖生成 `package-lock.json`。
- [x] **步骤 3：** 配置 CommonJS 输出到 `dist/`，加入最小入口并注册一个可见命令。
- [x] **步骤 4：** 运行 `npm run compile`；预期生成 `dist/extension.js` 且退出码为 0。
- [x] **步骤 5：** 更新 `.gitignore`，排除 `node_modules/`、`dist/`、`bin/`、打包暂存目录与 `*.vsix`。
- [x] **步骤 6：** 提交骨架，提交说明：`feat: 建立 VS Code 扩展骨架`。

### Task 2：实现 core 运行时与 WebSocket v1 客户端

**文件：**

- 新建：`vscode-extension/src/protocol.ts`
- 新建：`vscode-extension/src/runtime.ts`
- 新建：`vscode-extension/src/coreClient.ts`
- 修改：`vscode-extension/src/extension.ts`

**接口：**

- `CoreSession`：字段 `id`、`name`、`kind`、`state`、`summary`、`clients`、`input_enabled`、`size`。
- `CoreFrame`：字段 `sub: number`、`type: number`、`data: Uint8Array`。
- `ensureBundledCore(context, target): Promise<string>`：读取 VSIX 内 `bin/<target>/` 的匹配二进制，复制到 `context.globalStorageUri` 稳定路径并返回可执行路径。
- `CoreClient.connect(): Promise<void>`：发现或启动 core，完成 hello/welcome。
- `CoreClient.request<T>(body: RequestBody): Promise<T>`：递增 id，匹配 ok/error；事件不当作应答。
- `CoreClient.subscribe(session: string): Promise<number>`、`unsubscribe(session: string): Promise<void>`、`write(session: string, data: Uint8Array): Promise<void>`、`resize(session: string, cols: number, rows: number): Promise<void>`。
- 事件/帧使用 VS Code `EventEmitter<CoreEvent>` 和 `EventEmitter<CoreFrame>` 对外发布；`dispose(): Promise<void>` 关闭连接并结束事件源。

- [x] **步骤 1：** 在 `protocol.ts` 定义握手、请求、应答、错误、事件、帧类型和常量。帧解析使用 4 字节大端 `sub`、1 字节 `type`，其余为原始 payload；`write` 的数据字段按协议 base64 编码。
- [x] **步骤 2：** 在 `runtime.ts` 依据 `process.platform`/`process.arch` 解析 `bin/<target>/sharecore[.exe]`，复制到全局存储的稳定路径；POSIX 设置执行权限。复制失败或二进制缺失时给出目标路径和错误详情。
- [x] **步骤 3：** 实现 home 路径优先级：扩展设置 `sharecore.home`、环境变量 `SHARECORE_HOME`、平台默认目录。读取 `<home>/run/core.json` 并校验端口。
- [x] **步骤 4：** 实现连接和自启动：先尝试发现文件；不能连接时启动内置 `sharecore server`，每 100 ms 轮询，最多等待 5 秒；遇到并发启动或 `already running` 后继续尝试连已有实例。
- [x] **步骤 5：** 使用 `ws` 建立不带 `Origin` 的 Node WebSocket，发送 `hello`（版本 1、人类角色、只读 false、名称取 `sharecore.clientName`，缺省 `vscode`），收到 `welcome` 后才允许发请求。
- [x] **步骤 6：** 实现 pending id 映射、事件广播、二进制帧解析、错误处理、关闭和重连入口；无效或过期发现文件不能使客户端卡住。
- [x] **步骤 7：** 从扩展激活生命周期创建/释放 `CoreClient`，把连接错误写入 `ShareCore` OutputChannel 并通知用户。
- [x] **步骤 8：** 运行 `npm run compile`；预期客户端模块与入口编译成功。
- [x] **步骤 9：** 提交 core 客户端与运行时，提交说明：`feat: 增加 sharecore WebSocket 客户端`。

### Task 3：增加会话视图与列表/关闭命令

**文件：**

- 新建：`vscode-extension/src/sessionProvider.ts`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/src/coreClient.ts`

**接口：**

- `SessionTreeProvider.refresh(): Promise<void>` 请求 `list_sessions` 并触发树刷新。
- `SessionTreeItem` 显示会话名、类型、摘要、状态、订阅客户端数和输入开关。
- 注册命令：`sharecore.refreshSessions`、`sharecore.attachSession`、`sharecore.closeSession`。

- [x] **步骤 1：** 注册 `sharecore.sessions` TreeView，树项区分终端/串口与运行中/断开/退出状态。
- [x] **步骤 2：** 监听 `session_created`、`session_closed`、`exited`、`disconnected`、`reconnected` 和 `input_changed`，更新对应树项。
- [x] **步骤 3：** 对 `events_lagged` 重新请求列表；手动刷新命令也请求 `list_sessions`。
- [x] **步骤 4：** 实现显式关闭会话命令，调用 `close_session`，关闭前确认会结束会话进程/释放串口。
- [x] **步骤 5：** `attachSession` 命令支持从树项或 QuickPick 选择现有会话，并交由后续 `SharedSessionTerminal` 打开。
- [x] **步骤 6：** 运行 `npm run compile`；预期视图、命令和客户端事件类型编译成功。
- [x] **步骤 7：** 提交会话视图，提交说明：`feat: 增加会话管理视图`。

### Task 4：实现 VS Code Terminal attach/detach

**文件：**

- 新建：`vscode-extension/src/sessionTerminal.ts`
- 修改：`vscode-extension/src/coreClient.ts`
- 修改：`vscode-extension/src/extension.ts`

**接口：**

- `SharedSessionTerminal` 实现 `vscode.Pseudoterminal`，构造参数为 `CoreClient`、`CoreSession` 和 `readonly`。
- 提供 `open(dimensions)`、`close()`、`handleInput(data)`、`setDimensions(dimensions)`。
- Terminal 标题为 `ShareCore: <会话名>`，显示于 VS Code Terminal 面板。

- [x] **步骤 1：** 创建 Pseudoterminal；订阅会话，保存返回的 `sub` id，并仅处理与该终端对应的帧。
- [x] **步骤 2：** 快照帧前写入 `\x1b[H\x1b[2J` 清屏序列；使用持续的 `TextDecoder("utf-8")` 将快照/回放/输出字节增量解码后发给 `onDidWrite`，避免多字节字符被帧切分时损坏。
- [x] **步骤 3：** 将 `handleInput` 的 UTF-8 字节经 `write` 请求发给 core；串口/终端由同一输入通路处理。`input_disabled` 等写入错误显示为中文提示，不结束 attach。
- [x] **步骤 4：** 初始尺寸和尺寸变化调用 `resize`；串口会话忽略尺寸变化。
- [x] **步骤 5：** 收到 `paused` 时调用 `continue`，等新快照/回放后恢复显示；连接事件异常时在终端内显示中文状态提示。
- [x] **步骤 6：** Terminal dispose 时 unsubscribe 并释放本地资源；不得调用 `close_session`。退出/关闭 core 会话事件只关闭对应 Terminal。
- [x] **步骤 7：** 运行 `npm run compile`；预期 Pseudoterminal 与会话命令编译成功。
- [x] **步骤 8：** 提交 attach 实现，提交说明：`feat: 在 VS Code Terminal 中 attach 会话`。

### Task 5：实现新建终端和串口会话流程

**文件：**

- 新建：`vscode-extension/src/sessionCreation.ts`
- 修改：`vscode-extension/src/sessionProvider.ts`
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/package.json`

**接口：**

- `createTerminalSession(client, workspaceFolder?): Promise<CoreSession | undefined>`：以首个 workspace folder 为默认 `cwd`，可选择名称；用户取消输入时返回 `undefined`。
- `createSerialSession(client): Promise<CoreSession | undefined>`：枚举端口并收集串口参数；用户取消选择时返回 `undefined`。
- 注册命令：`sharecore.createTerminal`、`sharecore.createSerial`。

- [x] **步骤 1：** 实现创建终端命令，名称可选，工作目录缺省为当前首个工作区；参数按 core 的 `create_session` schema 发送。
- [x] **步骤 2：** 实现串口端口 QuickPick，数据来自 `list_serial_ports`，显示端口名和描述。
- [x] **步骤 3：** 通过 QuickPick/InputBox 收集波特率、数据位、校验位、停止位、流控、自动重连和可选会话名；缺省值固定为 `115200/8/none/1/none/reconnect=true`。
- [x] **步骤 4：** 成功创建后刷新树并可选择立即 attach；串口端口已占用等 core 错误映射为中文提示，不丢失错误原因。
- [x] **步骤 5：** 运行 `npm run compile`；预期创建流程与视图入口编译成功。
- [x] **步骤 6：** 提交创建流程，提交说明：`feat: 增加终端和串口会话创建`。

### Task 6：实现内置二进制提取与 Claude Code MCP 接入

**文件：**

- 新建：`vscode-extension/src/claudeMcp.ts`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/src/coreClient.ts`（统一向 core 子进程传入已解析的绝对 home）

**接口：**

- 消费 Task 2 的 `ensureBundledCore(context, target): Promise<string>`，取得 MCP 子进程使用的稳定 core 路径。
- `connectClaudeMcp(context, workspaceFolder): Promise<void>` 在当前项目 Local 作用域注册 `sharecore`。
- `disconnectClaudeMcp(workspaceFolder): Promise<void>` 移除当前项目 Local 作用域内由本插件注册的 `sharecore`。
- 设置：`sharecore.claudePath` 默认 `claude`；`sharecore.clientName` 默认 `vscode`；`sharecore.home` 默认空。

- [x] **步骤 1：** 根据 VSIX target 解析内置可执行文件名和路径；首次使用时复制到全局存储目录。POSIX 系统设置执行权限；复制失败或 MCP 进程占用文件时提供目标路径、关闭 MCP 后重试的提示和错误详情。
- [x] **步骤 2：** 使用 `child_process.spawn`（不经 shell 拼接）运行 Claude CLI；以 argv 传递 `mcp add --scope local sharecore -- <binary> mcp --name claude`，避免可执行路径含空格时解析错误。
- [x] **步骤 3：** 对同名条目采取幂等检查；配置一致时提示已连接，不一致时先征求替换选择，替换失败时恢复旧配置或清晰提示恢复步骤。
- [x] **步骤 4：** 提供断开命令，限定移除当前项目 Local scope 的 sharecore 项，不修改其他项目或作用域的条目。
- [x] **步骤 5：** 继承 `SHARECORE_HOME`；若 `sharecore.home` 明确设置，则通过 MCP CLI 的环境参数传入同一路径，保证插件和 Claude MCP 看到相同 core 数据目录。
- [x] **步骤 6：** 增加 `sharecore.connectClaude`、`sharecore.disconnectClaude` 命令；没有打开的 workspace folder、CLI 不存在、操作失败、同名冲突和 Claude 需要重连/审批时提供中文说明。
- [x] **步骤 7：** 运行 `npm run compile`；预期 MCP 注册模块编译成功。
- [x] **步骤 8：** 提交 Claude 接入，提交说明：`feat: 增加 Claude Code MCP 一键接入`。

### Task 7：构建四平台 release VSIX

**文件：**

- 新建：`scripts/package-vsix.mjs`
- 新建：`.github/workflows/package-vsix.yml`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/.vscodeignore`
- 修改：`.gitignore`

**目标映射：**

| VS Code target | Rust target | 包内文件 |
|---|---|---|
| `win32-x64` | `x86_64-pc-windows-gnu` | `bin/win32-x64/sharecore.exe` |
| `linux-x64` | `x86_64-unknown-linux-gnu` | `bin/linux-x64/sharecore` |
| `darwin-x64` | `x86_64-apple-darwin` | `bin/darwin-x64/sharecore` |
| `darwin-arm64` | `aarch64-apple-darwin` | `bin/darwin-arm64/sharecore` |

**接口：**

- `node scripts/package-vsix.mjs --target <target>`：release 编译或接收已构建的对应 Rust 二进制，检查文件存在后暂存并调用 `vsce package --target <target>`。
- 工件名：`artifacts/sharecore-vscode-<target>-<version>.vsix`。
- GitHub Actions 每个平台 runner 生成独立 VSIX 并上传 artifact；不发布 Marketplace。

- [x] **步骤 1：** 实现 target 到 Rust triple、VSIX target、二进制文件名的映射；未知 target 立即失败。
- [x] **步骤 2：** 实现 `cargo build --release --locked --target <triple>`、二进制暂存和 `vsce package --target <target>`；打包前检查二进制不是调试路径且目标文件存在。
- [x] **步骤 3：** 收紧 `.vscodeignore`，确保 VSIX 包含 `dist/`、正确的二进制和运行时依赖，不含 `node_modules` 开发依赖、Rust 源码和其他平台二进制。
- [x] **步骤 4：** 增加 GitHub Actions 四目标矩阵：Windows x64、Linux x64、macOS x64、macOS ARM64；Windows runner 安装 GNU/MinGW 构建工具，macOS 两个架构在相应 runner 上原生构建。
- [x] **步骤 5：** workflow 运行 `npm ci`、`npm run compile`、目标 Rust release build、目标 VSIX package，并上传四个命名 artifact；不得配置 publish token 或发布步骤。
- [x] **步骤 6：** 在当前 Windows x64 工作区运行 `node scripts/package-vsix.mjs --target win32-x64`；生成 `artifacts/sharecore-vscode-win32-x64-0.1.0.vsix`，包内含 `sharecore.exe`。
- [x] **步骤 7：** 提交目标打包与 CI，提交说明：`build: 打包四个平台的 VSIX`。

### Task 8：补充中文用户文档并生成本机交付包

**文件：**

- 新建：`vscode-extension/README.md`
- 修改：根目录 `README.md`
- 可选修改：`CHANGELOG.md`（若扩展清单要求）

- [ ] **步骤 1：** 编写中文插件说明：安装 VSIX、刷新/创建会话、attach/detach/关闭的区别、串口参数、Claude MCP 接入、首次审批和重连、二进制或端口错误排查。
- [ ] **步骤 2：** 根 README 增加插件目录、Windows x64 本地打包命令，以及其他平台 artifact 的获取方式；说明不发布 Marketplace。
- [ ] **步骤 3：** 从新开发者角度检查文档命令与脚本参数一致，并确认文档没有把“detach”描述为关闭会话。
- [ ] **步骤 4：** 最终运行 `npm run compile` 与 `node scripts/package-vsix.mjs --target win32-x64`；预期得到可安装 VSIX。
- [ ] **步骤 5：** 核对最终 `git status`，确认只提交源代码、锁文件、设计/计划和 workflow；构建产物留作本地交付或 CI 工件。
- [ ] **步骤 6：** 提交中文文档和最终调整，提交说明：`docs: 补充 VS Code 插件使用说明`。

---

## 交付清单

- VS Code 插件源码位于 `vscode-extension/`。
- Windows x64 本机包位于 `artifacts/`，可通过“从 VSIX 安装”导入。
- GitHub Actions 目标构建矩阵提供 Linux x64、macOS x64、macOS ARM64 VSIX 工件。
- 插件在 Terminal attach 的终端关闭时只断开客户端；显式关闭会话命令才结束 core 会话。
- Claude MCP 使用当前项目 Local 作用域；首次连接的审查/批准仍按 Claude Code 流程完成。
