# ShareCore 会话

ShareCore 会话插件让 VS Code 直接连接本机 sharecore 服务。插件 VSIX 内置对应平台的 release core，可以查看和 Attach 已有 ShareCore 会话，也可以新建终端或串口会话，并把 ShareCore MCP 一次接入 Claude Code 或 Codex 的用户级配置。

## 安装

插件支持 Windows x64、Linux x64、macOS x64 和 macOS ARM64。请下载与当前系统和处理器匹配的 VSIX：

1. 在 VS Code 打开“扩展”视图。
2. 打开扩展视图右上角的“…”菜单，选择“从 VSIX 安装…”。
3. 选择对应平台的 `sharecore-vscode-<平台>-<版本>.vsix`，然后按提示重新加载窗口。

运行 Windows x64 本地打包命令后，VSIX 位于仓库 `artifacts/` 目录。其他平台可以从 GitHub Actions 的“打包 VS Code 插件”工作流运行结果中下载对应工件；仓库维护者也可以在匹配的系统上执行本文的本地打包命令。项目只提供 VSIX 工件，不自动发布到 Marketplace。

## 管理 ShareCore 会话

安装后，左侧“资源管理器”中会出现“ShareCore 会话”视图。VS Code 启动完成后，插件会自动检查本机 ShareCore 服务；服务未运行时会从 VSIX 提取内置 core 并启动。检测到旧版本 core 时，插件会自动关闭旧会话并切换到 VSIX 内置版本；终端进程会结束，串口会释放。

- 使用视图标题栏的刷新按钮列出现有会话。
- 选择会话并执行“ShareCore: Attach 会话”，或使用会话行上的 Attach 操作，在 VS Code Terminal 面板中接入。
- 同一共享会话可以 Attach 到多个 VS Code Terminal；关闭其中一个只断开该终端的连接，其他终端和共享会话继续运行。
- 关闭这个 VS Code Terminal 只会 detach 当前客户端；ShareCore 会话和它运行的进程会继续工作。
- 执行“ShareCore: 关闭会话”才会结束关联进程或释放串口。关闭前插件会显示确认提示。
- “ShareCore: 新建终端会话”以当前首个工作区作为默认工作目录；名称可留空。
- “ShareCore: 新建串口会话”会先列出可用端口，再让你选择端口、波特率、数据位、校验位、停止位、流控和断开后的自动重连方式。应用级默认值会预先选中；创建时仍可覆盖单次会话参数。
- 执行“ShareCore: 配置串口默认参数”可打开串口默认设置。默认端口当前不可用时，仍可从端口列表选择其他端口。

串口写入由 core 累计每 8 字节等待 15 毫秒的节奏发送，计数跨多次短写入保留，给接收速度较慢的设备留出处理时间。通过 MCP 的 `write` 工具发送串口 `text` 时，缺省会在末尾追加回车 `\r`；应用设置 `sharecore.serialDefaults.appendEnter` 可关闭默认追加，`enter: true/false` 可单次覆盖。`data_base64` 缺省按原始字节发送，不自动追加回车。终端会话的文本缺省不追加回车。更改默认追加设置后，需重启或重新连接所选 AI 客户端以载入新值。

执行“ShareCore: 导出会话日志”或在会话行菜单中选择导出，可保存 Text 日志。导出前可分别选择是否包含时间戳和操作来源，两个选项默认开启；取消后导出仍保留数据方向、事件内容及其他详情。该入口不修改 Raw 原始 JSONL 导出。

插件可以 Attach sharecore 已创建或管理的共享会话。VS Code 自带终端不会自动变成 ShareCore 会话。

## 局域网 Web 客户端

应用设置 `sharecore.webClient.enabled` 默认关闭。启用后，ShareCore core 会在当前私有局域网地址提供浏览器页面，可列出、新建、Attach、输入、调整尺寸、暂停输入和关闭终端或串口会话。新建终端时可指定启动程序、参数和工作目录。执行“ShareCore: 打开 Web 客户端”可启用并打开网页；有多个网卡地址时可以选择访问地址。

访问令牌认证由 `sharecore.webClient.requireAuthentication` 控制，默认关闭。启用或关闭认证时 VS Code 会显示风险确认；开启后令牌保存在 VS Code SecretStorage，执行“ShareCore: 复制 Web 访问令牌”后粘贴到网页。无认证模式下，同一局域网内可访问该地址的设备都能完整控制会话。

网页服务只绑定 RFC1918 IPv4 或 IPv6 ULA 私有地址，不绑定公网地址。网页与会话数据使用未加密的 HTTP/WebSocket，不应通过不可信 Wi-Fi 或公网转发使用。Windows 防火墙可能需要允许 ShareCore core 接受局域网连接；关闭 `sharecore.webClient.enabled` 会停止网页服务并断开远程网页连接，不会结束共享会话。修改 `sharecore.home` 时，插件会先关闭旧数据目录的 Web 服务，再同步到新目录。

网页终端内嵌 xterm.js 6.0.0，MIT 许可及版权声明随 VSIX 附在 `THIRD-PARTY-NOTICES.txt` 中；网页端也提供许可证查看链接。

## 首次接入 AI 客户端

安装插件并重新加载 VS Code 后，首次激活时会提示接入 Claude Code 或 DeepSeek Harness。选择“稍后”后，提示不会自动重复；可从命令面板运行“ShareCore: 接入 Claude Code 或 DeepSeek Harness”再次打开选择。

- 选择 Claude Code 后，插件沿用现有用户级 MCP 接入流程。
- 选择 DeepSeek Harness 后，插件列出当前 `DSH_HOME/profiles`（未设置 `DSH_HOME` 时为 `~/.dsh/profiles`），只修改你选中的已有 profile。插件通过 DSH CLI 安装官方 `@deepseek-ai/dsh-mcp-client`，并在该 profile 的 `cordis.patch.yml` 写入 ShareCore MCP 配置。配置完成后，重启该 Harness profile。
- DSH CLI 默认命令为 `dsh`。若命令不在 `PATH` 中，请在应用设置中填写 `sharecore.deepSeekHarnessPath`。
- ShareCore MCP 配置使用插件全局存储中的稳定启动器，扩展升级时会将启动器更新到当前 VSIX 内置 core。

## 连接 Claude Code 或 Codex MCP

1. 在命令面板执行“ShareCore: 连接 AI 客户端 MCP”，选择 Claude Code 或 Codex。
2. 插件只修改你选中的客户端，并将 `sharecore` 写入 Claude Code User 作用域或 Codex 用户级配置。成功后，本机其他项目也可以使用，无需逐个工作区重复接入。
3. 如果所选客户端已有不同配置的同名 `sharecore`，插件会先询问是否替换；替换失败时会尝试恢复旧配置，并在无法恢复时显示备份位置。若 Codex 条目包含 CLI 无法原样恢复的自定义选项，插件会保留原配置并提示先手动备份处理。
4. 按客户端提示重新连接或重启会话。首次使用时仍需完成 Claude Code 或 Codex 自己的信任和审批流程。

注册后，所选客户端可以通过 ShareCore MCP 查看、创建和操作共享会话。执行“ShareCore: 断开 AI 客户端 MCP”并选择客户端，可移除该客户端用户级配置中的 `sharecore` 条目。

Claude Code 项目 Local 或 Project 作用域中的同名 `sharecore` 配置优先于 User 配置；插件不会自动修改这些项目配置。Codex CLI 与 Codex IDE 共用用户级 MCP 配置。

Claude Code CLI 默认命令为 `claude`，Codex CLI 默认命令为 `codex`。如果命令不在 `PATH` 中，请在 VS Code 设置中分别填写 `sharecore.claudePath` 或 `sharecore.codexPath` 的可执行文件路径。

## 设置

| 设置 | 说明 |
| --- | --- |
| `sharecore.clientName` | VS Code 客户端在共享会话中显示的名称，默认 `vscode`。 |
| `sharecore.claudePath` | Claude Code CLI 命令或可执行文件路径，默认 `claude`。 |
| `sharecore.codexPath` | Codex CLI 命令或可执行文件路径，默认 `codex`。 |
| `sharecore.deepSeekHarnessPath` | DeepSeek Harness CLI 命令或可执行文件路径，默认 `dsh`。 |
| `sharecore.home` | ShareCore 数据目录。留空时继承 `SHARECORE_HOME`，否则使用系统默认目录。 |
| `sharecore.webClient.enabled` | 是否启用局域网网页客户端，默认 `false`。 |
| `sharecore.webClient.requireAuthentication` | 是否要求网页访问令牌，默认 `false`；令牌保存在 VS Code SecretStorage。 |
| `sharecore.serialDefaults.port` | 新建串口会话时默认端口，默认留空。 |
| `sharecore.serialDefaults.baudRate` | 默认波特率，默认 `115200`。 |
| `sharecore.serialDefaults.dataBits` | 默认数据位，默认 `8`。 |
| `sharecore.serialDefaults.parity` | 默认校验方式，默认 `none`。 |
| `sharecore.serialDefaults.stopBits` | 默认停止位，默认 `1`。 |
| `sharecore.serialDefaults.flow` | 默认流控，默认 `none`。 |
| `sharecore.serialDefaults.reconnect` | 串口断开后默认自动重连，默认 `true`。 |
| `sharecore.serialDefaults.appendEnter` | Agent 通过 MCP 向串口发送文本时默认追加回车，默认 `true`。 |

除 `sharecore.clientName` 外，上述设置为应用级设置。插件、内置 core 和所选 AI 客户端 MCP 使用同一个 ShareCore 数据目录，这样它们才能看到相同会话。显式设置 `sharecore.home` 后，插件会把相同路径传给 core 和 MCP 子进程。

## 故障排查

- **看不到会话：** 在“输出”面板选择 `ShareCore`，查看连接或启动错误，再执行“ShareCore: 刷新会话”。
- **提示没有内置 core 或无法启动：** 确认安装的 VSIX 与系统和处理器架构匹配，然后重新安装该 VSIX。若 core 文件被 AI 客户端占用，先执行“ShareCore: 断开 AI 客户端 MCP”并选择客户端，再重试。
- **串口列表为空或端口占用：** 检查 USB 转串口驱动、系统串口权限和其他正在使用该端口的程序。端口占用时先关闭占用程序，再创建会话。
- **串口输入未执行：** 检查 `sharecore.serialDefaults.appendEnter` 和设备要求的命令结束符。新版插件会在 VS Code 启动后检查并自动升级旧 core；升级会关闭旧会话、结束关联终端程序并释放串口。
- **AI 客户端 CLI 无法运行：** 检查 `sharecore.claudePath` 或 `sharecore.codexPath` 是否指向可用的 CLI。
- **AI 客户端看不到 MCP：** 重新连接或重启当前会话，检查用户级 MCP 状态，并按提示完成信任和审批。Claude 项目 Local 或 Project 同名配置可能覆盖 User 配置。
- **命令行、插件和 MCP 看到不同会话：** 检查 `sharecore.home` 与 `SHARECORE_HOME`，让需要共享会话的进程使用相同目录。

## 从源码打包

在仓库根目录先安装插件依赖：

```sh
cd vscode-extension
npm ci
cd ..
```

在 Windows x64 上生成本机 VSIX：

```sh
node scripts/package-vsix.mjs --target win32-x64
```

脚本会使用锁定的 Cargo 依赖构建 release core，编译插件并生成 `artifacts/sharecore-vscode-win32-x64-<版本>.vsix`。Windows 构建需要 Rust GNU 目标和可用的 GNU 链接工具；GitHub Actions 会安装 MinGW-w64。其他目标使用相同脚本参数，在对应原生构建环境中执行：

```sh
node scripts/package-vsix.mjs --target linux-x64
node scripts/package-vsix.mjs --target darwin-x64
node scripts/package-vsix.mjs --target darwin-arm64
```

GitHub Actions 工作流会在四个平台分别构建并上传 VSIX 工件，不会发布 Marketplace。
