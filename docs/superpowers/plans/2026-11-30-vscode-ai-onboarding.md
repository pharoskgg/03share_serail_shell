# VS Code 首次 AI 接入引导实施计划

> **执行说明：** 使用 Native 方式由当前会话逐项实施；按清单跟踪任务。保留仓库中已有的未提交修改。

**目标：** VS Code 插件首次激活时提示用户接入 Claude Code 或 DeepSeek Harness，并支持之后手动重新打开接入选择。

**架构：** 在扩展激活流程中加入一次性提示与可重复命令；Claude 复用现有用户级 MCP 流程。新增 DeepSeek Harness 接入模块，发现并选择现有 profile，调用 DSH CLI 安装官方 MCP 客户端，再原子更新 profile patch；profile 指向稳定的 ShareCore MCP 启动器，启动器转发到 VSIX 当前 core。

**技术栈：** VS Code Extension API、TypeScript、Node.js `fs`/`child_process`、现有 Rust core CLI、VSIX 打包脚本。

**设计稿：** `docs/superpowers/specs/2026-11-30-vscode-ai-onboarding-design.md`

## 全局约束

- 扩展与 core 版本均升级至 `0.1.3`。
- 保持 `win32-x64`、`linux-x64`、`darwin-x64`、`darwin-arm64` 四个 VSIX 目标。
- 仅在用户明确选择 Claude 或 DeepSeek Harness 后修改相应配置。
- DeepSeek Harness 仅操作用户选择的已有 profile，不创建 profile、不自动启动或重启 Harness。
- 所有用户可见文本、文档和代码注释使用中文。
- 不覆盖未标记为 ShareCore 管理的同名 MCP 配置；写 patch 前备份，写入采用临时文件加原子替换。

## 重点审查情形

- 多个 VS Code 窗口同时首次激活时，只显示一次引导；用共享存储锁和过期锁清理避免重复提示或永久卡住。
- 找不到 DSH CLI 或没有现成 profile 时，不改 profile 文件，并给出可操作提示。
- DSH 客户端安装失败时，不写 ShareCore patch；安装成功但 patch 写入失败时，明确说明部分完成状态。
- patch 文件为空、无末尾换行、含有其他用户配置或已有 ShareCore 管理块时，保留未管理内容并确保重复执行不追加重复项。
- Windows 路径含空格、反斜杠或中文字符时，稳定启动器仍能正确调用 core 并将 stdio 透传给 DSH。
- 串口长写入每累计成功发送 8 字节等待 15 毫秒；短写入间的计数继续累计。

---

### 任务 1：首次引导与可重复接入命令

**文件：**
- 修改：`vscode-extension/src/extension.ts`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/package-lock.json`

**接口：**
- 新增 `sharecore.connectAiClient` 命令，打开 Claude Code、DeepSeek Harness 两个首次引导选项；保留已有 Claude/Codex MCP 命令。
- 新增 `showAiOnboardingOnce(context: vscode.ExtensionContext, output: vscode.OutputChannel): Promise<void>`，使用扩展 `globalState` 记录已显示状态，并用全局存储锁串行化多窗口首次激活。
- 用户选择 Claude 时调用现有 `connectClaudeMcp`；选择 DeepSeek Harness 时调用任务 2 的 `connectDeepSeekHarnessMcp`；关闭提示或选择“稍后”时不更改 AI 配置。

- [x] **步骤 1：** 在 `activate` 中调用一次性引导函数，并注册可重复接入命令；引导仅在首次激活时显示。
- [x] **步骤 2：** 使用字符串按钮呈现“接入 Claude Code”“接入 DeepSeek Harness”“稍后”；确保在打开提示前持久化已显示状态，失败后仍可通过命令重试。
- [x] **步骤 3：** 给 DSH 接入加错误捕获和中文输出日志；现有 Claude 与 Codex 命令保持原有行为。
- [x] **步骤 4：** 在扩展清单中新增命令与应用级设置 `sharecore.deepSeekHarnessPath`（默认 `dsh`），将 `package.json` 和锁文件版本同步到 `0.1.3`。
- [x] **步骤 5：** 运行 `npm run compile`，确认 TypeScript 编译成功。

### 任务 2：DeepSeek Harness profile 自动配置

**文件：**
- 新增：`vscode-extension/src/deepSeekHarnessMcp.ts`
- 修改：`vscode-extension/src/runtime.ts`
- 修改：`vscode-extension/src/extension.ts`

**接口：**
- 导出 `connectDeepSeekHarnessMcp(context: vscode.ExtensionContext, output: vscode.OutputChannel): Promise<void>`。
- DSH home 优先读取 `DSH_HOME`，否则使用 `~/.dsh`；从 `profiles` 目录列出含有效 `package.json` 的已有 profile，并用字符串项供用户选择。
- 使用配置的 `sharecore.deepSeekHarnessPath` 运行 `dsh plugin --profile <profile> add @deepseek-ai/dsh-mcp-client`；命令用 `spawn` 参数数组执行，不经 shell。
- 在所选 profile 的 `cordis.patch.yml` 中维护带注释边界的 ShareCore 区块，写入官方 `@deepseek-ai/dsh-mcp-client` 的 stdio 配置，服务名为 `sharecore`，core 参数为 `mcp --name deepseekharness`，环境变量传递同一个 ShareCore home 和串口追加回车设置。
- 若发现没有管理标记的同名 ShareCore 配置，则停止并提示用户处理，不覆盖用户配置；已有管理区块则替换该区块而非重复追加。

- [x] **步骤 1：** 实现 DSH home 解析、已有 profile 发现、CLI 路径读取和 profile 字符串选择。
- [x] **步骤 2：** 实现 DSH CLI 调用，区分命令不存在、profile 未初始化、安装失败和超时；安装失败时不写 patch。
- [x] **步骤 3：** 实现带备份、管理区块识别、同名冲突保护和原子替换的 patch 更新；确保文件原有文本与编码内容保留。
- [x] **步骤 4：** 接入稳定启动器参数并写入 MCP 配置；完成后提示重启所选 DSH profile，失败时报告已经完成的安装步骤和可重试命令。
- [x] **步骤 5：** 运行 `npm run compile`，确认 DeepSeek Harness 模块和 VS Code API 类型检查通过。

### 任务 3：稳定 MCP 启动器、说明与 VSIX

**文件：**
- 修改：`vscode-extension/src/runtime.ts`
- 修改：`vscode-extension/README.md`
- 修改：`vscode-extension/package.json`
- 修改：`vscode-extension/package-lock.json`
- 生成：`artifacts/sharecore-vscode-win32-x64-0.1.3.vsix`

**接口：**
- 新增 `ensureDeepSeekHarnessMcpLauncher(context: vscode.ExtensionContext, target?: string): Promise<{ command: string; args: string[] }>`；返回全局存储中稳定的启动器命令。Windows 用 PowerShell 脚本透传 stdio，macOS/Linux 用 `/bin/sh` 脚本透传 stdio；两种脚本均转发到当前扩展版本提取的 core。
- 启动器用临时文件加原子替换更新；profile patch 保持指向稳定启动器路径，避免扩展升级后留下旧 VSIX 绝对路径。

- [x] **步骤 1：** 按当前平台创建或更新稳定启动器，正确引用 `ensureBundledCore` 返回的当前 core 路径；非 Windows 启动器设置可执行权限。
- [x] **步骤 2：** 在 README 中说明首次提示、Claude/DSH 选择、profile 修改、DSH 重启要求、手动重试命令及 DSH CLI 路径设置。
- [x] **步骤 3：** 本机执行 `node scripts/package-vsix.mjs --target win32-x64`，确认生成 0.1.3 VSIX。
- [x] **步骤 4：** 检查 VSIX 清单版本、命令贡献、设置、内置 core 和产物大小；执行 `git diff --check`。

## 范围自查

- 一次性提示、稍后和重复入口：任务 1。
- Claude 与现有 Codex 流程兼容：任务 1。
- DeepSeek Harness 自动安装客户端、profile 选择与配置备份：任务 2。
- 失败恢复、重复执行和同名冲突：任务 2。
- 跨版本稳定启动器、中文说明、版本升级与 VSIX 工件：任务 3。
- 串口节流从 6 字节/10 毫秒改为 8 字节/15 毫秒，并同步文档和 core 版本：任务 4。

当前实现按本轮工作约束不新增或运行测试；使用 TypeScript 编译、VSIX 打包和差异检查验证交付。

### 任务 4：调整串口发送节奏

**文件：**
- 修改：`src/backend/serial.rs`
- 修改：`Cargo.toml`
- 修改：`Cargo.lock`
- 修改：`README.md`
- 修改：`vscode-extension/README.md`

**接口：**
- 将 `WRITE_CHUNK_BYTES` 设为 `8`，`WRITE_CHUNK_DELAY_MS` 设为 `15`。
- 继续跨多次 `write` 调用累计已成功发送字节；仅在累计达到 8 字节后、锁外等待 15 毫秒。
- core crate 版本由 `0.1.2` 升至 `0.1.3`；Cargo 锁文件只更新 sharecore 自身版本，不改依赖版本。

- [x] **步骤 1：** 更新串口节流常量和中文注释，保持已有短写入累计逻辑不变。
- [x] **步骤 2：** 更新根 README 与 VS Code README 中的节奏说明为每 8 字节等待 15 毫秒。
- [x] **步骤 3：** 将 `Cargo.toml` 中 core 版本更新至 `0.1.3`，并同步 `Cargo.lock` 的 sharecore 包版本。
- [x] **步骤 4：** 检索仓库，确认用户文档中不再把当前节奏写成 6 字节/10 毫秒。
