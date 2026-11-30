# ShareCore 会话

ShareCore 会话插件让 VS Code 直接连接本机 sharecore 服务。插件 VSIX 内置对应平台的 release core，可以查看和 Attach 已有 ShareCore 会话，也可以新建终端或串口会话，并把 ShareCore MCP 一键注册到当前 Claude Code 项目。

## 安装

插件支持 Windows x64、Linux x64、macOS x64 和 macOS ARM64。请下载与当前系统和处理器匹配的 VSIX：

1. 在 VS Code 打开“扩展”视图。
2. 打开扩展视图右上角的“…”菜单，选择“从 VSIX 安装…”。
3. 选择对应平台的 `sharecore-vscode-<平台>-<版本>.vsix`，然后按提示重新加载窗口。

运行 Windows x64 本地打包命令后，VSIX 位于仓库 `artifacts/` 目录。其他平台可以从 GitHub Actions 的“打包 VS Code 插件”工作流运行结果中下载对应工件；仓库维护者也可以在匹配的系统上执行本文的本地打包命令。项目只提供 VSIX 工件，不自动发布到 Marketplace。

## 管理 ShareCore 会话

安装后，左侧“资源管理器”中会出现“ShareCore 会话”视图。首次查看或操作会话时，插件会查找本机 ShareCore 服务；服务未运行时会从 VSIX 提取内置 core 并自动启动。

- 使用视图标题栏的刷新按钮列出现有会话。
- 选择会话并执行“ShareCore: Attach 会话”，或使用会话行上的 Attach 操作，在 VS Code Terminal 面板中接入。
- 关闭这个 VS Code Terminal 只会 detach 当前客户端；ShareCore 会话和它运行的进程会继续工作。
- 执行“ShareCore: 关闭会话”才会结束关联进程或释放串口。关闭前插件会显示确认提示。
- “ShareCore: 新建终端会话”以当前首个工作区作为默认工作目录；名称可留空。
- “ShareCore: 新建串口会话”会先列出可用端口，再让你选择波特率、数据位、校验位、停止位、流控和断开后的自动重连方式。

插件可以 Attach sharecore 已创建或管理的共享会话。VS Code 自带终端不会自动变成 ShareCore 会话。

## 连接 Claude Code MCP

1. 在 VS Code 打开 Claude Code 项目所在的工作区文件夹。
2. 打开命令面板，执行“ShareCore: 连接 Claude Code MCP”。多根工作区会让你选择要配置的项目。
3. 插件使用 Claude Code CLI 将 `sharecore` 注册到该项目的 Local 作用域。若已有同名但配置不同的 MCP，会先询问是否替换。
4. 按 Claude Code 的提示重新连接或重启会话，并审查、批准该 MCP。插件不会代替你完成 Claude Code 的审批。

注册后，Claude Code 可以通过 ShareCore MCP 查看、创建和操作共享会话。执行“ShareCore: 断开 Claude Code MCP”会移除当前所选项目 Local 作用域内的 `sharecore` 条目。

Claude Code CLI 默认命令为 `claude`。如果命令不在 `PATH` 中，请在 VS Code 设置中填写 `sharecore.claudePath` 的可执行文件路径。

## 设置

| 设置 | 说明 |
| --- | --- |
| `sharecore.clientName` | VS Code 客户端在共享会话中显示的名称，默认 `vscode`。 |
| `sharecore.claudePath` | Claude Code CLI 命令或可执行文件路径，默认 `claude`。 |
| `sharecore.home` | ShareCore 数据目录。留空时继承 `SHARECORE_HOME`，否则使用系统默认目录。 |

插件、内置 core 和 Claude MCP 应使用同一个 ShareCore 数据目录，这样它们才能看到相同会话。显式设置 `sharecore.home` 后，插件会把相同路径传给 core 和 Claude MCP。

## 故障排查

- **看不到会话：** 在“输出”面板选择 `ShareCore`，查看连接或启动错误，再执行“ShareCore: 刷新会话”。
- **提示没有内置 core 或无法启动：** 确认安装的 VSIX 与系统和处理器架构匹配，然后重新安装该 VSIX。若 core 文件被 Claude MCP 占用，先执行“ShareCore: 断开 Claude Code MCP”，再重试。
- **串口列表为空或端口占用：** 检查 USB 转串口驱动、系统串口权限和其他正在使用该端口的程序。端口占用时先关闭占用程序，再创建会话。
- **Claude Code CLI 无法运行：** 检查 `sharecore.claudePath` 是否指向可用的 Claude Code CLI，并确认工作区已打开。
- **Claude Code 看不到 MCP：** 在 Claude Code 中重新连接或重启当前会话，检查项目 MCP 状态，并按提示完成信任和审批。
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
