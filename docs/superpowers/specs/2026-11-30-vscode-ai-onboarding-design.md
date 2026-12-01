# VS Code 首次 AI 接入引导设计

## 意图

ShareCore VS Code 插件安装并在 VS Code 首次激活后，提示用户一次性接入 Claude Code 或 DeepSeek Harness，减少用户自行寻找配置步骤的成本。

## 目标

- 首次激活时弹出“接入 Claude Code”“接入 DeepSeek Harness”“稍后”三个选项；将提示状态保存在扩展全局状态中。
- Claude Code 复用现有用户级 MCP 接入逻辑。
- DeepSeek Harness 由用户选择一个已存在的 profile；插件安装官方 `@deepseek-ai/dsh-mcp-client`，再向该 profile 的 `cordis.patch.yml` 加入 ShareCore stdio MCP 项。
- 串口 core 写入节奏改为跨多次短写入累计，每发送 8 字节等待 15 毫秒。
- 配置只在用户明确选择客户端后修改。保留 profile 原内容，使用可识别的 ShareCore 管理块、备份和幂等检查；操作失败时说明已完成和未完成的步骤。
- 提供命令以便用户之后再次打开接入选择；“稍后”不阻止用户以后手动接入。
- 接入成功后提示需要重启 DeepSeek Harness 使 profile 配置生效。

## 非目标

- 首次提示不包含 Codex；现有 Codex MCP 命令保持可用。
- 插件不安装 DeepSeek Harness 本体，也不自动关闭或重启它。
- 不修改未选择的 profile，也不覆盖用户手工创建的同名 MCP 项。

## 方案

- **方案 A（已选）**：首次激活弹出客户端选择；选择 DeepSeek Harness 后自动安装官方 MCP 客户端并写入用户选定 profile。优点是接近一键接入；需要安全编辑 profile，并在失败时明确报告部分完成状态。
- **方案 B**：仅显示配置片段，由用户安装客户端并手动编辑 profile。实现更轻，但不满足一键接入预期。

## 设计决定

- VS Code 扩展在安装后的首次激活（通常是安装完成后的启动或窗口重载）显示提示；VS Code 没有在扩展代码开始运行前可用的安装回调。
- 用字符串按钮呈现选择项，并在全局状态中记录提示已显示；失败后用户可通过命令重试。
- DSH home 使用 `$DSH_HOME`，未设置时使用 `~/.dsh`；只列出其中已有的 `profiles`，由用户选一个。CLI 默认使用 `dsh`，并提供应用级路径设置供自定义。
- DeepSeek Harness 接入调用 `dsh plugin --profile <profile> add @deepseek-ai/dsh-mcp-client`，在 profile patch 中加入 `serverName: sharecore`、`transport: stdio`、ShareCore core 命令和 `mcp --name deepseekharness` 参数。
- ShareCore 配置写入稳定的插件管理命令路径，避免扩展升级后 profile 指向旧版 VSIX 路径。profile 已有 ShareCore MCP 配置时不重复追加；保存前备份 patch，并用原子写入保留其他内容。
- Claude 接入继续使用现有用户级配置实现。新增功能发布时将 VSIX 和 core 版本升至 0.1.3。

## 约束与恢复

- 找不到 DSH CLI 或现有 profile 时，不创建 profile、不改配置，显示可操作的错误说明。
- DSH 依赖安装失败时不写 profile patch；patch 写入失败时保留备份和安装结果，允许用户重试。
- 插件不自动启动或重启 DSH；成功提示用户重启对应 profile。
- 用户取消选择或关闭提示后，不修改 AI 客户端配置；可用命令再次打开选择。

## 参考

- [DeepSeek Harness 官方 MCP 客户端配置](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/mcp/mcp-client/README.md)
- [DeepSeek Harness 官方 profile 插件安装和 patch 层说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/user/develop/basic/publish.md)
- [DeepSeek Harness 官方 home 路径规则](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/util/home-paths/src/index.ts)
