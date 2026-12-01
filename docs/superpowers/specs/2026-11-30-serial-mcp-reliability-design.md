# ShareCore 串口与 MCP 可靠性设计

状态：kgg 已于 2026-11-30 批准

## 意图

修复 Agent 向串口发送文本时没有自动回车、设备接收较慢时大块写入丢数据、多个 VS Code Terminal Attach 同一会话时相互影响的问题；让串口参数默认值可保存和修改。Claude Code 与 Codex 的 MCP 接入改为用户级配置，用户首次选择客户端并接入后，可跨项目使用，不必逐个工作区重复设置。

## 当前行为与根因

- MCP `write` 的 `enter` 缺省为 `false`，文本写入直接结束，没有追加 `\r`。
- `SerialBackend::write` 尽可能连续写完整个输入缓冲，没有在设备可处理的速率上做分段等待。
- 所有 VS Code Pseudoterminal 共用一个 `CoreClient` WebSocket。core 对同一连接、同一会话只保留一个订阅；同一会话第二次订阅会替换第一次，任一终端取消订阅后，另一个终端也失去输出流。
- VS Code 串口创建界面将端口参数写死为固定默认值，没有可编辑、跨工作区保留的配置。
- Claude MCP 当前写入项目 Local 作用域；每个工作区都要单独接入。Codex 尚未接入。

## 目标

1. Agent 对串口会话使用 `write.text` 时，缺省在末尾追加回车 `\r`；用户可通过应用级设置关闭该默认行为。显式传入 `enter: true/false` 时单次覆盖。`data_base64` 保持原始字节语义，缺省不追加回车。终端会话仍保持现有的缺省行为。
2. 串口后端累计每发送完 8 字节暂停 15 毫秒，再继续写入；即使最后一段恰好是 8 字节，也完成这次等待后再返回。计数跨多次较短的 write 调用保留，避免分段输入绕过节流。等待发生在串口后端，因此 Agent、命令行和 VS Code 终端的串口写入都遵守同一设备速率约束。
3. 每个 VS Code Terminal Attach 使用独立的 WebSocket 客户端。关闭一个 Terminal 仅清理该终端自己的订阅和连接，其余 Attach 保持可用。
4. 将串口默认参数放入可编辑的 VS Code 用户级设置，包括默认端口、波特率、数据位、校验位、停止位、流控和断开后自动重连。新建串口时这些值作为当前选择；用户仍可为单次会话修改。提供命令直接打开对应设置。
5. 提供“连接 AI 客户端”选择器，支持 Claude Code 和 Codex。Claude 写入 User 作用域；Codex 写入默认用户级 `config.toml`。同一客户端再次连接时识别正确配置并提示已完成；配置冲突时先确认替换，并在失败时保留或恢复旧配置。断开操作只移除所选客户端用户级的 ShareCore 条目。
6. `sharecore.home` 作为应用级设置，保证 VS Code 扩展和 MCP 子进程跨工作区使用同一数据目录。

## 非目标

- 不增加 VS Code Terminal 面板或终端下拉菜单入口；kgg 已确认本轮不修改终端界面。现有“ShareCore 会话”视图与命令面板入口保留。
- 不改变 WebSocket v1 协议、串口会话创建协议或 MCP 工具名称。
- 不自动连接 AI 客户端；用户首次从选择器明确选择并确认后才写入用户级配置。
- 不修改 Claude 与 Codex 的审批、项目可信或工具批准策略。

## 方案与取舍

### AI 客户端配置

考虑过直接编辑 Claude JSON 和 Codex TOML、继续逐工作区写 Local 配置、调用各客户端 CLI 写用户配置三种做法。直接编辑配置要分别维护格式、备份和恢复逻辑；Local 配置与“一次接入、跨项目使用”冲突。采用原生 CLI：Claude 使用 User 作用域，Codex 使用用户级 `codex mcp` 配置。由单个选择器一次只连接用户选中的客户端，避免改动未选择的客户端配置。

### 多终端订阅

可以扩展 core 的订阅标识和 WebSocket 协议，使同一连接支持同一会话的多条订阅；也可以让每个 VS Code Terminal 持有独立连接。采用独立连接，沿用 core 当前“一连接对同一会话一条订阅”的语义，不改协议和其他客户端。

### 串口写入

回车缺省只应用于 Agent 的串口文本写入；二进制写入维持原始语义，调用方可用 `enter` 显式控制。速率限制放在 core 串口后端，而非 VS Code 前端，确保所有写入来源一致。

## 配置与接口

- 新增应用级设置 `sharecore.serialDefaults.*`，QuickPick 读取端口配置作为默认选择；`appendEnter` 控制 MCP 串口文本的默认回车；“配置串口默认参数”命令打开 VS Code 设置页。
- 新增 `sharecore.codexPath` 设置，默认 `codex`；现有 `sharecore.claudePath` 继续使用。
- 新增 `sharecore.connectMcp` 与 `sharecore.disconnectMcp` 命令。连接时选择 Claude Code 或 Codex，再调用对应 CLI；用户级配置的冲突检查和恢复仅针对所选客户端的 `sharecore` 项。
- 终端 Attach 创建独立 `CoreClient`，终端关闭时先取消该会话订阅，再释放此客户端连接。
- MCP `write` 解析阶段保留 `enter` 是否由调用者显式提供，以及输入来自 `text` 还是 `data_base64`；执行阶段按会话类型及 MCP 配置决定是否追加回车。

## 主要风险与处理

- 用户级 MCP 会让所选 AI 客户端在本机所有项目中发现 ShareCore 工具；工具能力仍包含写入、创建和关闭共享会话。首次配置必须明确显示这一作用范围。
- 8 字节 / 15 毫秒会降低大块串口发送速度，这是设备接收能力的保护措施。每次等待不持有串口链路锁，读线程仍可工作。
- VS Code 设置变更不会动态改写已启动 MCP 子进程的环境；修改自动回车设置后，重启或重新连接所选 AI 客户端以载入新值。
- VS Code 插件发现运行中的 core 版本与扩展不一致时，会先通过协议关闭全部旧会话，再结束旧 core 并启动内置版本；升级会结束关联的终端程序并释放串口。
- Claude 项目 Local 或 Project 作用域中若已有同名 `sharecore` 条目，按 Claude 的作用域优先级，它会覆盖 User 条目；用户级设置仍作用于其余项目。连接提示应说明这一范围，不自动改动其他项目配置。
- Windows 上 Claude 和 Codex CLI 可能通过脚本包装器启动；执行时须解析到可直接启动的程序，避免经 shell 拼接参数。
- VSIX 中的 release core 由用户级 MCP 配置直接引用；连接冲突或 CLI 写入失败时保留原 MCP 配置并给出可恢复说明。

## 验收

- Rust 与 TypeScript 编译成功。
- Windows x64 VSIX 重新打包成功，包含最新 core 与扩展文件。
- 静态核对 MCP 输入语义、串口默认设置、用户级 CLI 参数和各终端连接的所有权；本任务不新增或执行测试套件。
