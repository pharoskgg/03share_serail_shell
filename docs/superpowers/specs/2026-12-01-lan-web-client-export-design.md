# 局域网 Web 客户端与可选日志字段设计

## 目标

在现有 ShareCore 会话 core 中增加浏览器 Web 客户端，使 VS Code 用户可以选择启用或关闭局域网访问。网页端提供完整的共享终端和串口会话控制。VS Code 同时增加日志导出命令，让用户选择文本导出是否包含时间戳及操作来源（Human、AI）。

## 当前结构

- Rust core 只在 `127.0.0.1` 上监听 WebSocket `/v1`，服务端本身没有网页界面。
- WebSocket 握手中的 `auth` 当前只接受空值；角色已区分 `human` 和 `ai`，权限检查支持只读限制。
- JSONL 日志已保留时间戳、来源和原始字节。Text 导出固定显示时间戳及来源；Raw 导出原样复制 JSONL。
- VS Code 当前没有导出日志命令；MCP 和 CLI 已有 Text/Raw 导出。

## 目标与非目标

### 目标

- VS Code 设置 `sharecore.webClient.enabled` 提供明确的启用开关，默认关闭；启停时不重启 core、不结束现有会话。
- 开启后，core 在当前私有局域网接口提供内嵌网页和 WebSocket 服务。网页端可列出、新建、Attach、输入、调整终端尺寸、启停会话输入、处理暂停/继续、查看串口数据及确认后关闭会话。
- 远程网页连接的认证可在 VS Code 中选择；默认不要求认证。远程连接固定使用 `human` 角色并校验来源 Origin；认证开启时拒绝缺少或无效令牌的连接。
- 认证开启时，令牌保存在 VS Code SecretStorage，core 只保存令牌摘要。关闭 Web 客户端时停止 LAN listener、断开远程客户端并清除 core 中的令牌摘要；本机 WebSocket、MCP/CLI 和正在运行的会话不受影响。
- Web 服务配置保存在 ShareCore home 的 `config/web-client.json`，使由 MCP/CLI 先行启动的 core 也遵循用户选择；VS Code 激活和设置变化时与该配置同步。
- VS Code 增加“导出会话日志”命令，并在会话行提供入口。Text 导出以默认勾选的选项选择是否包含时间戳和操作来源；Raw 导出仍保持字节级原样。
- core、VSIX 和四个平台（Windows x64、Linux x64、macOS x64、macOS ARM64）保持兼容。

### 非目标与安全边界

- v1 仅面向可信私有局域网，不支持互联网公开访问，也不自动配置路由器或系统防火墙。
- v1 使用 HTTP/WebSocket，不提供 TLS。默认无认证时，同一局域网内任何可连接设备都能控制共享终端和串口；启用认证时，令牌仍可能被不可信网络监听。VS Code 在启用无认证访问时必须明确提示这一点。
- 不增加匿名访客模式；不改变现有 CLI/MCP Raw 导出语义。

## 方案比较

### 方案 A：Rust core 内置 Web 服务（选定）

core 内嵌网页资源，并负责 LAN HTTP 页面、现有会话 WebSocket 协议、可选令牌校验及动态启停。VS Code 通过本机连接更新 core 配置，不需要重启服务。好处是会话数据面和现有权限检查集中在一个进程中，VSIX 可携带同一份 core；代价是需要扩展 Rust 网络服务，并让 WebSocket 握手区分本机连接和远程连接。

### 方案 B：VS Code 启动 Node 网关

扩展启动单独网页服务并代理到本机 core。前端迭代较方便，但要维护额外进程、端口和转发生命周期，且 VS Code 关闭后远端网页不可用。用户选择方案 A。

## 设计

### Web 客户端

- VS Code 提供应用级布尔设置 `sharecore.webClient.enabled`，默认 `false`；另提供打开 Web 客户端及复制/显示访问令牌的命令（仅在认证开启时提供令牌操作）。
- 设置变化后，扩展经本机 core 控制请求更新持久配置；core 运行时启动或停止独立 LAN listener。关闭 LAN listener 只会断开网页端连接，不关闭会话或本机 listener。
- Web listener 只绑定私有局域网地址（IPv4 RFC1918 与 IPv6 ULA），不绑定回环地址或全局公网地址。core 返回当前可用地址和 HTTP 端口供 VS Code 显示及打开浏览器。
- Web 页面资源编译进 Rust core 二进制。HTTP 页面和 `/v1` WebSocket 使用同一来源；Origin 必须与 core 提供页面的来源匹配。
- 终端会话可填写命令及工作目录，缺省使用系统 shell 和用户主目录；串口会话可选择端口并配置波特率、数据位、校验位、停止位、流控和自动重连。
- VS Code 提供应用级布尔设置 `sharecore.webClient.requireAuthentication`，默认 `false`。无认证启用时先显示确认提示，明确说明局域网设备可完整控制会话；用户确认后才启动 listener。
- 认证开启时，由扩展使用密码学安全随机数生成令牌，存入 SecretStorage，并把令牌摘要交给 core。浏览器首次连接时输入令牌；验证通过后页面保存令牌供当前浏览器后续重连。关闭认证或 Web 功能时清除不再需要的摘要及扩展 SecretStorage 令牌。
- LAN 连接只能使用 `human` 角色；认证关闭时允许无令牌连接，开启时必须提供有效令牌。现有本机客户端继续允许无令牌连接；LAN 连接不能调用 Web 服务配置控制操作。
- 启用状态会写入同一 ShareCore home 的 `config/web-client.json`，并在服务启动时读取。Web 服务启用时 core 不因空闲超时退出，直到用户关闭开关。
- 令牌不得出现在 URL、日志、错误详情或页面静态资源中。认证开启时，界面可显示或复制令牌；所有启用流程均提示 HTTP 无加密的安全边界。

### VS Code 日志导出

- 命令“ShareCore: 导出会话日志”支持命令面板和会话行菜单；未从会话行调用时先让用户选择会话。
- 选择 Text 导出后显示两个默认勾选项：“包含时间戳”和“包含操作来源（Human / AI）”；保存对话框选择输出路径。
- Text 导出关闭操作来源时，移除数据来源、事件详情里的 `source` 及会话元数据里的 `creator`，但保留方向、事件名和其他详情。开启时保留 `human:<客户端名>`、`ai:<客户端名>` 或 `device` 来源。
- Text 导出关闭时间戳时，所有行均不显示时间字段。MCP、CLI 未传选项时继续默认包含时间戳和操作来源，保持现有输出。
- Raw 导出不展示元数据复选项，始终逐字节复制原始 JSONL，不做删除或格式化。

## 实现边界与验收

- Rust core 管理 Web 服务设置、内嵌资源、LAN 地址发现、访问令牌摘要、认证和文本导出选项。
- VS Code 管理启停设置、令牌 SecretStorage、URL/令牌展示、浏览器打开及文本导出交互。
- 验收时确认默认关闭时没有 LAN listener；启用后私有地址可访问且错误令牌被拒绝；关闭后网页访问停止而本机会话继续；MCP/CLI 行为保持兼容；VS Code 两个导出选项独立生效；Raw 内容未变。
- 版本建议从 `0.1.3` 升至 `0.1.4`，沿用当前逐次递增 patch 版本的发布方式。

## 需要审阅的假设

- Web 默认关闭；启用后认证可选且默认关闭；无认证模式明确提示风险，仅用于可信 LAN。
- “操作来源”以完整日志来源标签显示（`human:<客户端名>`、`ai:<客户端名>`、`device`）；关闭后在 Text 文本中移除来源字段。
- Web 功能不要求停掉或重启 core；core 在 Web 服务启用期间保持运行。
