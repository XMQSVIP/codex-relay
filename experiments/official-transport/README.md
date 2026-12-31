# B 方案 · 复用 Codex 官方 HTTP 与 WebSocket 网络库

所有构建都包含 B 方案，默认关闭。客户端照常连接 /v1/responses。

## 同一中转站混用两种传输

1. 在 **系统设置 → 上游传输** 查看内置核心版本。打开 **启用 B 方案（实验）**，勾选独立 OAuth 或 SIWC 账户。上游协议与 UA 设置仅对独立 Codex OAuth 账户生效。
2. 保存后无需重启。中转站按原有权限和分组调度账户，再按选中账户决定传输。未勾选的账户继续走原路径。在途请求沿用分发时的选择。取消单个勾选可切回该账户，关闭总开关并保存会全部切回并保留名单。
3. 用测试 Key 的分组限定账户，向每个账户发送简单文本请求，核对请求记录的 `upstreamTransport`。普通 Responses 请求中，独立 OAuth 账户的实验路径为 `ws` 或 `sse`，原生路径为 `native`。API Key 直连也可能记录前两种值。

设置按中转站账户 UUID 保存在 `data/accounts/official-transport.json`。升级便携包时先停服并备份，保留 `data/`、`.cache/` 和本地配置，成套替换程序与管理台。B 核心随便携包更新，托管安装升级和在线 UA 检测均不会更新 B 核心。

首次没有配置文件时可通过环境变量初始化。`BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS` 为逗号分隔的中转站账户 UUID，空值、通配符或不可解析的 UUID 列表不启用 B。`BRIDGE_OFFICIAL_TRANSPORT_MODE` 可取 `auto`、`ws` 或 `sse`。`BRIDGE_OFFICIAL_UA` 为 `auto` 或完整单行值。管理台保存后文件优先，包括关闭状态。

## SIWC 套餐账户

[使用 ChatGPT 套餐](../../docs/OAUTH-ACCOUNTS.md#使用-chatgpt-套餐siwc-实验)的账户只允许个人自托管。关闭公网访问与额外监听器，完成授权后勾选 B 并保存，不需要重新登录。普通推理、测试对话、模型目录与显式压缩无需安装或运行 app-server。B 使用 SIWC 令牌和独立连接池作用域，请求固定的公共 api.openai.com/v1，普通生成使用 HTTP/SSE 和完整历史，即使共用协议设为 ws 也不变。不会向 Codex 私有服务发送 SIWC 令牌，不切换到 A 或改用其他凭据。支持文本、图片输入和兼容的客户端工具；不提供下文的独立搜索、图像生成、云端媒体、订阅信息或额度重置。显式压缩取决于上游授权。

SIWC 不支持主动查询额度，B 不轮询用量，也不从模型目录读取额度。管理台只展示推理响应附带的窗口用量或点数。上游没有报告时，请通过 [ChatGPT 设置 → 用量](https://chatgpt.com/settings/usage) 核对套餐及应用限制。429 触发该接入的临时限流，不会将整个账户标为额度耗尽。以下独立登录和 Codex 上游行为针对传统 OAuth 账户。

## 独立账户管理

B 账户运行时无需安装 Codex 或启动 app-server。新账户在 **账户管理 → 添加账户 → 登录其他 ChatGPT 账户** 中选择 **仅创建，稍后登录**，然后到 **系统设置 → 上游传输** 勾选该账户、启用 B 并保存。回到账户详情完成浏览器或设备码登录，也可以导入凭据，最后启用接入。已有独立账户可直接切换，无需重新登录。正在登录时请先完成或取消登录再切换。

- B 自行处理浏览器授权（PKCE 和本地回调）、设备码授权、账户绑定校验和令牌续期。托管令牌在请求或后台检查时如剩余不超过 5 分钟会尝试续期。同一账户串行刷新；轮换结果不明时不重试该令牌，请重新登录或导入凭据。仅有 Access Token 的外部凭据仍需手动更新。
- 预热只更新模型目录，不启动进程、不发送模型请求。额度、重置额度、订阅与模型目录由 B 通过账户代理访问上游。管理台的能力探测和测试对话需要推理时使用 B 的 HTTP/SSE，可能产生用量。
- 从 A 切换到 B 不强停正在执行的请求；旧进程空闲后清理。已有原生工具回调无法搬迁，切换前请结束该轮对话。调度、分组权限、存储和用量统计由两个方案共用。若某个调用方必须只使用 B，请将其 Key 限定到只包含 B 账户的分组。

## 独立开发与测试

需要 Rust、Node.js 24、CMake 和 Git。下例使用代理下载 Git 依赖，可按需移除代理设置。

```sh
(
  export HTTPS_PROXY=http://127.0.0.1:7897 HTTP_PROXY=http://127.0.0.1:7897
  export CARGO_NET_GIT_FETCH_WITH_CLI=true
  node experiments/official-transport/run.mjs build && node experiments/official-transport/run.mjs test
)
```

`build` 生成 `target/debug/codex-relay`。`portable` 生成标准便携包使用的 `target/release/codex-relay`，打包器会核对内置版本。可用 `codex-relay transport-version` 查看核心版本。不要同时启动两个服务使用同一份运行数据。

要停用网络适配器，关闭管理台总开关即可。

## 上游传输

Responses 的三种下游入口使用同一套选择规则，在管理台选择上游协议。独立图片生成与编辑始终使用 HTTPS POST。

| 值 | 上游行为 |
| --- | --- |
| `auto`（默认） | 优先 WebSocket。仅当升级握手返回 404、405、426 或 501，且尚未提交模型请求时，改发一次 HTTP POST。 |
| `ws` | 仅 WebSocket，握手失败直接报错。 |
| `sse` | 仅 HTTP POST，通过 SSE 接收上游事件。 |

Codex OAuth 的 Responses 上游固定为 `chatgpt.com/backend-api/codex/responses`，使用 WSS 或 HTTPS。鉴权错误、限流、TLS 错误和超时均不会触发协议切换。提交后断线、取消、反压或终态缺失都不会自动重放。代理按账户解析，不修改中转站进程的环境变量。

- B 方案通过 HTTP 请求流式 Responses 时发送 `Accept: text/event-stream`。收到成功响应后，按[官方 Codex 的方式](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/sse/responses.rs#L632-L674)直接解析 SSE。普通生成、追加输入、降智检测、测试对话、能力探测和预测均允许响应头缺少或误标 `Content-Type`。只收到保活、普通 JSON 或 `[DONE]` 都不能算生成完成。
- 远程压缩按解码后的正文区分 SSE 和独立的 JSON 压缩结果。两者都必须返回有效的加密压缩项，才能作为成功结果使用。
- B 的 Responses 模型首响从首次提交生成请求起算。WebSocket 从握手完成、生成帧写入前开始，HTTP/SSE 从发起请求前开始，包含等待响应头的时间。生成中追加输入不会重新计时。
- 首个非空文本、拒答、推理或工具参数增量，以及首个有效图片分片，都能触发计时。没有增量时，以首次收到的有效完整内容、输出项或终态中的实际输出为准。仅创建响应、空增量、加密推理元数据、只有用量的终态均不计入。视频工具的参数增量可触发模型首响，但交付前仍要等完整调用通过转换。
- 客户端负责组织历史、决定压缩时机、执行客户端工具和回传结果。普通 HTTP 客户端要提交所需的完整历史。WebSocket 下游可在同一连接上用 `previous_response_id` 引用已缓存的上一轮响应。
- 普通 Responses 生成不设请求总时限。工具结果回传后开启新的上游请求。首次进展和正文停顿最多等待 300 秒，明确开始推理或工具调用后分别允许 1200 秒或 600 秒的静默期。只有 SSE 结束标记、缺少响应终态时立即报错。详见[直连等待与错误处理](../../docs/RESPONSES.md#直连等待与错误处理)。
- 函数参数或 custom 输入持续重复时，服务日志可能出现 `official_tool_input_repetition`。非空增量仍会刷新超时，告警不会打断生成。详见[工具输入重复告警](../../docs/TOOL-PROTOCOL.md#工具输入重复告警)。
- 普通增量生成仅在下游连接、密钥、账户及绑定、凭据、代理、UA、会话标识、请求参数、响应 ID 和完整输入输出前缀均匹配时复用。重新检查当前分组授权后发送增量输入。若复用条件不满足，使用已验证的完整历史创建新请求。若下游 ID 本身无效，沿用中转站的续聊错误处理。
- 上游 HTTP 客户端按账户、密钥、凭据、代理和 UA 隔离复用。两类池分别最多保留 32 个空闲条目，60 秒后不可复用，每 5 秒清理一次。账户停止时移除该账户的空闲条目。聊天正文沿用中转站原有连接内缓存。
- 普通 Responses HTTP POST 由官方库使用 Zstd 压缩请求体。WebSocket 只接受上游握手或 `response.metadata` 中首个有效的 `x-codex-turn-state`。该值留在当前连接，只有同一轮通过续聊校验的工具结果，或已核实为同一轮的自动压缩（`mid_turn`）可以沿用。新轮次不会沿用旧值，路由状态不会转发给下游。

## 上游 User-Agent 的自动与手动模式

适用于走 B 方案的 Responses、独立 Images、搜索、压缩和云端媒体请求。桌面端、SDK 和脚本共用管理台配置的上游 UA。B 从 UA 开头的 `名称/版本` 提取名称，写入 HTTP 请求头和 WebSocket 握手头的 `originator`，Responses 请求体与每个 WebSocket 请求帧的 `client_metadata.originator` 使用同一个名称。下游传入的 UA、来源字段和本机预热进程都不参与取值。完整 UA 变化后新请求不会复用旧连接。

### 自动（默认）

选择「自动检测桌面版」无需安装桌面客户端。启用后读取持久缓存。后台任务使用白名单中第一个仍在账户列表里的账户的代理查询 [OpenAI 桌面版公开更新源](https://persistent.oaistatic.com/codex-app-prod/appcast.xml)。只读取发布信息，不下载安装包，不携带账户令牌、Cookie、用户输入或下游 UA。选择稳定版 ARM64 的最高三段数字版本 `sparkle:shortVersionString`，填入末尾的客户端版本。开头核心版本跟随构建时锁定的官方源码；系统、架构、终端使用固定模板，在 Linux、Windows 和 macOS 上相同。以下示例的来源名称为 `Codex Desktop`，后端版本为 `0.180.0`，客户端版本为 `26.1218.51550`。两个版本都保留在 UA 里。

```text
Codex Desktop/0.180.0 (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 26.1218.51550)
```

- `data/accounts/official-transport-ua.json` 仅保存客户端版本和上次检查时间，缓存没有过期时间。重启后直接复用，升级核心后按新核心版本重新拼接 UA。
- 首次启动或距上次检查已满 24 小时，立即在后台检查一次；否则只等待剩余时间。此后每 24 小时检查一次，不依赖模型请求。停服期间错过多次检查，启动时只补一次。
- 查询最多等待 3 秒。有缓存时请求不等待刷新。检查失败继续使用上次版本，首次失败使用内置版本 `26.1218.51550`，下一次检查仍在 24 小时后。缓存写入失败时保留内存结果并输出告警。

### 手动：直接填写完整 UA

只填写值，不加 `User-Agent:` 前缀。手动模式完全跳过版本查询，去掉首尾空格后直接发送，不再拼接任何字段。限 1–1024 个可打印 ASCII 字符；空白、换行或非法值会在发送前报错。管理台会预览可识别的来源名称和版本。例如 `Example/2.0 (test)` 对应 `originator=Example`。无法识别开头的 `名称/版本` 时，输入框下方会显示黄色警告，保存后会再次提醒。仍可保存，此时 B 按填写的值发送 UA，并省略请求头和正文中的 `originator`。启用 B 时，服务启动或传输设置变更也会触发同一检查，日志只记录警告，不输出 UA 原文。重新选择自动模式并保存即可恢复。

### 单独验证在线检测

默认测试使用本地模拟更新源。下列可选检查只访问公开更新源，不发起模型请求；成功时输出实际生成的完整 UA，失败时直接报告错误，不使用备用版本。

```sh
node experiments/official-transport/run.mjs test --lib profiles::oauth::official::user_agent::tests::live_desktop_feed -- --ignored --nocapture
```

## 生效范围

- 普通 Responses 支持 HTTP JSON、SSE 和 WebSocket。客户端负责工具执行、结果回传与后续上下文。上下游都走 WebSocket 时，活动响应可使用带正确响应 ID 的 `response.interrupt`（仅 `discard_partial_items`），以匹配的上游确认为准。下游 WebSocket 支持[生成中追加输入](#生成中追加输入)。
- 仅用于官方默认地址、已选中的独立 OAuth 账户（`managed` / `external`）。支持文本、图片、音频、客户端工具及历史；增加 `web_search`、`image_generation` 声明与结果、独立 `/v1/alpha/search` 和远程压缩 `/v1/responses/compact`。托管工具由上游决定是否执行，不模拟完整 agent 循环。仅历史中有搜索时补充禁止外网访问的声明，没有其他可用工具时设为 `none`。
- 跨账户重放沿用主项目既有授权与归属判断，只排除明确可省略的旧账户加密推理，不重写密文，不丢弃必须绑定原账户的压缩结果。Ultrafast 和扩展推理强度仅在本账户当前路由的有效模型目录对同一模型明确声明时走 B。
- **B 不会转交 A。** 选中 B 后，自定义 MCP 服务器、不支持的请求头或历史、A 的原生回调等直接报错。`/v1/native` 是 app-server RPC，B 返回 `ENDPOINT_NOT_SUPPORTED`，请改用 `/v1/responses`。自动传输模式只在 B 内按协议协商，不重放已发送的模型请求。
- 未勾选的账户仍按原有方式工作。桌面凭据复用、本机配置和 API Key 直连不能勾选 B。桌面软件作为**下游客户端**不等于使用桌面凭据。B 专有的[视频、Sound、Live 接口](MEDIA.md)需显式调用。
- 复用官方端点、会话头构造、HTTP 传输和 CA 处理。WebSocket 使用官方项目锁定的 Tungstenite 库，由中转站显式选择每个账户的直连或代理路由，启用消息压缩。
- 普通 HTTP、WebSocket 首轮及增量请求、已匹配的远程压缩共用 [Responses 序列化实现](../../crates/relay/src/profiles/responses_wire.rs)。先按账户和接口筛选字段，再按锁定的官方请求类型排列参数并逐项写入输入。自定义工具选择、额外格式选项等无法无损转换的值保留筛选后的表示。媒体直接借用已校验的数据。只有已核实的上游连接可以提供上一响应 ID。SIWC 生成走 HTTP，专用压缩接口保留独立协议。
- 独立搜索先按账户和密钥隔离搜索会话，再用官方搜索类型编码能无损表示的参数。图片生成和编辑与 A 方案的独立 HTTP 回退共用官方图片类型。蒙版、流式结果和扩展参数走兼容编码，保留附件内容并过滤调用方标识。编码方式在提交前确定。

### 生成中追加输入

客户端在 `GET /v1/responses` 的同一条 WebSocket 连接上收到 `response.created` 后，可在终态前发送以下消息。将 `response_id` 换成收到的 `response.id`，命名流沿用创建时的 `stream_id`，默认流省略 `stream_id`。

```json
{"type":"response.steer","stream_id":"coding","response_id":"resp_123","input":"只修改测试，保留现有接口。"}
```

- 代码和桌面客户端遵循相同规则。需要客户端明确发送 `response.steer`。单独的 HTTP/SSE 请求无法从下游追加。客户端取消再提交、另发 `response.create` 都按各自的操作处理。
- 支持非空 user 文本、图片和音频。B 按到达顺序排队，复核当前 Key、分组、账户、模型和媒体能力。在同一次上游生成结束前收到的多条有效指令可合并提交。每轮最多追加 16 次，续发时输入历史最多 32 MiB，上游响应累计最多 64 MiB。连接队列、准入和媒体限制仍生效。
- 上游 WebSocket 且锁定模型目录标记 `use_responses_lite` 时，尝试发送 `response.interrupt`（`discard_partial_items`）。收到明确的中断终态或正常完成后，在原连接上用上一次的 `previous_response_id` 仅提交增量。其余 WebSocket 模型和上游 SSE 等正常完成后继续，SSE 按时间顺序提交完整上下文。此过程会发起新的模型请求，可能增加耗时和用量。
- 下游保留第一次的响应 ID，只收到一个最终响应。若已流出未完成的条目，`response.steer.discard_partial_items` 的 `from_output_index` 指示需要丢弃的起始位置（含）。后续事件从该位置继续。终态合并已提交的输出和各次用量，任何一次缺少用量时最终 `usage` 为 `null`，内部仍结算已知用量。下一轮可用同连接的 `previous_response_id` 续聊。若手动重建历史，应把追加输入放在前一段已完成输出之后。
- 输入校验失败返回 `error`。已入队后遇到客户端工具调用、主动停止或不可续发的终态，返回 `response.steer.failed` 并保留原终态。工具执行和结果回传仍由客户端负责。上游断线、超时或结果未知时结束本轮，不自动重放。普通追加无需客户端先发 `response.interrupt`。

### 图片、音频、视频与文件

A、B 都按内容判断是否可复用。共享校验层按完整 data URL 的 SHA-256 记录成功检查的字节数、格式和尺寸，B 另记音频的标准 MIME 与采样数。每张表最多 128 条，不保存媒体正文、原始 URL、账户凭据和授权结果。严格图片校验可以用于普通入口，反向不行。文件归属、模型能力和每次引用的容量仍独立检查。A 的 app-server 内部仍有自己的处理流程。

B 根据官方尺寸、图块预算与格式规则决定是否保留原始图片和视频帧。不需要改写的输入可以直接借用原内容。缩放结果按内容和尺寸策略仅在单次请求内复用，最多缓存 4 MiB。音频首次通过官方公开接口测量时长，重复引用已校验的音频时复用采样数，保留原始 Base64 载荷。只有原连接、账户、Key、参数、响应 ID 和完整历史都匹配的 WebSocket 续聊才能跳过已发送的前缀，音频预算和扩容峰值仍累积。新连接和 SSE 仍准备完整历史，不跨请求保存缩放结果。这里的限制只针对预处理缓存，不改变临时文件和续聊本身的生命周期。

- 图片及视频帧通过锁定版本的 `codex-utils-image` 缩放、编码。图片能力保存在 original_models.rs 中，随官方库同步更新。与 `core/src/image_preparation.rs` 和 `core/src/client_common.rs` 相同，先按统一预算使用 `original` 尺寸限制，再为标记 `use_responses_lite` 的模型移除发送副本中的 `detail`。其他启用统一预算的模型发送 `detail: original`。目录未匹配时仍默认按 `high` 预处理，显式 `original` 保留，`low` 会报错。不改变续聊匹配历史。这里只对齐图片字段，不切换传输协议。
- 音频通过 `codex-utils-audio` 规范化格式并测量时长。支持 WAV、MP3、M4A、WebM、Ogg，单段最多 20 分钟，无法测量时按 20 分钟计。按 24 kHz 单声道 PCM16 估算，整段历史最多 64 MiB，超限报错，不自行删除录音。账户、路由和模型最近一小时的有效目录未声明 `audio` 时直接报错，请刷新 B 的模型目录或选择支持音频的模型。
- 图片和工具音频保持内嵌，未命中复用条件时用官方默认的 `InlineAttachmentStore` 处理。当前锁定版本未提供可单独使用的远程附件存储实现。常规 Responses 不创建云端文件 ID，不接管客户端的会话管理。
- [临时文件](../../docs/RESPONSES.md#临时媒体文件)在选路前展开。所有构建都支持通过 `/v1/files` 上传 PDF、DOCX 和 XLSX。中转站在独立子进程中提取文本，按 `input_file` 引用并展开为 `input_text`。这是中转站提供的转换，A 和 B 账户都可使用。文件名与本地文件 ID 不会自动随内容发送。扫描件可通过[客户端示例](../../examples/media_client.py)转成图片。
- 默认视频保留在客户端。`video_read`（`execution=client`）通过普通函数工具实现。中转站校验视频 ID 和片段参数后返回视频调用，客户端负责回传元数据、画面和音轨。函数名冲突时 B 拒绝请求。此路径不发送原视频文件。如需上传原视频，客户端必须显式使用[独立云端接口](MEDIA.md)。

#### 桌面端附件核对

运行 `python3 scripts/inspect_desktop_attachments.py`，只读检查本机 ChatGPT.app。其他安装位置可在命令后追加 `app.asar` 的路径。脚本输出桌面版本和 `app-server-host*.js` 内的字节偏移，不执行归档内脚本，不读取用户会话。升级后若出现 `REVIEW`，先复核调用处。静态匹配不能证明某次请求执行了对应分支。

- 桌面端在本地文件分支构造文件引用和独立的用户要求，远端执行主机可先暂存文件。中转站不共享调用者的文件系统，因此 [A、B 共用的文档上下文](../../crates/relay/src/attachments/desktop.rs) 只对中转文件 ID 展开带编号的引用文本。这里没有赋予模型任意文件读取权限。
- 桌面端还有已上传文件的 `sediment://` 引用分支，涉及账户和授权范围。锁定源码的 `thread/attachment/add` 管理线程关联数据，不能当作云端文件上传接口。中转文件 ID 不会转换成该类指针。
- 桌面端可将 PDF 批注截图作为带页码说明的图片传入。文档搜索进程能读取 PDF 和 Office 文件，不足以说明普通聊天上传时一定会提取全文。未在检查的输入构造路径发现整份扫描件自动 OCR 或原视频直传。[按页渲染](../../docs/RESPONSES.md#pdfword-和-excel)、本地文档提取、视频抽帧均为兼容处理。
- [独立生图与编辑](../../docs/IMAGES.md)优先使用锁定版本的 `ImageGenerationRequest` / `ImageEditRequest`。蒙版、流式输出等官方类型无法表达的参数经 B 传输保留在 Images 请求体中，实际支持取决于上游。Responses 可回传已完成的 `image_generation_call` 历史。B 也能发送新的生图工具声明，沿用通用入口的参数筛选；需要精确控制质量、尺寸或蒙版时使用独立 Images 接口。

## 桌面请求兼容与隐私边界

以下对照适用于 B 方案的独立 Codex OAuth 账户。通过中转站接入时，客户端仍负责工具执行和历史组织。桌面客户端与中转站各自建立连接。

| 项目 | 桌面直连 | 经 B 方案请求 |
| --- | --- | --- |
| 账户和连接 | 桌面后端使用自身的账户和网络配置 | 上游收到所选账户的认证，请求从服务端或账户代理发出。上下游协议独立选择 |
| 会话与续聊 | 桌面后端持有对话状态 | 中转站隔离不同接入密钥和账户的会话。只有通过授权和完整前缀校验才能复用上游响应 ID |
| 工具与历史 | 官方客户端根据当前会话构造工具目录和输入 | B 校验合并后的目录与选择范围。符合下述条件的 Lite 请求保留历史中的分批工具声明和强度变更 |
| 上下文压缩 | 官方客户端管理上下文窗口 | 客户端决定何时请求压缩，B 校验是否可以发送增量，否则提交完整压缩输入 |

- 支持 `agent_message` 历史。HTTP、WebSocket 和兼容的显式压缩保留作者、接收者及有序的文本和加密内容。该条目只提供历史上下文，不在中转站启动代理。SIWC 的普通生成仍不接受此类型。
- B 按顺序校验 `additional_tools`、`namespace` 成员和 `tool_search_output`。对锁定目录中的 Lite 模型，`tool_choice=auto` 且历史中有客户端工具声明时，按原位置发送这些声明。顶层初始目录只在完整输入中补一次，首批相同则省去重复项。工具选择受限、顶层工具延迟加载、含托管工具或搜索回放等情形沿用合并目录，防止改变可调用范围。工具仍由客户端执行。
- 在支持推理强度更新的 Lite 模型上，显式 `all_turns`、标准初始强度及有效的标准更新可以按原顺序发送。连续更新只保留最后一项。其他情况发送解析后的当前值。Lite 缺省使用 `parallel_tool_calls=false` 和 `reasoning.context=all_turns`，保留调用方明确的并行开关与当前轮范围。
- 生成和兼容的显式压缩保留协议支持的 `encrypted_content`，函数调用的 `encrypted_function_args` 必须是非空字符串组成的数组。可通过 `include` 显式请求 `output.encrypted_content`，是否返回由上游决定。只处理这些字段的类型和归属，不解密其内容。
- 顶层和历史均未指定强度时，生成和显式压缩先查当前账户、路由和版本一小时内的有效模型目录。数字和扩展默认值必须列在支持列表中。无有效默认值或显式指定 `none` 时使用 `low`。普通生成遇到非 `null` 的 `max_output_tokens` 或非空的 `context_management` 会在发送前返回 `INVALID_INPUT`。详见[参数约定](../../docs/RESPONSES.md#原生账户的参数与工具适配)。
- 普通 Responses 仅在构造 B 的 HTTP 请求和 WebSocket 帧时筛选字段。下游会话、安装、窗口和设备标识、`client_metadata`、`metadata`、`prompt_cache_key`、条目 `id`、来源标记和消息注释不复制给上游。上游使用所选账户的认证和中转站生成的会话头。原始历史仍用于本地续聊校验，不能因为移除了标识就放宽连接复用条件。
- 工具声明、环境、动作、安全检查和执行结果等协议对象也过滤已知的调用方字段。显式压缩遇到不能按普通生成编码的历史时，仍清理这些字段并保留不透明数据。旧版本地终端调用只有条目 ID 用于关联时会保留该 ID。详见[出站字段处理](../../crates/relay/src/profiles/outbound/responses.rs)。
- **正文仍可能包含个人信息。** 消息、开发者指令、工具说明与参数定义、`call_id`、调用参数、执行结果、命令的执行用户和环境变量都可能包含路径、用户名或密钥。过滤不会改写这些业务数据，也不保证上游无法识别接入方式。API Key 直连的转发范围见 [Responses 接入](../../docs/RESPONSES.md)。

### B 方案的标识生命周期

B 使用锁定版本的官方协议类型，但不运行完整的会话管理器。下面的安装边界、映射有效期和清理规则是中转站自己的策略，不是桌面端的全部行为。

- **安装**：官方[按 Codex 主目录保存 UUIDv4](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/runtime-agent-instance/src/installation_id.rs)。B 把每个独立账户目录视为一个安装，首次使用时原子创建 `data/accounts/<账户 UUID>/official-transport-installation-id`。保留账户目录即可跨重启、升级复用；文件损坏会报错，不会悄悄换号。不会读取用户桌面端的标识，也不额外生成 `device_id`。同一账户的不同下游 Key 共享该安装标识，但不共享线程映射。
- **会话与线程**：下游显式会话和线程标识只以摘要参与本地查找。根线程的 `thread_id` 与 `session_id` 相同；同一会话里显式指定的其他线程共享会话、各有线程 ID。B 用自己的会话 ID 生成 `prompt_cache_key`。裸缓存键不能指定线程，无法确认身份的独立请求不合并。匿名 WebSocket 续聊只能在连接、权限、响应 ID 和完整历史等校验通过后沿用上轮标识。
- **流式增量压缩**。开启原生缓存优化，独立 OAuth 的上游模式为 `auto` 或 `ws` 时，最后一项为 `compaction_trigger` 的流式 Responses 请求可以使用原连接。要求缓存键与独立会话身份一致，密钥、分组、账户路由、当前窗口、生成选项和完整输入输出历史必须与唯一空闲连接一致。若提供了上轮响应 ID，还须与该连接的终态 ID 相符。中转站复核授权后发送上游自己的 `previous_response_id`，输入只含触发项。提交后不改发 HTTP，压缩结束即释放连接。
- 下游为 WebSocket 时只查找同一连接的记录。普通 HTTP/SSE 来访者需提交完整历史，匹配只用于压缩。该用途在既有 32 个槽位中按路由、分组、会话窗口和选项保留最近一次完成的上游连接，最多 60 秒，不挤占已有下游 WebSocket 的续聊槽位。匹配失败、连接失效、因账户位置改写历史或插入时间消息、仅用元数据标记压缩、使用 `/responses/compact` 或上游模式为 `sse` 时，仍按原有方式提交一次 HTTP 压缩。
- **显式压缩**：压缩按当前路由、安装和逻辑线程查找会话及窗口，不提前推进窗口。映射已过期、身份冲突、窗口提示不一致或省略跨账户推理时不沿用该映射。兼容的压缩输入与生成使用同一套工具、推理设置和历史序列化。成功发送压缩终态后，当前窗口只暂存一份新摘要的指纹，不保存正文。下一次生成采用同一分组、模型和线程刚收到的摘要时，即使客户端没有窗口提示也能换窗。未采用、失败、重复或过期的结果不触发额外换窗。
- **窗口与轮次**：`x-codex-window-id` 表示上下文窗口，格式为「线程 ID:本地序号」，不是桌面窗口或设备号。序号从 0 开始。按顺序比较前后都有的 `window_id` / `x-codex-window-id`、`context_window_id`、非负 32 位整数 `window_number`。只把提示用于比较，不照搬客户端编号。第一次见到一种提示本身不换窗。确认提示改变或采用刚返回的摘要时，本地序号只增加一次，并生成新的 `context_window_id`。同线程连续请求的明确轮次提示相同时沿用轮次；未提供时通常开启新轮次，已验证的 WebSocket 纯工具回调除外。握手的轮次不会传给后续各帧。参见官方[会话实现](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/session/mod.rs)和[请求元数据](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/responses_metadata.rs)。
- **隔离与清理**：线程映射按账户、Key、认证绑定与凭据、代理、UA 和安装标识隔离。只在内存中保留最多 1024 条，空闲 30 分钟过期；账户停止或中转站重启后重新建立。映射不授予权限、不恢复聊天记录，也不会替客户端管理上下文。

### 本地传输测量和缓存统计

在仓库根目录运行回环测量。它用独立的本地 WebSocket 模拟上游，按 1、8、32、48 条下游连接分别执行十轮冷启动和续聊。每轮都校验连接池复用数量。`setup_p50_us` 统计请求准备到建连或取用连接的中位耗时，`first_delta_p50_us` 和 `first_delta_p95_us` 从同一起点计算到首个文本增量，单位均为微秒。包含本机证书配置加载，不含 TLS 握手、真实网络或模型计算。

```sh
node scripts/cargo-with-memory.mjs test --locked --lib profiles::oauth::official::pool::latency:: -- --ignored --nocapture
```

在实际运行目录以只读方式查询[缓存统计](cache-report.sql)。以下路径以项目根目录启动服务为例。

```sh
sqlite3 -readonly -header -column data/accounts/operations/operations.sqlite3 < experiments/official-transport/cache-report.sql
```

按上游协议和响应模型汇总成功完成的 B 方案普通生成。SSE 记录可能包含 SIWC。缺少缓存计数、输入为零或计数异常的请求计入 `excluded`，不计入两个百分比。`cached_token_pct` 是已报告的缓存输入 token 总数占相应输入 token 总数的比例，`requests_with_cache_pct` 是有缓存命中的请求占有效样本的比例。无有效样本时百分比留空。连接复用并不保证模型缓存命中。

### 兼容性回归

在项目根目录执行 `node experiments/official-transport/run.mjs test`，与 `pnpm upgrade:codex` 在候选版本验证阶段共用[兼容性测试范围](compatibility.mjs)。测试使用合成输入和本地模拟上游，按官方类型对照 HTTP、WebSocket 首轮和带上一响应 ID 的增量帧，覆盖工具目录、隐私字段、搜索、图片编辑、账户维护、压缩续聊、媒体、断线不重放和用量合并。单独运行测试不会升级依赖。

安装桌面客户端后，可按[原生请求回归](../../docs/DEVELOPMENT-CHECKS.md)运行 `scripts/test_native_cache_audit.py --compare-requests`，并按需运行压缩前缀对照。可选环境变量 `BRIDGE_TEST_DESKTOP_FIXTURES` 指向由隔离的桌面内置后端生成的合成 `http.json`、`ws.json` 目录，覆盖同一回环测试的输入。当前样本约定为 `test-input-24688`，3 个命名空间、11 个工具，测试中只替换模型名及流式选项。不要使用真实会话或登录数据。官方工具目录变化时先检查新目录，再调整 `crates/relay/src/profiles/oauth/official/tests_desktop.rs` 的断言。

## 本机 TLS 对比

本机有 Codex CLI 时，可在项目根目录执行以下命令。末尾可传入 Codex 可执行文件路径，默认从 PATH 查找。

```sh
node experiments/official-transport/compare-tls.mjs
```

脚本使用回环地址、临时证书、隔离的 Codex 主目录和合成凭据。通过请求路径、HTTP 方法和升级头区分官方进程启动时的其他连接。只比较 ClientHello 版本、密码套件列表、扩展编号集合和选定扩展值，不比较随机数、临时密钥或扩展顺序。两端均使用测试 CA，macOS 下自定义 CA 会影响 HTTP 的 TLS 后端。结果只适用于该测试环境，无法证明线上 TLS、请求头、身份或桌面端行为完全相同。

## 维护

普通构建和发行构建共用根目录 `Cargo.lock`。Cargo 按 [工作区配置](../../Cargo.toml) 中的提交号直接拉取 [OpenAI Codex](https://github.com/openai/codex)。根目录的 `[patch.crates-io]` 指定 OpenAI 使用的两个 WebSocket 依赖仓库和提交，Cargo 只切换依赖来源，不改写源码。普通打包不查询新版本。

### 升级官方依赖

在项目根目录执行 `pnpm upgrade:codex`，或直接运行 `node experiments/official-transport/upgrade.mjs`。默认选择 GitHub 最新正式版。要验证特定版本，可指定版本号，例如 `pnpm upgrade:codex 0.180.0`。升级时需要 Git、curl、Rust 工具链和 Node.js 24，并能访问 GitHub、GitHub API、raw.githubusercontent.com 和 Cargo 依赖源。

升级脚本解析官方标签对应的提交，在临时目录中生成候选依赖锁和图片能力列表，经内存检查入口编译库和二进制测试目标，并运行传输、登录、准入、文档和媒体回归。验证通过后才更新 `Cargo.toml`、`Cargo.lock`、`experiments/official-transport/upstream.json` 和 `crates/relay/src/profiles/oauth/official/original_models.rs`。下载或验证失败时保留当前版本，写入出错时回滚。可用 `pnpm test:codex-upgrade` 离线检查这些行为。

升级不会替换正在运行的服务或现有 ZIP。完成后用原有便携版打包入口构建并做启动验证。若官方接口有变化，在中转站适配层调整后再升级。

### 代码与回归

- 交互授权位于 crates/relay/src/profiles/login/official.rs。下列传输模块路径相对于 crates/relay/src/profiles/oauth/official/。
- `mod.rs` 负责路由、凭据校验和事件处理，`identity.rs` 负责账户安装标识和线程映射，`protocol.rs` 负责请求编码，`wire.rs` 负责出站字段和历史投影，`websocket.rs` 负责握手和连接复用检查，dial.rs 负责代理隧道、TLS 和连接参数，`steer.rs` 负责活动轮次、追加队列、上下游事件及用量合并，`pool.rs` 负责复用与清理。调整准入时同步检查主项目 `profiles/oauth.rs` 中的 `read_route_with_config` 及其认证标识格式。
- 文档解析位于 crates/relay/src/documents.rs。运行 `node experiments/official-transport/run.mjs build --bin codex-relay` 后，可用 `python3 experiments/official-transport/test_documents.py target/debug/codex-relay` 检查解析子进程。合成文件需要 `reportlab`、`python-docx`、`openpyxl`，部署时不需要 Python。
- `tests.rs`、`tests_accounts.rs`、`tests_steer.rs` 和 `tests_features.rs` 使用临时账户、合成凭据与回环模拟上游，无需真实模型请求。默认 `test` 运行官方传输模块、文档、附件和媒体校验测试。可用以下命令回归未启用实验的入口。

```sh
node experiments/official-transport/run.mjs test --test client_api --test responses_api --test responses_tools --test responses_websocket
```
