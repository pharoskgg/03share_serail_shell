# VS Code 日志导出选项实施计划

> **执行说明：** 使用 Native 方式逐项实施；步骤用复选框跟踪。此计划先于局域网 Web 客户端计划执行。

**目标：** 在 VS Code 中导出活动会话日志时，可选择文本中是否包含时间戳和操作来源，同时保持 Raw 原始导出不变。

**架构：** Rust exporter 接收可选字段参数并通过现有 WebSocket `export_log` 请求传递。MCP 和 CLI 缺省继续保留现有时间戳及来源。VS Code 提供命令面板和会话行入口，以复选项和保存对话框收集用户选择。

**技术栈：** Rust、Serde、现有 ShareCore WebSocket 协议、VS Code Extension API、TypeScript。

**设计稿：** `docs/superpowers/specs/2026-12-01-lan-web-client-export-design.md`

## 全局约束

- Text 导出选项 `include_timestamp` 和 `include_actor` 未传时均默认为 `true`。
- Raw 始终逐字节复制原始 JSONL，不处理时间戳和操作来源选项。
- VS Code 文本导出默认勾选两个选项；取消来源时移除 `source` 和 `creator`，保留方向及事件信息。
- 不改变 MCP/CLI 默认文本内容。
- 所有用户可见文字、文档和新增代码注释使用中文。

## 审查重点

- 新旧 MCP/CLI 客户端省略选项：core 仍输出原有 Text 字段。
- Text 关闭操作来源：`Data`、`Event.detail.source` 和 `Meta.creator` 均不泄漏来源。
- Text 关闭时间戳：数据行和事件行都无时间字段，日志元信息不误带时间。
- Raw 同时收到任一选项组合：输出仍与原 JSONL 字节一致。
- VS Code 用户取消 QuickPick、会话选择或保存对话框：不创建空文件或覆盖文件。

---

### 任务 1：Rust Text 导出字段开关与协议兼容

**文件：**
- 修改：`src/log/export.rs`
- 修改：`src/protocol.rs`
- 修改：`src/server/conn.rs`
- 修改：`src/cli/commands.rs`
- 修改：`src/mcp/mod.rs`
- 修改：`vscode-extension/src/protocol.ts`
- 修改：`vscode-extension/src/coreClient.ts`

**接口：**
- 新增 `ExportOptions { include_timestamp: bool, include_actor: bool }`，默认两个字段均为 `true`。
- `RequestBody::ExportLog` 增加可选 `include_timestamp`、`include_actor`；反序列化缺省按 `true` 处理。
- `export` 的 Text 路径按 `ExportOptions` 控制字段，Raw 路径忽略这些选项。
- 新增 `CoreClient.exportLog(session: string, options: ExportOptions): Promise<string>`，返回 Text 内容。

- [x] **步骤 1：** 定义 Rust 导出选项、协议字段和默认值；更新 CLI/MCP 构造请求时明确传入 `true`。
- [x] **步骤 2：** 修改 TextExporter：可省略时间前缀及来源字段，包括 Meta creator 和事件详情中的 `source`；保持方向、事件名、其他详情及 Raw 原样输出。
- [x] **步骤 3：** 在 TypeScript 协议类型和 CoreClient 中增加与 Rust 一致的导出请求方法。
- [x] **步骤 4：** 已执行 `cargo check --locked` 和 `npm run compile`，Rust 与 TypeScript 接口编译通过。

### 任务 2：VS Code 导出交互

**文件：**
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/src/sessionProvider.ts`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/README.md`

**接口：**
- 注册 `sharecore.exportLog`，支持从命令面板调用或接收会话树项目作为参数。
- Text 导出用多选 QuickPick 展示“包含时间戳”“包含操作来源（Human / AI）”，默认均选中。
- 导出内容经保存对话框写入用户指定路径；取消任一步骤时无文件写入。

- [x] **步骤 1：** 在扩展清单贡献导出命令，并在会话行菜单加入该命令。
- [x] **步骤 2：** 实现会话选择、Text 选项 QuickPick 和保存对话框；正确处理取消和错误提示。
- [x] **步骤 3：** 更新 VS Code README，说明菜单入口、两个选项默认开启及 Raw 不受影响。
- [x] **步骤 4：** 已执行 `npm run compile`、`cargo check --locked` 和 `git diff --check`。

## 验收与交付

- MCP/CLI 不传新参数时 Text 输出与当前默认一致。
- VS Code 的两个复选选项能独立关闭；Raw 行为不变。
- 在局域网 Web 客户端计划完成后，与该功能一起将扩展和 core 版本升级至 `0.1.4` 并打包。

当前工作约束不添加或运行测试；以编译、构建和差异检查验证交付。
