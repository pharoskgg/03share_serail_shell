# sharecore WebSocket 协议 v1

本文写给要开发 sharecore 客户端的人（VSCode 扩展、网页、桌面程序等），不需要读过 core 的源码。

sharecore 是本机上的一个 core 进程。AI 和人通过它共享终端（terminal）会话和串口（serial）会话。协议参照 tmux control mode：文本帧（text frame）承载 JSON 控制消息，二进制帧（binary frame）承载会话数据。

类型定义在 `src/protocol.rs`，本文的 JSON 示例都是该模块实际序列化出来的结果。

## 1. 连接

### 1.1 发现 core

core 启动后在运行时目录写发现文件 `<home>/run/core.json`：

```json
{"port":51234,"pid":12345,"version":"0.1.0"}
```

| 字段 | 含义 |
|:---|:---|
| `port` | core 监听的 TCP 端口 |
| `pid` | core 进程号；发现文件可能因 core 异常退出而残留，客户端可以检查该进程是否还在 |
| `version` | core 的软件版本字符串，只用于排查。协议版本在握手时协商，见第 2 节 |

core 先写 `core.json.tmp` 再改名为 `core.json`，读者不会读到写了一半的文件。core 正常退出（空闲退出、Ctrl-C）时删除 `core.json`。同一个 `<home>` 只能运行一个 core：core 在整个生命周期内持有 `<home>/run/core.lock` 的排他锁，第二个实例拿不到锁会报错 `already running` 并退出，不会改动 `core.json`。core 退出时会先送达各连接上已经排队的应答，再关闭连接：例如关闭最后一个会话触发空闲退出时，那条 `close_session` 的 `ok` 应答一定先于关闭帧到达客户端。

`<home>` 的取值：

1. 环境变量 `SHARECORE_HOME` 非空时，取它的值。
2. 否则取系统本地数据目录下的 `sharecore`：Windows 为 `%LOCALAPPDATA%\sharecore`，Linux 为 `$XDG_DATA_HOME/sharecore`（默认 `~/.local/share/sharecore`），macOS 为 `~/Library/Application Support/sharecore`。

读不到发现文件，或者连接被拒绝，说明 core 没有运行。

### 1.2 连接地址

```
ws://127.0.0.1:<port>/v1
```

- 本机 WebSocket 默认只监听 `127.0.0.1`。启用 Web 客户端后，会另在 RFC1918 IPv4 或 IPv6 ULA 私有地址提供网页和 WebSocket 服务；Web 功能默认关闭。
- 路径 `/v1` 同时是协议版本，以后不兼容的改动会使用 `/v2`。其他路径在 HTTP 升级阶段返回 HTTP 404，连接不会建立。
- 本机连接默认不要求鉴权。远程 Web 客户端可选令牌认证；HTTP/WebSocket 不提供 TLS，只适用于可信局域网。

### 1.3 Origin 规则

浏览器发起的 WebSocket 连接一定带 `Origin` 头，而网页里的任意脚本都能连 `127.0.0.1`。为了防止恶意网页操作用户的终端，core 在握手阶段检查它：

- 本机 listener 带 `Origin` 头且不在允许列表中（按字符串精确比较）：返回 HTTP 403，连接不会建立。
- 不带 `Origin` 头（命令行程序、桌面程序、VSCode 扩展的 Node 进程等非浏览器客户端）：允许。
- Web listener 必须带 `Origin`，且只允许与当前网页地址完全一致的值；缺失或不匹配时返回 HTTP 403，不会改变本机 listener 的 Origin 规则。

## 2. 握手

连接建立后，客户端必须先发一条 `hello` 文本帧，core 回 `welcome`。握手完成前发送其他消息是错误。

客户端发送：

```json
{"type":"hello","version":1,"name":"claude","role":"ai","readonly":false}
```

| 字段 | 类型 | 说明 |
|:---|:---|:---|
| `type` | string | 固定为 `"hello"` |
| `version` | u32 | 协议版本，必须为 `1`，否则返回 `bad_request`（`bad request: unsupported protocol version N`） |
| `name` | string | 客户端名字，1 到 64 个字符。它出现在日志的输入来源里，如 `ai:claude` |
| `role` | string | `"ai"` 或 `"human"`，用来在日志里区分 AI 和人的输入 |
| `readonly` | bool | 可选，缺省为 `false`。为 `true` 时该连接不能改变会话，见第 8 节 |
| `auth` | string / null | 本机连接应省略或传 `null`。远程 Web 连接启用令牌认证时必须传访问令牌字符串；关闭认证时可省略或传 `null`。远程连接在 core 中始终记为 `human` 角色。 |

core 应答：

```json
{"type":"welcome","version":1,"conn_id":3,"server_pid":12345}
```

| 字段 | 说明 |
|:---|:---|
| `version` | core 使用的协议版本 |
| `conn_id` | 本连接的 id |
| `server_pid` | core 进程号 |

本机连接传入非空 `auth`、远程令牌错误或缺失时，core 返回一条 `type` 为 `error` 的消息（`id` 为 `null`，见第 3 节）后关闭连接。例如本机 `auth` 为 `{}` 时：

```json
{"id":null,"type":"error","code":"bad_request","message":"bad request: auth not supported for local clients"}
```

远程访问令牌错误时返回通用错误 `bad request: invalid authentication`，不会在错误消息中回显令牌。

第一条文本消息不是合法的 `hello`（不是 JSON、缺字段、`type` 不是 `hello`），或者第一条消息是二进制帧，处理方式相同。连接建立后 10 秒内没有收到 `hello`，core 发送 `bad_request`（`bad request: hello timeout`）后关闭连接。

## 3. 消息关联

连接上有三类文本消息，用顶层 `type` 区分。

| `type` | 方向 | 含义 |
|:---|:---|:---|
| `ok` | core 到客户端 | 对某个请求的成功应答，带 `id` 和 `result` |
| `error` | core 到客户端 | 对某个请求的失败应答，带 `id`、`code`、`message` |
| `event` | core 到客户端 | 主动推送的事件，没有 `id` |

请求是扁平的 JSON 对象：`id` 与 `type` 以及该请求的参数在同一层。`id` 由客户端分配（u64），同一连接内不要重复使用还没收到应答的 `id`。core 在应答里原样带回这个 `id`，客户端据此把应答和请求对上。请求里未知的多余字段会被忽略。

可以不等应答连续发出多个请求。core 按到达顺序逐个处理同一连接上的请求，处理完一个才开始下一个，所以同一客户端连续发出的两个 `write` 一定按顺序进入设备，应答也按请求顺序发出。唯一的例外是 `wait`：它在后台等待，不阻塞之后的请求，它的应答可能晚于后发请求的应答。不同连接之间的请求没有顺序保证。

成功应答：

```json
{"id":3,"type":"ok","result":{}}
```

失败应答：

```json
{"id":8,"type":"error","code":"readonly","message":"client is readonly"}
```

`code` 是稳定的机器可读错误码（见第 7 节），`message` 是英文说明，只用于展示和排查，不要解析它。

`message` 的取值见第 7 节；`bad_request` 类错误的 `message` 都以 `bad request: ` 开头，例如 `bad request: auth not supported for local clients`。

请求本身无法解析时（不是 JSON、缺字段、`type` 未知），core 仍然回 `error`，`code` 为 `bad_request`，连接保持打开。能从原文取出 `id` 时回显该 `id`，取不出来时 `id` 为 `null`。这种情况下 `message` 是解析器给出的说明，没有 `bad request: ` 前缀：

```json
{"id":null,"type":"error","code":"bad_request","message":"invalid json: expected value at line 1 column 1"}
```

客户端发来的二进制帧同样回 `bad_request`，`id` 为 `null`，`message` 为 `bad request: binary messages are not accepted`。WebSocket 的 ping/pong 由 core 自动应答。

事件（`type` 为 `event`）可以在任意时刻到达，包括在某个请求发出之后、应答到达之前。客户端不要假设“下一条消息就是我的应答”。

## 4. 请求

下面每个请求给出一个请求示例和对应的结果（`result`）示例。示例里 `session` 字段写的是会话名 `build`。

通用约定：

- `session` 是字符串，可以是会话 id 的十进制文本（如 `"1"`），也可以是会话名。找不到时返回 `not_found`。
- 没有返回数据的请求，`result` 是 `{}`。
- `since` 和 `next` 都是会话原始输出的字节偏移，从会话创建时的 0 开始累计，不随历史缓冲回绕而重置。

### 4.1 list_sessions

列出所有会话。

```json
{"id":1,"type":"list_sessions"}
```

```json
{"id":1,"type":"ok","result":{"sessions":[{"clients":1,"created_ms":1764466818000,"creator":"ai:claude","id":1,"input_enabled":true,"kind":"terminal","log_path":"C:\\Users\\me\\AppData\\Local\\sharecore\\logs\\terminal-1.jsonl","name":"build","size":[120,30],"state":"running","summary":"bash"}]}}
```

`sessions` 的每个元素是一个 SessionInfo：

| 字段 | 类型 | 说明 |
|:---|:---|:---|
| `id` | u32 | 会话 id |
| `name` | string | 会话名，创建时没有指定则为 `<kind><id>` |
| `kind` | string | `"terminal"` 或 `"serial"` |
| `creator` | string | 创建者，如 `ai:claude` |
| `created_ms` | i64 | 创建时间，Unix epoch 毫秒 |
| `clients` | number | 当前订阅该会话的连接数 |
| `state` | string | `"running"`、`"disconnected"`（串口掉线，等待重连）或 `"exited"` |
| `input_enabled` | bool | 输入开关，见第 8 节 |
| `size` | [cols, rows] 或 null | 窗口大小；没有窗口概念的会话（串口）为 `null` |
| `log_path` | string | 该会话日志文件的绝对路径 |
| `summary` | string | 终端是程序名，串口是端口名 |

### 4.2 create_session

创建会话。

```json
{"id":2,"type":"create_session","kind":"terminal","name":"build","params":{"program":"bash"}}
```

| 字段 | 说明 |
|:---|:---|
| `kind` | `"terminal"` 或 `"serial"`；未知类型返回 `invalid_params` |
| `name` | 可选，会话名 |
| `params` | 可选，缺省为 `{}`；内容由 `kind` 决定，见下 |

```json
{"id":2,"type":"ok","result":{"existing":false,"session":{"clients":1,"created_ms":1764466818000,"creator":"ai:claude","id":1,"input_enabled":true,"kind":"terminal","log_path":"C:\\Users\\me\\AppData\\Local\\sharecore\\logs\\terminal-1.jsonl","name":"build","size":[120,30],"state":"running","summary":"bash"}}}
```

`existing` 为 `true` 表示命中了已有会话，没有新建。串口按端口去重：对同一个端口再次 `create_session`，返回已有会话；终端每次都新建。同一个端口正在打开时返回 `busy`。

`kind` 为 `terminal` 的 `params`（均可选，未知字段被忽略）：

| 字段 | 说明 |
|:---|:---|
| `program` | 要启动的程序，缺省为系统默认 shell |
| `args` | 字符串数组，命令行参数 |
| `cwd` | 工作目录 |
| `env` | 字符串到字符串的对象，附加环境变量 |
| `cols`、`rows` | 初始窗口大小，缺省 120 x 30，取值 1 到 65535 |

`kind` 为 `serial` 的 `params`：

```json
{"id":15,"type":"create_session","kind":"serial","params":{"baud":115200,"port":"COM3"}}
```

| 字段 | 说明 |
|:---|:---|
| `port` | 必填，端口名，如 `COM3` 或 `/dev/ttyUSB0` |
| `baud` | 波特率，缺省 115200 |
| `data_bits` | 5 到 8，缺省 8 |
| `stop_bits` | 1 或 2，缺省 1 |
| `parity` | `"none"`（缺省）、`"odd"`、`"even"` |
| `flow` | `"none"`（缺省）、`"software"`、`"hardware"` |
| `reconnect` | 断线后是否自动重连，缺省 `true` |

参数不合法返回 `invalid_params`，端口被其他程序占用返回 `busy`。

### 4.3 close_session

关闭会话并结束其后端（终端会杀掉 shell，串口会关闭端口）。

```json
{"id":3,"type":"close_session","session":"build"}
```

```json
{"id":3,"type":"ok","result":{}}
```

关闭后所有连接会收到 `session_closed` 事件。

### 4.4 subscribe

订阅会话的实时输出。

```json
{"id":4,"type":"subscribe","session":"build"}
```

```json
{"id":4,"type":"ok","result":{"session":1,"sub":1}}
```

| 字段 | 说明 |
|:---|:---|
| `session` | 会话 id |
| `sub` | 本连接内分配的订阅 id。之后该会话的二进制帧都用它标识，见第 6 节 |

应答之后，core 先发一个 snapshot 帧（终端）或 replay 帧（串口），再发 output 帧。快照为空时也会发这一帧（数据部分为空）。

- 同一连接对同一会话再次 `subscribe`，会替换旧订阅：core 分配一个新的 `sub`，并重新发 snapshot/replay 帧，旧 `sub` 不再有新帧。旧 `sub` 已在途的帧仍可能到达，客户端应忽略未知或旧 `sub` 的帧。
- 订阅已结束（`state` 为 `exited`）的会话仍返回 `ok`，但只会收到 snapshot/replay 帧，之后没有 output 帧。会话进程退出后很快会从列表中移除（见 `session_closed` 事件），此后 `subscribe` 返回 `not_found`。

### 4.5 unsubscribe

```json
{"id":5,"type":"unsubscribe","session":"build"}
```

```json
{"id":5,"type":"ok","result":{}}
```

取消后不再推送该会话的二进制帧。应答之前已在途的帧仍可能到达，客户端应忽略不再订阅的 `sub`。

### 4.6 continue

恢复被 `paused` 事件暂停的推送，见第 5 节。

```json
{"id":6,"type":"continue","session":"build"}
```

```json
{"id":6,"type":"ok","result":{}}
```

应答之后，core 先发一个新的 snapshot 帧（终端）或 replay 帧（串口），再继续发 output 帧。当前没有被暂停，或本连接没有订阅该会话时，`continue` 什么也不做，仍回 `ok`，不会多发快照。

### 4.7 write

向会话写入原始字节。`data` 是 base64（标准字母表，带填充）。

```json
{"id":7,"type":"write","session":"build","data":"bHMgLWxhCg=="}
```

上例的 `data` 解码后是 `ls -la\n`。

```json
{"id":7,"type":"ok","result":{}}
```

只读连接返回 `readonly`；会话的输入开关关闭时返回 `input_disabled`。`data` 不是合法 base64 时返回 `bad_request`。

### 4.8 resize

调整终端窗口大小。

```json
{"id":8,"type":"resize","session":"build","cols":120,"rows":30}
```

```json
{"id":8,"type":"ok","result":{}}
```

成功后所有连接会收到 `resized` 事件。只读连接返回 `readonly`；不支持窗口大小的会话（串口）返回 `unsupported`。

### 4.9 set_input

打开或关闭会话的输入开关，见第 8 节。

```json
{"id":9,"type":"set_input","session":"build","enabled":false}
```

```json
{"id":9,"type":"ok","result":{}}
```

成功后所有连接会收到 `input_changed` 事件。只读连接返回 `readonly`。

### 4.10 screen

取终端当前屏幕的文本。

```json
{"id":10,"type":"screen","session":"build"}
```

```json
{"id":10,"type":"ok","result":{"cols":120,"cursor":[2,2],"rows":30,"text":"$ ls\nfile.txt\n$ "}}
```

| 字段 | 说明 |
|:---|:---|
| `text` | 屏幕文本，行之间用 `\n` 分隔 |
| `cols`、`rows` | 屏幕大小 |
| `cursor` | 光标位置 `[row, col]`，从 0 开始 |

没有屏幕的会话（串口）返回 `unsupported`。

### 4.11 read_history

从偏移 `since` 起读取会话的原始输出。

```json
{"id":11,"type":"read_history","session":"build","since":0,"max":65536}
```

```json
{"id":11,"type":"ok","result":{"data":"bHMNCg==","next":4,"truncated":false}}
```

| 请求字段 | 说明 |
|:---|:---|
| `since` | 起始偏移 |
| `max` | 可选，最多返回的字节数。缺省为 1048576（1 MiB）；大于 4194304（4 MiB）时按 4 MiB 处理 |

| 结果字段 | 说明 |
|:---|:---|
| `data` | base64 编码的原始字节 |
| `next` | 下次继续读取用的偏移 |
| `truncated` | 想要的数据有一部分拿不到时为 `true`：要么已被挤出历史缓冲（每个会话只保留最近 4 MiB），要么超过 `max` 被裁掉了头部 |

增量读取的写法是：第一次 `since` 取 0，之后每次把上一次结果的 `next` 作为新的 `since`。

### 4.12 wait

等待某个条件成立，用于“发了命令，等它跑完”这类场景。

```json
{"id":12,"type":"wait","session":"build","since":1024,"cond":{"type":"regex","pattern":"\\$ $"},"timeout_ms":5000}
```

| 请求字段 | 说明 |
|:---|:---|
| `since` | 只看这个偏移之后的输出 |
| `read_max` | 可选。额外返回从 `since` 起最多这么多字节的历史，上限 4 MiB。 |
| `cond` | 等待条件，见下 |
| `timeout_ms` | 最长等待毫秒数 |

`cond` 有三种：

| 写法 | 含义 |
|:---|:---|
| `{"type":"command_done"}` | 等到 `since` 之后出现命令结束标记（OSC 133 D）。会话从未出现过 OSC 133 时，退化为连续 1500 ms 没有新输出 |
| `{"type":"quiet","ms":500}` | 等到连续 `ms` 毫秒没有新输出 |
| `{"type":"regex","pattern":"..."}` | 等到 `since` 之后的文本视图匹配正则；正则非法返回 `invalid_params` |

```json
{"id":12,"type":"ok","result":{"matched":true,"next":2048,"reason":"regex"}}
```

| 结果字段 | 说明 |
|:---|:---|
| `matched` | 条件是否成立 |
| `reason` | 结束原因：`command_done`、`quiet`、`fallback_quiet`、`regex` 表示条件成立；`exited` 表示会话已结束，`timeout` 表示超时，这两种情况 `matched` 为 `false` |
| `next` | 返回时的历史末尾偏移，可作为下一次 `read_history` 或 `wait` 的 `since` |
| `history` | 提供 `read_max` 时返回。格式与 `read_history` 的 `result` 相同，即使等待期间会话已结束也可读到退出前的输出。 |
| `state` | 提供 `read_max` 时返回。与 `history` 同时取样的会话状态。 |

等待期间连接仍可收发其他请求。超时不是错误，应答仍是 `ok`。

### 4.13 list_serial_ports

枚举本机串口。

```json
{"id":13,"type":"list_serial_ports"}
```

```json
{"id":13,"type":"ok","result":{"ports":[{"description":"USB Serial Port (FTDI)","name":"COM3"}]}}
```

枚举失败时 `ports` 为空数组。

### 4.14 export_log

导出会话日志。

```json
{"id":14,"type":"export_log","session":"build","format":"text"}
```

`format` 可选，缺省为 `"text"`。Text 可通过两个可选布尔字段省略时间戳或操作来源；未传时均为 `true`。Raw 会忽略这两个选项并逐字节返回原始 JSONL。

```json
{"id":14,"type":"export_log","session":"build","format":"text","include_timestamp":false,"include_actor":false}
```

```json
{"id":14,"type":"ok","result":{"content":"# session 1 build terminal created by ai:claude\n[2026-11-30 09:00:00.123] ai:claude >> ls\n[2026-11-30 09:00:00.135] device << file.txt\n","format":"text"}}
```

| `format` | `content` |
|:---|:---|
| `"text"` | 给人和 AI 阅读的文本，转义序列已去除，格式见下 |
| `"raw"` | 日志文件原样内容，即 JSON Lines 文本（每行一个 JSON 对象，数据用 base64 保存）。它本身是 JSON，所以一定是合法 UTF-8，可以直接放进字符串 |

`text` 格式逐行如下（时间为 core 所在机器的本地时间）：

- 第一行 `# session <id> <name> <kind> created by <creator>`。
- 数据行 `[YYYY-MM-DD HH:MM:SS.mmm] <source> <arrow> <文本>`。`<source>` 是输入来源 `ai:<name>` / `human:<name>`，或者表示设备输出的 `device`；`<arrow>` 为 `>>`（写入会话的输入）或 `<<`（会话的输出）。同一来源连续的数据接在同一行，遇到换行或换了来源才另起一行。非法 UTF-8 字节写成 `\xNN`。
- 事件行 `[YYYY-MM-DD HH:MM:SS.mmm] * <事件名> <JSON 详情>`，例如 resize、输入开关。
- 日志里无法解析的行写成 `[?] * corrupt_line <行号>`。

`include_timestamp:false` 会从数据行、事件行和损坏行标记中移除时间字段。`include_actor:false` 会从会话元信息移除 `creator`、从数据行移除来源标签、从事件详情移除顶层 `source`；方向、事件名及其他事件字段保留。MCP、CLI 未指定时继续包含两类字段。

只能导出仍在列表中的会话，已关闭的会话返回 `not_found`；它的日志文件仍在 `log_path`，可以直接读取。

### 4.15 configure_web_client

此请求只允许本机 Human 客户端，远程 Web 连接会收到 `unsupported`。配置会保存到 ShareCore home 下的 `config/web-client.json`，服务运行中会立即启用或关闭 LAN listener，不结束会话。请求在 listener 应用对应配置后才返回成功；重复请求会校准磁盘配置但不重启 listener。

```json
{"id":16,"type":"configure_web_client","enabled":true,"require_authentication":true,"token_sha256":"<64 位十六进制 SHA-256 摘要>"}
```

`require_authentication` 缺省为 `false`。认证开启时，`token_sha256` 必须是 VS Code 生成的访问令牌 SHA-256 摘要；认证关闭或功能关闭时会清除摘要。该请求成功后返回：

```json
{"id":16,"type":"ok","result":{"enabled":true,"require_authentication":true}}
```

### 4.16 web_client_status

查询当前网页服务状态和可用地址，不包含访问令牌或摘要；本机和远程连接都可读取。

```json
{"id":17,"type":"web_client_status"}
```

```json
{"id":17,"type":"ok","result":{"enabled":true,"require_authentication":false,"urls":["http://192.168.1.20:51342"]}}
```

没有可用私有地址或 listener 启动失败时，`error` 会包含错误说明，`urls` 为空。

## 5. 事件

事件是 `type` 为 `event` 的文本消息，`event` 字段是事件名，其余字段随事件而定。事件没有 `id`。除 `paused` 外，事件广播给所有已握手的连接，不要求订阅。

```json
{"type":"event","event":"session_created","id":1,"name":"build","kind":"terminal","creator":"ai:claude","created_ms":1764466818000,"clients":1,"state":"running","input_enabled":true,"size":[120,30],"log_path":"C:\\Users\\me\\AppData\\Local\\sharecore\\logs\\terminal-1.jsonl","summary":"bash"}
```

| 事件 | 字段 | 含义 |
|:---|:---|:---|
| `session_created` | 同 SessionInfo（第 4.1 节）的全部字段，平铺在事件对象里 | 新会话已创建 |
| `session_closed` | `id`: u32，`reason`: string | 会话已关闭并从列表移除；`reason` 是说明文字，如 `"exited"` |
| `exited` | `id`: u32，`code`: i32 或 null | 会话的进程已退出，`code` 是退出码，取不到时为 `null`。此后 `state` 为 `exited` |
| `disconnected` | `id`: u32，`reason`: string | 串口掉线，`state` 变为 `disconnected`，core 会自动重连（`reconnect` 为 `true` 时） |
| `reconnected` | `id`: u32 | 串口已重连 |
| `input_changed` | `id`: u32，`enabled`: bool | 输入开关改变 |
| `resized` | `id`: u32，`cols`: u16，`rows`: u16 | 窗口大小改变 |
| `command` | `id`: u32，`mark` | shell integration（OSC 133）标记，见下 |
| `paused` | `session`: u32 | 只发给被暂停的那个连接，见下 |
| `events_lagged` | `missed`: u64 | 该连接消费事件太慢，core 丢掉了 `missed` 条事件。客户端应重新 `list_sessions` 同步状态 |

各事件的示例：

```json
{"type":"event","event":"session_closed","id":1,"reason":"exited"}
{"type":"event","event":"exited","id":1,"code":0}
{"type":"event","event":"disconnected","id":2,"reason":"device removed"}
{"type":"event","event":"reconnected","id":2}
{"type":"event","event":"input_changed","id":1,"enabled":false}
{"type":"event","event":"resized","id":1,"cols":100,"rows":40}
{"type":"event","event":"command","id":1,"mark":{"command_finished":0}}
{"type":"event","event":"command","id":1,"mark":"prompt_start"}
{"type":"event","event":"paused","session":1}
{"type":"event","event":"events_lagged","missed":12}
```

注意 `paused` 的会话字段叫 `session`，其余事件叫 `id`；两者都是会话 id。

`command` 的 `mark` 有四种取值：

| `mark` | 含义 |
|:---|:---|
| `"prompt_start"` | OSC 133 A，提示符开始 |
| `"command_start"` | OSC 133 B，提示符结束，用户开始输入命令 |
| `"command_executed"` | OSC 133 C，命令开始执行，之后是命令输出 |
| `{"command_finished":0}` | OSC 133 D，命令结束，值是退出码；退出码缺失或不是整数时为 `{"command_finished":null}` |

### paused 与 continue

某个连接消费太慢（core 向它推送的数据积压过多）时，core 不会拖慢其他客户端，也不会无限缓存，而是停止向这个连接推送该会话的 output 帧，并发一条 `paused` 事件。收到后客户端需要：

1. 把已经收到的数据处理完（或丢弃）。
2. 发送 `continue` 请求（第 4.6 节）。
3. 收到 `ok` 应答后，等待一个新的 snapshot 帧（终端）或 replay 帧（串口）。它代表此刻的完整状态，暂停期间错过的输出已体现在其中。收到它之前不要处理该 `sub` 的 output 帧，收到后用它替换本地状态，再继续应用后面的 output 帧。

暂停期间的输出不会补发，要找回细节可以用 `read_history`。在发 `continue` 之前，该会话的 output 帧不会再到达这个连接。

## 6. 二进制帧

会话数据通过二进制帧（WebSocket binary message）从 core 推给客户端。客户端不发送二进制帧，所有请求都用文本帧。

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+---------------------------------------------------------------+
|                    sub id (u32, big-endian)                   |
+---------------+-----------------------------------------------+
| frame type u8 |                data (到消息末尾)               |
+---------------+-----------------------------------------------+
```

| 偏移 | 长度 | 含义 |
|:---|:---|:---|
| 0 | 4 字节 | sub id，大端 u32 |
| 4 | 1 字节 | 帧类型 |
| 5 | 到消息末尾 | 数据，可以为空 |

帧类型：

| 值 | 名称 | 含义 |
|:---|:---|:---|
| 0 | output | 会话的实时输出，原始字节 |
| 1 | snapshot | 终端屏幕快照：可以直接写入终端模拟器以还原当前屏幕 |
| 2 | replay | 串口最近一段输出的回放 |

短于 5 字节的消息、帧类型不是 0 到 2 的消息都不合法，客户端应忽略。

**sub id 的含义。** 一个连接可以同时订阅多个会话，二进制帧里没有会话名，只带 `sub`。`sub` 由 `subscribe` 的结果给出，只在本连接内有意义，不同连接对同一会话拿到的 `sub` 可以不同。客户端自己维护一张 `sub` 到会话的表。

**首帧规则。** 同一连接上的消息按以下顺序到达：

1. `subscribe` 的 `ok` 应答；
2. 该 `sub` 的 snapshot 帧（终端会话）或 replay 帧（串口会话）；
3. 该 `sub` 的 output 帧。

`ok` 应答之前不会有这个 `sub` 的任何帧。暂停后发 `continue`，该 `sub` 的下一帧一定是新的 snapshot/replay 帧，之后才是比它更新的 output 帧。快照与之后的输出在 core 内部是衔接好的，不丢不重。事件消息可以穿插在这些帧之间。

**未知 sub。** 收到不认识的 `sub`（已 `unsubscribe`，或被重复 `subscribe` 替换掉的旧 `sub`）的帧，客户端应忽略。

## 7. 错误码

| `code` | 含义 | 常见原因 |
|:---|:---|:---|
| `not_found` | 会话不存在 | `session` 既不是已有 id 也不是已有名字 |
| `readonly` | 当前连接是只读的 | 只读连接发了 `create_session`、`close_session`、`write`、`resize`、`set_input` |
| `input_disabled` | 会话的输入开关已关闭 | 对关闭了输入的会话发 `write` |
| `invalid_params` | 参数不合法 | 未知 `kind`、`params` 取值越界、会话名非法、正则非法 |
| `busy` | 资源正忙 | 串口被其他程序占用，或同一个端口正在被打开 |
| `unsupported` | 该会话不支持此操作 | 对串口发 `resize` 或 `screen` |
| `io` | 底层 I/O 失败 | 打开端口、启动进程、写入失败 |
| `bad_request` | 请求格式错误 | 不是 JSON、缺字段、`type` 未知、base64 非法、`hello` 校验失败 |

`message` 是该错误的英文说明，各错误码对应的完整字符串（`<...>` 处为具体内容）：

| `code` | `message` |
|:---|:---|
| `not_found` | `session not found` |
| `readonly` | `client is readonly` |
| `input_disabled` | `session input is disabled` |
| `invalid_params` | `invalid params: <说明>`，如 `invalid params: unknown kind "ssh"` |
| `busy` | `busy: <说明>`，如 `busy: opening` |
| `unsupported` | `unsupported operation` |
| `io` | `io error: <说明>` |
| `bad_request` | `bad request: <说明>`，如 `bad request: invalid authentication`；请求解析失败时例外，见第 3 节 |

## 8. 输入

关于多个客户端同时输入：

- core 不做仲裁，也没有“当前控制者”的概念。所有可写连接的 `write` 按到达顺序交错写入会话。如果 AI 和人同时输入，字节会交织在一起，由使用者自己协调。
- 每次写入在日志里都带来源（`ai:<name>` 或 `human:<name>`），事后可以区分。
- 只读连接（`hello.readonly` 为 `true`）可以订阅、`screen`、`read_history`、`wait`、`export_log`、`list_*`，但 `create_session`、`close_session`、`write`、`resize`、`set_input` 返回 `readonly`。它适合只想观察的客户端，例如旁观面板。

输入开关（`set_input`）是会话级的：关闭后，所有连接对该会话的 `write` 都返回 `input_disabled`，包括可写连接。输出不受影响。它用于“暂时不让 AI 操作”这类场景，状态变化通过 `input_changed` 事件通知所有连接，当前值也在 `list_sessions` 的 `input_enabled` 里。

## 9. 文本编码

- 会话数据是原始字节，core 不转码、不规范化。`write` 的 `data`、`read_history` 的 `data`、二进制帧的数据都是字节序列。
- 终端和串口的字节流不保证是合法 UTF-8（可能含半个字符、二进制数据或其他编码），所以文本帧里的字节用 base64 承载。
- 客户端自己负责解码。解码时要保留跨帧的不完整多字节序列：一个 UTF-8 字符可能被拆在两个 output 帧里，应使用流式解码器。
- core 自己处理文本的地方（`screen`、`wait` 的正则匹配、`export_log` 的 `text` 格式）一律按 UTF-8 解释字节，非法字节按替换字符处理。
- JSON 文本帧本身是 UTF-8。
