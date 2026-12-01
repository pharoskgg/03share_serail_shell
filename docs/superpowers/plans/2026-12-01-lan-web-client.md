# 局域网 Web 客户端实施计划

> **执行说明：** 使用 Native 方式逐项实施；先完成 `2026-12-01-vscode-log-export-options.md`，再执行本计划并生成整合版本。

**目标：** 让用户从局域网浏览器完整控制 ShareCore 会话，并在 VS Code 中选择启用状态及是否要求令牌认证。

**架构：** Rust core 保持本机 WebSocket listener，并动态管理独立 LAN HTTP/WebSocket listener。网页资源嵌入 core；服务配置保存在 ShareCore home，认证令牌由 VS Code SecretStorage 持有，core 只持有摘要。VS Code 设置变化通过本机控制请求启停远程服务，不重启 core。core 串行处理配置更新，以带修订号的状态等待 listener 应用完成；相同配置重试会重新落盘但不会重启 listener。

**技术栈：** Rust、Tokio、现有 ShareCore WebSocket 协议、嵌入式 HTML/JavaScript/CSS、VS Code Extension API、TypeScript。

**设计稿：** `docs/superpowers/specs/2026-12-01-lan-web-client-export-design.md`

## 全局约束

- `sharecore.webClient.enabled` 默认 `false`；`sharecore.webClient.requireAuthentication` 默认 `false`。
- 关闭认证时，启用前必须确认局域网设备可完整控制会话；开启认证时使用 SecretStorage 高熵令牌，core 只保存摘要。
- 仅绑定 IPv4 RFC1918 与 IPv6 ULA 私有地址，不绑定公网地址；HTTP/WebSocket 不提供 TLS，只用于可信 LAN。
- 启停 LAN listener 不重启 core、不关闭会话；禁用时断开远程客户端，本机连接继续运行。
- 配置保存在 ShareCore home，core 在 VS Code、MCP 或 CLI 任一入口启动时均读取该状态。
- Web 服务配置变更按顺序落盘和应用；关闭或收紧认证时先更新运行状态，配置响应等待 listener 完成切换。多个 VS Code 窗口共用同一令牌锁，避免摘要与 SecretStorage 令牌错配。
- Web 客户端使用 `human` 角色；LAN 客户端不能修改 Web 服务配置。
- 保留四个平台目标：Windows x64、Linux x64、macOS x64、macOS ARM64。
- 整合版本升级为 `0.1.4`；单独执行本计划前，先完成日志导出计划。
- 所有用户可见文字、文档及新增代码注释使用中文。

## 审查重点

- core 由 MCP/CLI 先启动、VS Code 后激活：设置同步要启停 listener 而不创建第二个 core。
- Web 设置切换期间有正在运行的会话：关闭 LAN listener 只断开网页端，不结束会话或本机连接。
- 用户启用无认证模式：显示完整控制风险提示，取消后设置恢复关闭状态。
- 用户开启认证后再关闭认证或 Web：清除不再需要的 token 摘要和 SecretStorage 秘密，不能遗留旧访问权限。
- 本机客户端及 LAN 客户端 Origin、角色、认证状态组合：本机兼容原协议，远程身份始终是 human，不能通过 LAN 调用控制设置。
- Web listener 启用但无会话和客户端时：core 不触发空闲退出；禁用后可恢复现有空闲退出策略。
- 机器有多个网卡、没有私有地址或地址变化：VS Code 只展示当前可用私有地址，并给出清楚错误。

---

### 任务 1：core Web 设置与动态 listener

**文件：**
- 新增：`src/server/web_client.rs`
- 修改：`src/server/mod.rs`
- 修改：`src/server/conn.rs`
- 修改：`src/paths.rs`
- 修改：`src/protocol.rs`
- 修改：`src/permission.rs`
- 修改：`Cargo.toml`
- 修改：`Cargo.lock`

**接口：**
- `WebClientConfig { enabled: bool, require_authentication: bool, token_sha256: Option<String> }`，保存至 `SHARECORE_HOME/config/web-client.json`。
- `WebClientStatus { enabled: bool, require_authentication: bool, urls: Vec<String> }`，不包含令牌或摘要。
- `RequestBody::ConfigureWebClient { enabled, require_authentication, token_sha256 }` 只允许本机 Human 客户端调用；`RequestBody::WebClientStatus` 返回运行状态及可用 LAN URL。
- Web 服务模块管理静态资源、私有地址 listener、HTTP 路由、`/v1` WebSocket 和启停消息；LAN 连接复用现有会话请求处理。

- [x] **步骤 1：** 定义 Web 配置、状态和协议请求；实现 home 配置文件原子读写及启动时加载。
- [x] **步骤 2：** 实现私有 IPv4/IPv6 地址发现和动态 Web listener；HTTP 页面与 `/v1` WebSocket 共源，Origin 精确匹配。
- [x] **步骤 3：** 令牌认证开启时对远程 hello 校验 SHA-256 摘要并以常数时间比较；认证关闭时允许无令牌连接；远程角色固定为 Human。
- [x] **步骤 4：** 将 Web 服务控制请求限制为本机 Human；禁用服务时停止接收并关闭网页端连接，不影响 loopback listener 和会话。
- [x] **步骤 5：** 让 Web 服务启用状态阻止 core 空闲退出；禁用时恢复现有行为。
- [x] **步骤 6：** 已执行 `cargo check --locked` 和 Windows x64 `cargo build --release --locked`，配置、认证及 listener 代码编译通过。

### 任务 2：内嵌浏览器会话界面

**文件：**
- 新增：`src/server/web_assets/index.html`
- 新增：`src/server/web_assets/app.js`
- 新增：`src/server/web_assets/style.css`
- 新增：浏览器终端模拟器的静态运行资源及对应许可证文件
- 修改：`src/server/web_client.rs`

**接口：**
- 页面使用现有 `list_sessions`、`create_session`、`subscribe`、`write`、`resize`、`close_session` 与串口端口列表协议。
- 页面支持终端命令/工作目录输入、会话窗口尺寸、输入启停、暂停后的 continue；串口创建可设端口、波特率、数据位、校验、停止位、流控和自动重连。
- 登录令牌通过 WebSocket `hello.auth` 发送，不放入 URL、Referer、静态资源或日志；无认证模式不显示令牌输入框。
- 终端使用浏览器端终端模拟器渲染终端帧；串口显示实时输出并支持输入及配置会话。

- [x] **步骤 1：** 完成中文网页会话列表、终端与串口参数表单、Attach、关闭确认、输入启停、重连和可选令牌输入界面。
- [x] **步骤 2：** 实现浏览器协议适配，区分终端二进制帧、串口文本和核心事件；支持尺寸同步、暂停后继续、订阅清理与断线重连。
- [x] **步骤 3：** 使用 Rust `include_str!` 编译期嵌入仓库中的静态资源；常规 `cargo build` 不依赖额外前端生成步骤。
- [x] **步骤 4：** 实现认证启用与关闭两种页面流程；认证成功后才创建可写连接，浏览器明确显示连接状态。
- [x] **步骤 5：** 已执行 `cargo check --locked` 与 Windows x64 Release 构建，确认前端资源随 core 二进制交付。

### 任务 3：VS Code 设置、控制命令和令牌

**文件：**
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/src/coreClient.ts`
- 修改：`vscode-extension/src/protocol.ts`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/README.md`

**接口：**
- 注册应用设置 `sharecore.webClient.enabled` 与 `sharecore.webClient.requireAuthentication`。
- 增加 `ShareCore: 打开 Web 客户端` 和 `ShareCore: 复制 Web 访问令牌` 命令。
- `CoreClient.configureWebClient(...)` 写入 core 配置；`CoreClient.getWebClientStatus()` 获取 URL，不回传令牌。

- [x] **步骤 1：** 实现在激活时及 `sharecore.webClient.*` 设置变化时同步 core 配置；通过 SecretStorage 生成、读取和清除令牌。
- [x] **步骤 2：** 无认证开启前显示完整控制风险确认；取消时撤销本次设置更改并保持 LAN listener 关闭。
- [x] **步骤 3：** 添加打开网页、选择当前私有地址及复制认证令牌的操作；多地址用 QuickPick 显示。
- [x] **步骤 4：** 更新 README，说明默认关闭、认证可选且默认关闭、可信 LAN 限制、无 TLS、地址选择与 Windows 防火墙提示。
- [x] **步骤 5：** 已执行 `npm run compile`、`cargo check --locked` 和 `git diff --check`。

### 任务 4：整合版本与 VSIX 交付

**文件：**
- 修改：`Cargo.toml`、`Cargo.lock`
- 修改：`vscode-extension/package.json`、`vscode-extension/package-lock.json`
- 修改：根 README 与 VS Code README
- 生成：`artifacts/sharecore-vscode-win32-x64-0.1.4.vsix`

- [x] **步骤 1：** 确认日志导出计划和 Web 客户端计划均完成，core 与扩展版本统一为 `0.1.4`。
- [x] **步骤 2：** 完成 Windows x64 本地打包；VSIX 包含内嵌 Web core 二进制、第三方许可证、VS Code 命令和清单设置。
- [x] **步骤 3：** 已执行 `git diff --check` 并确认 CI 配置包含 Windows x64、Linux x64、macOS x64 与 macOS ARM64 打包目标。

## 依赖顺序与范围自查

- 先完成 `docs/superpowers/plans/2026-12-01-vscode-log-export-options.md`，再执行本计划，最后在任务 4 统一版本和包。
- Web 页面及 listener 属于 Rust core；VS Code 仅负责明确配置、认证秘密、URL 展示和浏览器启动。
- 认证模式为可选且默认关闭；访问范围始终仅限可信私有 LAN；Raw 日志、MCP/CLI 本机接入和现有会话不变。
- 当前工作约束不添加或运行测试；以编译、release 构建、VSIX 打包和差异检查验证交付。
