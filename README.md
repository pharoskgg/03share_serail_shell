# sharecore

sharecore 让 AI 和人同时接入同一个本机终端或串口会话。AI 通过 MCP 创建会话、写入命令和读取输出，人可以用命令行实时查看、输入和导出日志。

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

## 接入 Claude Code

在 Claude Code 项目根目录的 `.mcp.json` 中添加 `sharecore`，将 `command` 换成实际的可执行文件绝对路径。启动 Claude Code 后可在 `/mcp` 查看连接状态。首次使用项目级服务时，按 Claude Code 的提示审查并批准配置。[Claude Code MCP 文档](https://code.claude.com/docs/zh-CN/mcp)

```json
{
  "mcpServers": {
    "sharecore": {
      "type": "stdio",
      "command": "C:\\tools\\sharecore\\sharecore.exe",
      "args": ["mcp", "--name", "claude"]
    }
  }
}
```

让 Claude 用 `open_session` 创建名为 `demo` 的终端。在另一个窗口运行 `sharecore attach demo --name operator`，然后让 Claude 用 `write` 发送 `echo ai_ready`，并设置 `enter: true`。Claude 可以用 `read` 的 `wait` 参数等待输出，人工也可以在接入的终端里输入命令。运行 `sharecore export demo -o demo.txt` 即可核对双方的输入来源。

`read` 每次返回新增输出，支持等待静默、正则匹配或命令结束。命令结束需要 shell 提供 OSC 133 标记，未检测到标记时服务会改为等待静默。另有 `list_sessions`、`close_session`、`screen`、`set_input`、`list_serial_ports` 和 `export_log` 等工具。

## 数据与日志

会话日志位于 `<数据目录>/logs`，核心服务的发现文件和锁位于 `<数据目录>/run`。Windows 默认数据目录为 `%LOCALAPPDATA%\sharecore`，Linux 为 `${XDG_DATA_HOME:-$HOME/.local/share}/sharecore`，macOS 为 `~/Library/Application Support/sharecore`。

可以通过 `SHARECORE_HOME` 指定数据目录。MCP 服务和命令行使用同一个数据目录时，才能看到彼此的会话。若在 `.mcp.json` 中通过 `env` 设置了 `SHARECORE_HOME`，运行命令行时也需设置相同值。

文本导出会标出 `ai:claude`、`human:operator` 等输入来源。会话关闭后可以从 `sharecore logs` 找到原始 `.jsonl` 文件，再用 `sharecore export <文件路径>` 导出。

本地 WebSocket 接入见 [协议文档](docs/protocol.md)。
