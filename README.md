# sharecore

sharecore 让 AI 和人同时接入同一个本机终端或串口会话。AI 通过 MCP 创建会话、写入命令和读取输出，人可以用命令行实时查看、输入和导出日志。

## VS Code 插件

仓库中的 `vscode-extension/` 提供 VS Code 桌面插件，包含本机平台对应的 ShareCore release core。插件可以查看、Attach 和关闭已有 ShareCore 会话，创建终端或串口会话，并接入 Claude Code 或 Codex 的用户级配置，也可以为 DeepSeek Harness 的指定 profile 配置 ShareCore MCP。VS Code 还可选择启用局域网 Web 客户端并配置可选令牌认证，也可导出时选择是否包含时间戳和操作来源。

运行 Windows x64 本地打包命令后，可从仓库根目录的 `artifacts/` 目录安装 VSIX。其他平台的 VSIX 可在 GitHub Actions 的“打包 VS Code 插件”工作流运行结果中下载。项目只生成 VSIX 工件，不发布到 Marketplace。安装、使用和故障排查见 [`vscode-extension/README.md`](vscode-extension/README.md)。

在 Windows x64 上本地打包前，先执行 `cd vscode-extension && npm ci`，再回到仓库根目录运行：

```sh
node scripts/package-vsix.mjs --target win32-x64
```

脚本构建 release core、编译插件，并生成 `artifacts/sharecore-vscode-win32-x64-<版本>.vsix`。四个平台目标参数和构建要求见插件说明。

## 构建

使用稳定版 Rust 工具链及目标平台对应的链接器。在项目根目录运行以下命令。

```sh
cargo build --release --locked
```

Windows 的可执行文件位于 `target\release\sharecore.exe`，Linux 和 macOS 位于 `target/release/sharecore`。下文假定已把该文件所在目录加入 `PATH`。

## 命令行

| 命令 | 用途 |
| --- | --- |
| `sharecore new terminal --name demo` | 创建终端会话。用 `--program` 指定程序，用 `--` 传入程序参数。 |
| `sharecore ports` | 列出本机串口。 |
| `sharecore new serial --port COM3 --baud 115200 --name board` | 创建串口会话。Linux 端口可以写成 `/dev/ttyUSB0`。 |
| `sharecore ls` | 列出会话。加 `--json` 获取 JSON。 |
| `sharecore attach demo` | 实时查看并输入。加 `--readonly` 只查看，加 `--name` 设置日志中的客户端名。 |
| `sharecore kill demo` | 关闭会话并保留日志。 |
| `sharecore logs` | 列出已有的日志文件。 |
| `sharecore export demo -o demo.txt` | 按会话名、编号或日志文件路径导出。加 `--format raw` 导出 JSON Lines。 |
| `sharecore mcp --name claude` | 启动标准输入输出模式的 MCP 服务。 |
| `sharecore server` | 前台运行核心服务。常规会话命令会按需自动拉起。 |

用 `sharecore attach demo` 接入后，先按 `Ctrl+]`，再按 `d` 即可脱离，会话继续运行。要结束会话，请执行 `sharecore kill demo`。

## 接入 Claude Code 或 Codex

在 VS Code 命令面板中执行“ShareCore: 连接 AI 客户端 MCP”，选择 Claude Code 或 Codex。插件只接入所选客户端一次，并写入用户级配置；本机其他项目可以直接使用，不必逐项目设置。首次使用时仍需按客户端提示完成信任或审批。

Claude Code 项目 Local 或 Project 作用域中的同名 `sharecore` 配置优先于 User 配置；插件不会自动修改其他项目的配置。Codex CLI 与 Codex IDE 共用用户级 MCP 配置。执行“ShareCore: 断开 AI 客户端 MCP”并选择客户端，可移除对应客户端的用户级条目。[Claude Code MCP 文档](https://code.claude.com/docs/zh-CN/mcp) · [Codex MCP 文档](https://developers.openai.com/codex/mcp)

让 Agent 使用 `open_session` 创建名为 `demo` 的终端或串口会话。通过 MCP `write` 向串口发送 `text` 时，默认会在末尾追加回车 `\r`；终端文本默认不追加。VS Code 设置 `sharecore.serialDefaults.appendEnter` 可切换自动追加，`enter: true/false` 仍可单次覆盖；`data_base64` 默认保持原始字节。修改该设置后，重启或重新连接所选 AI 客户端以载入新配置。串口后端跨多次写入累计每发送 8 字节暂停 15 毫秒，给接收速度较慢的设备留出处理时间。运行 `sharecore attach demo --name operator` 可在 VS Code 外查看和输入，`sharecore export demo -o demo.txt` 可核对双方的输入来源。

`read` 每次返回新增输出，支持等待静默、正则匹配或命令结束。命令结束需要 shell 提供 OSC 133 标记，未检测到标记时服务会改为等待静默。另有 `list_sessions`、`close_session`、`screen`、`set_input`、`list_serial_ports` 和 `export_log` 等工具。

## 数据与日志

会话日志位于 `<数据目录>/logs`，核心服务的发现文件和锁位于 `<数据目录>/run`。Windows 默认数据目录为 `%LOCALAPPDATA%\sharecore`，Linux 为 `${XDG_DATA_HOME:-$HOME/.local/share}/sharecore`，macOS 为 `~/Library/Application Support/sharecore`。

可以通过 `SHARECORE_HOME` 指定数据目录。VS Code 插件提供应用级设置 `sharecore.home`，并将相同路径传给内置 core 和所选 AI 客户端的 MCP 子进程，使它们看到同一批会话。

文本导出会标出 `ai:claude`、`human:operator` 等输入来源。会话关闭后可以从 `sharecore logs` 找到原始 `.jsonl` 文件，再用 `sharecore export <文件路径>` 导出。

本地 WebSocket 接入见 [协议文档](docs/protocol.md)。
