# ShareCore VS Code 插件设计

日期：2026-11-30  
状态：kgg 已于 2026-11-30 批准

标注说明：**[用户定]** 是 kgg 已明确的要求；**[我定]** 是实现建议，审批时可以调整。

## 1. 意图

为现有 sharecore Rust core 提供一套可安装的 VS Code 桌面插件。插件仿照微软 Serial Monitor 的使用方式，把可交互的会话终端放到 VS Code Terminal 面板；同时提供会话管理入口，让人能选择并 attach core 中已经存在的终端或串口会话，并一键把 MCP 配置接入 Claude Code。

使用者是同时在 VS Code、串口设备和 Claude Code 间工作的开发者。成功时，用户能在 VS Code 里看到/输入终端或串口会话，Claude 能通过现有 sharecore MCP 工具接入同一个 core 会话；任一客户端 detach 不会关闭会话。**[用户定：VS Code 插件、模仿 Serial Monitor、Claude MCP 一键接入、attach 已有会话]**

本仓库当前已有 Rust core、终端与串口后端、WebSocket v1 协议、CLI attach 和 stdio MCP server。尚无 VS Code 扩展。微软 Serial Monitor 的 Marketplace 说明其显示于 VS Code Terminal 面板；其公开仓库已归档，提供 API/反馈信息而不含扩展实现源码。因此本设计仿照其终端工作流，不依赖或复制该扩展实现。

## 2. 目标、非目标和反目标

### 目标

- VS Code 桌面端能连接、启动和监控 sharecore core。
- 通过会话视图列出已有会话，按类型和状态查看；选择会话后在 Terminal 面板 attach。
- 在扩展中创建终端或串口会话。串口创建提供端口、波特率、数据位、校验位、停止位、流控和自动重连设置。
- Terminal 输入发往当前会话；终端尺寸变化发送 resize。终端结束或用户关闭 Terminal 时仅 detach。
- 显式“关闭会话”命令才关闭 core 中的会话。
- 提供“连接 Claude Code MCP”命令，将随插件安装的 core 可执行文件注册为当前项目的本地 MCP server。
- 将 sharecore core 原生二进制包含在 VSIX 中，首次使用时复制到 VS Code 全局存储的稳定目录；用户无需单独安装或配置 Rust 工具链。**[用户定]**
- 所有新增界面文字、文档和注释使用中文。**[用户定]**

### 非目标

- 接管 VS Code 自带的普通终端、其他程序启动的 shell、或第三方串口扩展的会话。core 只能共享由 sharecore 创建的会话。**[用户已澄清]**
- 修改 Rust core 的终端/串口行为、MCP 工具定义或 WebSocket 协议。
- Web 版 VS Code、远程扩展宿主、SSH 主机、远程访问、鉴权或 TLS。
- 发布 Marketplace、注册发布者或自动绕过 Claude Code 自身的 MCP 审批/工作区信任。
- 用此插件替换已有 VS Code Serial Monitor 扩展。

### 反目标

- 用户关闭 VS Code 的监视终端时误关底层会话或串口。
- 覆盖或丢弃用户原有 Claude MCP 配置。
- 连接失败时留下无法辨认的孤儿 core 进程，或使会话日志/历史失效。
- 让插件依赖用户手工构建/安装 sharecore，或让 MCP 配置引用短暂的 VS Code 扩展版本目录。

## 3. 约束

- 扩展使用 TypeScript 和 VS Code Extension API；core 继续使用 Rust。**[我定，沿用 VS Code 常规扩展技术栈]**
- 插件作为桌面 Node 扩展运行，使用 Node WebSocket 客户端直接连接 `ws://127.0.0.1:<port>/v1`。core 已拒绝带浏览器 `Origin` 的连接；Node 客户端不带该头。**[我定]**
- core 发现目录遵循 `SHARECORE_HOME`；未设置时按各平台 sharecore 本地数据目录规则查找 `run/core.json`。
- 扩展需携带各支持平台的 core 可执行文件。采用平台专用 VSIX，每个 VSIX 只放入其目标平台的 release 二进制；本机生成 Windows x64 包，CI/相应构建机生成其余平台包。首版目标为 `win32-x64`、`linux-x64`、`darwin-x64`、`darwin-arm64`。**[用户定：kgg 已确认首版覆盖 Windows x64、Linux x64、macOS x64 和 macOS ARM64]**
- 不把 `target/debug/sharecore.exe` 放入包。它是 114 MB 的调试构建；打包脚本必须用 release 二进制，并在文件缺失或目标平台不匹配时失败。
- Claude Code 本地 stdio MCP 仍通过 `sharecore mcp --name claude` 启动。项目作用域配置需要由 Claude Code 接受/批准；扩展只注册配置，不替用户接受信任或审批。

## 4. 方案对比

| 方案 | 优点 | 代价 | 结论 |
|---|---|---|---|
| A. 扩展直接连接 sharecore WebSocket，并用 VS Code `Pseudoterminal` 呈现会话 | 原生 Terminal 行为；可订阅事件、列出/创建/attach 现有会话；串口和终端都复用同一 core；UI 可做成完整会话面板 | 需在 TypeScript 实现协议请求关联、二进制帧、发现、重连和错误处理 | **选定，kgg 已选择** |
| B. 扩展只调用 `sharecore ls/new/attach` 等 CLI | 开发量较小，可直接复用 CLI attach | 状态轮询和交互体验较弱；创建、attach、错误状态散落在外部进程；会话视图难以实时更新 | 不选 |
| C. 调用微软 Serial Monitor 扩展 API | 可复用其串口 UI | 只覆盖直接串口访问，绕开 sharecore，无法共享已有终端和 MCP 会话；公开仓库没有实现源码 | 不满足目标，排除 |

二进制分发有两个选择：一个通用 VSIX 携带所有平台二进制，下载体积较大；或生成平台专用 VSIX，每个包只携带对应 release 可执行文件。选后者，以便 VS Code 按平台选择包，并避免将无关平台二进制重复放进每个包。**[我定]** VS Code 官方发布文档支持用 `vsce --target` 生成平台专用 VSIX。

## 5. 设计

### 5.1 插件界面

- 增加“ShareCore 会话”侧边视图，列出 core 中全部活动会话，显示会话名、终端/串口类型、摘要、运行状态、客户端数量和输入开关状态。
- 视图操作：刷新、创建终端、创建串口、attach 所选会话、关闭会话。关闭操作需和 detach 明确区分。
- Attach 时在 Terminal 面板创建名为 `ShareCore: <会话名>` 的终端。终端使用 `vscode.Pseudoterminal`：把 core 的快照/回放/增量帧写入 `onDidWrite`，把用户输入经 `onDidWrite` 发送到 core；尺寸变化发送 `resize`。
- 串口以文本监视为主，视图允许直接输入并发送文本。原始字节仍由 core 保存并记录；无法解码的字节在显示层使用替代字符，不修改 core 数据。
- Terminal dispose 发送 unsubscribe 并断开该 attach 客户端，不调用 `close_session`。单独的“关闭会话”命令调用 `close_session`。
- 状态变化由 core 事件推送；收到 `events_lagged` 后重新请求 `list_sessions`。收到 `paused` 时执行 `continue`，用新快照/回放恢复显示。

### 5.2 core 连接与进程生命周期

1. 首次使用时根据 `process.platform` 和 `process.arch` 选择 VSIX 内的二进制，将其复制到 `context.globalStorageUri` 下的稳定文件名；POSIX 系统设置可执行权限。
2. 用 `SHARECORE_HOME` 或平台默认目录读取 `run/core.json`。发现文件可连接时直接连接；不存在或过期时，以该内置二进制运行 `server` 并轮询发现文件。
3. 使用 WebSocket 握手：`version: 1`、`role: "human"`、扩展客户端名、`readonly: false`，不发送 Origin。
4. 对每个请求用递增 `id` 关联 `ok/error` 应答；统一分发 `event` 和二进制帧。帧头按协议解析 4 字节大端订阅 id、1 字节类型和原始 payload。
5. 插件断连时取消订阅和关闭客户端连接。core 按现有空闲策略管理进程；扩展退出时只清理自己启动且仍为空闲的 core 子进程，不关闭任何会话。
6. 连接错误在 OutputChannel 和用户通知中提供可操作信息，并允许重试。

### 5.3 Claude Code 接入

- 命令面板提供“ShareCore: 连接 Claude Code MCP”。它先确保内置二进制已解压，并通过 Claude Code CLI 注册 `sharecore` stdio 服务，命令为内置二进制路径加 `mcp --name claude`。
- 默认作用域为当前项目 Local：由 `claude mcp add --scope local sharecore -- <binary> mcp --name claude` 写入 Claude 用户配置中的当前项目项；不改工作区 `.mcp.json`，避免把本机 VS Code 数据目录写进可提交文件。**[我定]** Claude CLI 路径可用 `sharecore.claudePath` 设置覆盖，缺省为 PATH 中的 `claude`。
- 已存在同名配置时，插件检查/报告当前条目并请求替换或保持，不默默覆盖。用户可用“断开 Claude MCP”移除当前项目 Local 作用域内的 sharecore 条目。
- 成功后显示配置已写入，并提示 Claude Code 可能需要在 `/mcp` 中批准/重连或重新启动。该提示属于 Claude Code 的工作区信任和 MCP 审批流程，扩展不尝试绕过。
- 因二进制路径位于稳定的 VS Code 全局存储目录，扩展版本目录变化不会使 MCP 配置直接指向旧 VSIX 路径。升级时复制/替换二进制；若操作系统因 MCP 进程仍在运行而锁定文件，提示关闭 Claude MCP 进程后重试更新。

### 5.4 配置与打包

扩展设置：

| 设置 | 默认值 | 用途 |
|---|---|---|
| `sharecore.clientName` | `vscode` | 写入日志的人工客户端名 |
| `sharecore.claudePath` | `claude` | Claude Code CLI 路径 |
| `sharecore.home` | 空 | 可选覆盖 core home；空时继承 `SHARECORE_HOME` 或平台默认值 |

包内布局按目标平台隔离，示意：`bin/win32-x64/sharecore.exe`、`bin/linux-x64/sharecore`、`bin/darwin-arm64/sharecore`。构建脚本先执行对应 Rust release 构建，再生成仅含对应二进制的目标 VSIX。包元数据声明原生桌面扩展，不提供 Web Extension 入口。README 说明本地安装 VSIX、在会话树中 attach、创建串口/终端、Claude 注册及常见错误。

核心实现可拆为 `src/extension.ts`（激活/命令）、`src/coreClient.ts`（协议）、`src/sessionProvider.ts`（TreeView）、`src/sessionTerminal.ts`（Pseudoterminal）、`src/claudeMcp.ts`（MCP CLI 配置）和 `scripts/package-core.*`（嵌入/打包）。具体文件布局留给实现者。

## 6. 边界与风险

- **Claude 审批**：成功写入配置不代表现有 Claude Code 会话已加载服务；首次使用仍按 Claude 提示审查/批准，并可能需重连或重新启动。
- **二进制目标**：每个平台专用 VSIX 必须与该平台的 Rust release 二进制同版本；CI 构建缺失时不得生成伪装完整的 VSIX。
- **二进制替换**：Windows 上若 MCP 子进程仍在运行，替换被占用的 exe 可能失败；升级提示中应给出关闭并重试步骤。
- **本机安全**：插件只连回环地址，不开远程端口；不改 core 的 Origin 安全策略。
- **串口显示**：终端是文本呈现，原始二进制查看、发送十六进制和串口协议解析不在第一版目标内。
- **仓库文档**：现有 core 设计的第一阶段曾排除 VS Code UI；本项目是在 core 完成后的后续客户端，不改变 core 既定边界。

## 7. 验收结果

- 可生成包含对应 sharecore release 二进制的当前平台 VSIX；安装后无需另装 core，即可自动启动或复用 core。
- 插件显示已有会话；attach 能看到终端快照/串口回放和实时输出，输入可到达会话；关闭 VS Code Terminal 后会话仍存在。
- 新建终端/串口成功，串口参数能传给 core；显式关闭会话后会话从列表移除。
- Claude MCP 命令能在当前项目 Local 作用域注册内置二进制；已有配置得到保留；Claude CLI 缺失、同名冲突或工作区待审批时给出清晰反馈。
- 不支持的平台/架构、缺少包内二进制、损坏的发现文件和 core 断连均有可理解的错误信息，并支持重试。

## 8. 参考

- sharecore 当前协议：`docs/protocol.md`
- sharecore MCP/Claude 配置：`README.md`
- 微软 Serial Monitor 使用说明：<https://marketplace.visualstudio.com/items?itemName=ms-vscode.vscode-serial-monitor>
- Serial Monitor 公开仓库说明：<https://github.com/microsoft/vscode-serial-monitor>
- VS Code 平台专用 VSIX 打包：<https://code.visualstudio.com/api/working-with-extensions/publishing-extension>
- Claude Code MCP 配置及作用域：<https://code.claude.com/docs/zh-CN/mcp>
