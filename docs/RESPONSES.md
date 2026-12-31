# Responses HTTP 与 WebSocket 接口

客户端可使用 OpenAI SDK，设置 Base URL 为管理页面提供的 `http(s)://主机:端口/v1`，API Key 使用调用方密钥。

Codex 桌面与普通 API 客户端共用这个 Base URL 和密钥。SDK/curl 调用方无需安装 Codex；使用原生账户时中转站服务器需要官方原版 app-server，API Key 账户则直接连接所配置的上游。[桌面配置、协议映射、压缩和验证边界](RESPONSES-COMPATIBILITY.md)；[JavaScript 示例](../examples/responses_client.mjs)。

请求有两条执行路径：**原生账户适配**（ChatGPT/OAuth 等账户，默认通过 app-server）和 **API Key 直连**（中转站直接请求账户配置的上游）。API Key 账户在原生参数校验前分流，不经过原生工具转换和可选参数过滤；两条路径仍执行鉴权、路由绑定、并发和大小限制。调用方密钥是中转站的接入凭据，不等于上游 API Key 账户；使用调用方密钥发请求并不能决定走哪条路径。

已选中的独立 OAuth 账户和 [SIWC 账户](../experiments/official-transport/README.md#siwc-套餐账户)可使用 [B 方案](../experiments/official-transport/README.md#生效范围)。B [独立管理登录、续期与模型目录](../experiments/official-transport/README.md#独立账户管理)，不依赖 app-server。B 不支持的请求直接报错，不会改走 A，也不提供 `/v1/native`。下文的原生线程与工具执行细节描述 A 方案。下文 B 的扩展能力仅针对传统 Codex OAuth；SIWC 使用公共 API 的 HTTP/SSE。B 直接发送普通 Responses、托管搜索和生图声明，支持独立搜索与远程压缩，不启动完整 agent。主动中断需要上游 WebSocket 支持并确认。B 支持在下游 WebSocket [生成中追加输入](../experiments/official-transport/README.md#生成中追加输入)，可以在上游使用 SSE 时排队续发。原视频上传、Sound 和 Live 必须[显式调用独立接口](../experiments/official-transport/MEDIA.md)。

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:4317/v1", api_key="<调用方密钥>")
response = client.responses.create(model="<模型名>", input="你好", store=False)
print(response.output_text)

with client.responses.stream(model="<模型名>", input="写一段介绍", store=False) as stream:
    for event in stream:
        if event.type == "response.output_text.delta":
            print(event.delta, end="", flush=True)
```

## 请求与输出

管理员可配置[模型映射](CLIENT-ACCESS.md#模型映射)。两条执行路径均在选路前将客户端指定的模型 ID 替换为匹配的目标 ID，响应中的模型名不会反向改写。如果目标只支持文字和图片，原请求模型即使支持音频也无法通过这条映射接收音频。请用当前密钥查询 `/v1/models` 的 `input_modalities`。客户端内置模型目录可能仍显示原模型的能力。密钥或分组未授权目标模型时，源模型也不会出现在这把密钥的列表中。

| 接口 | 原生账户适配 | API Key 直连 |
| --- | --- | --- |
| `POST /v1/responses` | 省略 `stream` 或传 null 返回完整 JSON，`stream=true` 返回 SSE | 请求交给上游处理；HTTP/SSE 返回上游内容，WS 优先模式按调用方的 stream 设置转换为 SSE 或完整 JSON |
| `GET /v1/responses` | WebSocket：支持 response.create、预热、连接内 ID 续接、多流、文本、图片、音频 steer 和 interrupt | WebSocket：桥接 response.create 和输出事件；ID 续接依赖上游及响应绑定，预热依赖上游 WS；steer/interrupt 尚未接入上游控制 |
| `POST /v1/responses/compact` | 原生账户认证后，以 HTTP 请求远程压缩，原样返回真实压缩条目；正文不落盘 | 通过 HTTP 转发到选中账户的上游 compact 接口 |
| `POST /v1/alpha/search` | 兼容请求优先执行官方 web.run 工具会话；其余请求在发送前选择直连 | 使用上游 API Key 经 HTTP 转发；保留搜索引用与结果 |
| `GET /v1/responses/{id}`、`DELETE /v1/responses/{id}` | 不保存响应正文，返回 404 | 存在有效的直连响应绑定时转发到原账户的上游；结果由上游决定，不保证可查询或删除 |
| `GET /v1/models` | 读取账户模型提示列表 | 尝试刷新 API Key 上游目录并参与模型提示列表；上游不提供目录时仍可指定模型请求 |

### API Key 直连行为

直连路径保留 `context_management`、`include`、`parallel_tool_calls`、`prompt_cache_key`、`max_output_tokens`、`client_metadata` 和工具定义等字段，不应用下文的原生忽略或 custom 函数转换规则。参数是否被接受以及具体效果由上游决定；调用方 Key 的明确策略仍可能覆盖参数，例如开启快速模式时将 `service_tier` 设为 `fast`。保留字段语义不代表 HTTP 字节级透传：入口会解压和重新序列化 JSON，认证使用选中账户的上游密钥，浏览器 Cookie 不转发。

直连会过滤常见的客户端 IP 请求头，包括 `Forwarded`、`X-Forwarded-*`、`X-Real-IP`、`X-Client-IP`、`X-Original-Forwarded-For`、`True-Client-IP`、`CF-Connecting-IP`、`CF-Connecting-IPv6`、`Fastly-Client-IP` 和 `X-Envoy-External-Address`。普通 HTTP 请求仍可传递客户端的 `User-Agent` 和供应商扩展头。自定义字段及正文中的地址和身份信息仍可能发给上游。

默认 HTTP/SSE；WS 优先模式只用于 Responses 生成，`background=true` 使用 HTTP。WS 请求会去除传输控制字段 stream/background 并封装为 response.create；下游 WebSocket 的 type/stream_id/event_id 由桥接层处理。上游明确不支持 WS 握手时可在发送生成请求前回退 HTTP，认证失败、限流或发送后断线不会自动重放。独立 compact 和响应查询/删除始终使用 HTTP。

上游 WebSocket 的一条 JSON 文本消息或 UTF-8 JSON 二进制消息对应一个 SSE 事件。多行 JSON 转换为单行事件，兼容开头的 UTF-8 BOM。上游 HTTP 未给出 Content-Type 时，可从开头 512 字节识别 SSE。JSON 中缺少 `type` 时使用 SSE 的 `event` 名称。中转请求 identity 编码，收到额外的 gzip 压缩时会流式解压，解压结果上限为 64 MiB。

API Key 账户选择「WS 优先」时，空闲的上游 WebSocket 由独立读取任务处理心跳、关闭和尾帧。上游断开或空闲满 1 小时会释放连接及其关联的响应 ID。缓存最多保存 4,096 个 ID、64 个独立连接，按每条连接的读取缓冲和最大发送帧估算 32 MiB 预算。同一连接上的多个 ID 共用一份预算。超限时先移除最久未用的连接，单条超大请求可独占缓存。淘汰不打断在途请求。上游连接失效后，客户端应提交完整历史开始新会话。

复用上游 WebSocket 时，中转在提交前清理已到达的尾帧。提交后按本连接最近 32 个已结束的响应 ID 过滤迟到事件，避免上一轮结果被再次交付或结算。同轮出现互相冲突的响应 ID 时，中转报错并停用该连接，不自动重发请求。

后台任务返回 `queued` 或 `in_progress` 时只确认已受理。客户端后续查询终态时，服务在原 Key、分组、账户、路由、模型和响应 ID 范围内补记一次结果，见[统计口径与持久化](OPERATIONS.md#统计口径与持久化)。

DeepSeek 官方 Responses 可用 API Key 直连账户，基础 URL 填 `https://api.deepseek.com`，传输选 HTTP/SSE。客户端使用 Relay 的 `/v1/responses`，Relay 转发到官方 `/responses`。固定 `instructions` 和上游 `usage.input_tokens_details.cached_tokens` 保留；DeepSeek 的自动缓存由上游管理，续聊时由客户端发送所需上下文。DeepSeek Chat Completions 客户端直接使用供应商的 `/chat/completions`。本地合成回归入口为 `node scripts/cargo-with-memory.mjs test --locked --test api_key_upstreams deepseek_responses_http`。见 [DeepSeek Responses](https://api-docs.deepseek.com/guides/responses_api/)。

API Key 直连将上游 SSE 转给 WebSocket 客户端时，收到完成、未完成、失败、取消或错误事件即结束当前轮次并释放并发槽。同一 `stream_id` 的下一条请求无需等待上游关闭连接。HTTP 流式客户端仍接收上游原始事件，首个终态后最多再等 5 秒接收尾部事件，收到 `[DONE]` 或连接结束时提前收尾。中转以首个终态确定模型结果、用量和账户健康，终态之后出现矛盾的事件、断流或等待尾部超时只记告警。客户端也应按首个终态结束这一轮。上游错误事件缺少 HTTP 错误状态码时，WebSocket 桥接优先使用上游 HTTP 错误状态，缺失时使用 502。如果上游返回 HTTP 错误且 SSE 结束时没有终态，桥接会向对应的 `stream_id` 补发一条带 HTTP 状态码的错误事件。

下游 WebSocket 收到上游 HTTP JSON 时，按实际状态输出完成、失败或未完成事件。只有显式请求 `background=true` 时才接受排队或处理中的单份 JSON。前台请求只收到这类 JSON、JSON 无效或缺少响应状态时返回 `UPSTREAM_INVALID_RESPONSE`。流式响应中的中间状态仍可正常转发。上游取消返回取消错误。HTTP 转发保留上游原始 JSON 正文，协议错误仍记为失败，不记为模型成功，也不自动重放。

`store` 按请求交给上游，不会强制改为 false；中转站保存响应归属和加密条目绑定，不保存完整响应正文，上游是否保存由其自身策略决定。`previous_response_id` 续接必须满足响应绑定及上游可用性；上游 WS 连接丢失后，不能只靠持久化的响应 ID 恢复，应完整回放历史并开始新链。查询/删除缺少有效绑定时返回 404，跨 Key、模型或账户配置变更不能绕过绑定校验。

如果上游 ID 不适合本地存储、已被其他模型或路由占用，或写入本地绑定失败，中转仍会交付当前有权访问的结果，保留已有绑定。未成功绑定的结果不能依赖响应 ID 续聊，建议发送完整历史并开始新链。当前密钥失效、路由未授权或加密历史归属冲突时，仍按权限及归属规则拒绝。

完整普通文字历史中的消息 ID 不构成账户硬绑定，可以正常重新选路；原生账户仍使用已有软亲和优化。加密条目在当前 Key、分组及模型下没有有效绑定时，按新请求正常选路；上游接受后记录加密输入及输出的绑定。原账户暂停、额度阻塞、限流冷却或临时隔离时，可重新调度完整历史。显式压缩还可处理来自多个已授权账户的完整历史，详见[保存、容量与生命周期](#保存容量与生命周期)。上游响应 ID 和仅 ID 引用仍固定原账户，账户或路由冲突继续拒绝。完整历史回放不会恢复其他作用域的线程、连接或工具回调，请求发出后也不会自动切换账户重放。

下游 WebSocket 支持分流排队和生成事件桥接，但不是完整的上游控制帧代理。API Key 路径的 `response.steer` / `response.interrupt` 尚未转发到上游；不能套用原生账户的在途中断保证。`generate=false` 需要 WS 优先模式和可用的上游 WebSocket，否则明确拒绝，不转成普通生成请求。

原生 WebSocket 预热只准备连接内历史与默认参数，不占用模型并发额度、不排队，也不创建推理记录。混合分组有可用原生路由时优先本地预热并绑定该路由；已有响应链的路由绑定仍优先，后续生成时重新验证账户及授权。只有 API Key 路由可用时继续使用上游预热规则。

### 直连等待与错误处理

B 方案和 API Key 直连的普通 Responses 生成**不设请求总时长上限**。只要持续收到有效进展，单次请求可以超过 30 分钟。客户端在下一次请求中回传工具结果，没有 A 方案的原生回执。客户端执行工具的时间不计入下一次请求。

发送请求、等待响应头与首个有效事件共用 300 秒。普通 JSON 只有收到包含非空白字符的正文分块才会重新计时。如果上游一直等到生成结束才返回正文，中转站无法感知其内部推理，仍会在首次等待满 300 秒后超时。SSE 和 WebSocket 按上游明确给出的活动分阶段计时。

| 最近的有效进展 | 再次出现进展前的等待期限 |
| --- | --- |
| 首次创建响应、输出正文或工具调用项已完成 | 300 秒 |
| 推理项、推理增量或带非空正文的助手中间消息 | 1200 秒 |
| 开始生成工具调用、工具参数增量或生图分片 | 600 秒 |

有效增量会重新计时。心跳、注释、元数据、空增量、重复的进行中状态或同一输出序号的重复开始和结束事件不会续期。握手和下游写入仍有各自的超时。超时会释放请求占用，不自动重发已提交的请求。显式压缩、独立 Images 接口和 `/v1/native` 等操作仍使用各自的时限。

B 方案会对持续重复的函数参数和自定义工具输入记录 `official_tool_input_repetition` 告警。**告警只用于排查**，不改变事件转发、超时、用量或重试行为。即使内容重复，非空增量仍会续期。判断条件和日志字段见[工具输入重复告警](TOOL-PROTOCOL.md#工具输入重复告警)。

SSE 的 `data: [DONE]` 只表示事件流结束。没有收到 Responses 终态时按协议失败处理，无需等待对方断开。API Key 前台 HTTP 流若已收到响应 ID，且在完整事件之间超时或意外断开，中转站会沿用该 ID 补发 `response.failed`。不在半条事件或 `[DONE]` 后拼接新事件，这些情况下直接报告传输错误。部分生成的工具参数不能作为完整调用交付执行。

B 方案在丢弃上游诊断前读取结构化错误。普通 HTTP 错误仅解析不超过 16 KiB 的诊断 JSON。下表列出非流式 HTTP 的返回值，已开始的 SSE 使用失败事件传递错误。带有匹配响应 ID 和有效用量的 `response.failed` 会保留已确认用量，追加请求的用量与已完成的前序轮次合并结算。

| 上游信息 | 交付与调度 |
| --- | --- |
| `context_length_exceeded` | 返回 400 和对应错误码，调用方可缩短历史或压缩上下文 |
| 账户额度耗尽，`error.type` 为 `usage_limit_reached` 或 `insufficient_quota`，或错误码为 `insufficient_quota`、`credit_balance_exhausted`、`organization_usage_limit_exceeded` | 返回 429 和 `insufficient_quota`。ChatGPT 账户暂停接单并安排额度补查。SIWC 按应用限额处理，不推断订阅重置时间 |
| 额度错误明确带有非 `codex` 的 `x-codex-active-limit`，或报告密钥、项目、组织等专项消费上限 | 专项限制优先。返回 429 和 `rate_limit_exceeded`，记录 `UPSTREAM_SCOPED_QUOTA_EXHAUSTED`，不触发整户降并发或额度阻塞 |
| 普通 429、`slow_down`、`rate_limit_exceeded` | 当前账户限流，使用有效的 `Retry-After`，缺失时按原有策略退避 |
| `server_is_overloaded`、`policy_capacity_unavailable` | 返回 503 并区分错误码，保留有效等待提示，不按账户限流降并发 |

等待提示支持整数秒和 HTTP 日期。事件内优先使用错误对象中的 `headers`，其次查看事件顶层。记录和交付不转发原始诊断或任意上游头。API Key 的直连响应沿用上游透传规则，内部按结构化错误结算。中转站按收到提示时的截止时间计算剩余等待，账户冷却最多 1 小时，不会缩短已有的更长冷却窗口。

### WebSocket 失效和原生排队

B 方案的上游 WebSocket 空闲满 60 秒或自握手成功起达到 60 分钟时停止复用。活跃生成不因连接达到寿命而中断。重新借出连接、归还连接和生成新的响应 ID 均不重置连接年龄。收到 `websocket_connection_limit_reached` 或 `previous_response_not_found` 后丢弃相应连接，即使错误封装里带有 429，也不会触发账户限流冷却。请求记录分别显示 `UPSTREAM_WS_EXPIRED` 和 `UPSTREAM_PREVIOUS_RESPONSE_NOT_FOUND`。

已提交的请求不会自动重发。客户端发起下一次请求时，B 方案可用完整历史或已在当前客户端连接内核实的完整历史重新建链，仍需通过原有账户、Key、模型和上下文检查。API Key 直连保留上游响应格式。失效连接上的旧响应 ID 无法继续使用时，请在下一次请求中移除 `previous_response_id` 并提供完整历史。无需新建桌面对话。

中转站准入前的等待队列满会返回 `QUEUE_FULL`。原生程序明确拒绝入队时记录 `RPC_QUEUE_FULL`，非流式 HTTP 返回 503。统计中的“队列满拒绝”合计两者，前者计入拒绝，后者计入失败。超时、断线或其他 RPC 拒绝不会被当作原生队列满。

### 原生账户的参数与工具适配

以下参数映射、输入类型及工具适配限制仅适用于原生账户。

支持 `model`、文本 `input`、`instructions`、`stream`、`store`、`previous_response_id`、`metadata`、函数及客户端操作 `tools`、`tool_choice=auto/none/required` 和指定工具、`reasoning.effort/summary`、`text.format=text/json_object/json_schema`、`text.verbosity`、`service_tier`。顶层 `instructions` 映射到 `developerInstructions`，`baseInstructions` 设为空。调用方固定提示在模型输入的初始 `developer` 上下文出现一次，历史 `system` 消息转为 `developer` 并保留其历史位置。原生仍会按策略加入权限、环境和工具上下文，详见兼容说明。

`/v1/responses`（HTTP、SSE、WebSocket）优先使用显式的 `reasoning.effort`。强度缺省、为 `null` 或指定 `reasoning.context="all_turns"` 时，优先读取可用历史中最后一条 `configuration_update`。显式 `none` 仍转换为 `low`，`disabled` 保持原样。

若顶层与历史都没有指定强度，B 方案独立 Codex OAuth 的生成和显式压缩使用当前账户、路由和版本一小时内的有效模型目录默认值。缺少可靠默认值时回退 `low`。A 方案、SIWC 和 API Key 直连生成仍默认 `low`。A 方案显式压缩唯一匹配原生线程时，可以继承该线程上一轮的标准强度。API Key 的压缩端点沿用上游语义。

SDK 调用 `responses.create(...)` 时可省略 `stream`，默认读取完整 JSON；需要流式响应时显式传 `stream=True`，或使用 `responses.stream(...)`。流式开关不改变 `reasoning.effort`；`high` 仍原样传给原生后端。请求记录中的“响应类型”保存实际采用的流式/非流式设置，原生 WebSocket 会话记为流式；没有该字段时显示“未知”。

原生模型请求失败时，中转站按上游的结构化错误给出中文原因、处理建议和请求 ID。流式客户端可读取 `response.failed` 事件的 `response.error.message` 或 `error` 事件的 `message`，非流式客户端读取 `error.message`。账户额度耗尽、会话预算用尽、请求过于频繁和对话过长各有对应提示。缺少可靠原因时，提示原因未知，用户可把报错发给管理员查询请求记录。提示不包含上游错误原文。API Key 直连沿用上游错误处理规则。

`text.format` 是对象，例如 `{"text":{"format":{"type":"json_object"},"verbosity":"low"}}`。省略 `format` 或传 `null` 时使用普通文本。`text.verbosity` 支持 `low/medium/high`，映射到原生 `model_verbosity`；`service_tier` 支持 `auto/default/flex/fast/priority`，`auto` 沿用原生配置，其余在缓存优化开启时映射到原生 `serviceTierForTurn`，只作用于当前轮，避免改变后续独立请求的默认等级。关闭优化时使用原有 `serviceTier` 映射。这些设置真实传给原生后端，模型及提供方是否支持仍由上游决定；中转站不伪造实际计费等级。

`json_object` 是适配层模式：保留调用方 instructions，追加 JSON 对象输出指令，在收到完整原生消息后用 JSON 解析器校验。它不等于原生 JSON 解码模式，也不使用上游不接受的宽松 strict Schema。只返回合法 JSON 对象，不剥 Markdown、不改写答案；无效结果返回 `UPSTREAM_INVALID_RESPONSE`。SSE 保留事件协议，但正文在校验通过后整段发送，原生 commentary 不作为 JSON 正文发送；真实函数调用照常返回，调用方提交工具结果后再继续。普通文本和其他 `json_schema` 请求沿用原有流式行为。

B 方案独立 Codex OAuth 普通生成不支持输出上限和自动压缩阈值。非 `null` 的 `max_output_tokens` 或非空 `context_management` 会在提交上游前返回 `INVALID_INPUT`，错误信息指出字段名。`context_management: []` 可省略。需要这些功能时，请使用支持相应参数的 API Key 直连账户。A 方案和 SIWC 的普通生成忽略这两个字段。

输入可以是字符串，也可以是 user/assistant/system/developer 消息、function_call、function_call_output 和 reasoning 条目的数组。reasoning 历史支持官方的 `content` 数组（`reasoning_text` 或 `text` 内容项）以及 `summary`/`encrypted_content`；这些字段会随历史回放保留。原生工具结果的 output 支持字符串或由 `input_text`、内嵌 `input_image`、内嵌 `input_audio`、`encrypted_content` 组成的有序数组。独立的 `function_call_output` 可以只带非空 `name` 和 `output`，但不能代替待答的 `call_id`。已完成的搜索、生图历史可省略 `id`，已完成的本地终端历史有 `id` 时可省略 `call_id`。回放本地终端条目不执行命令。函数工具声明可带对象类型的 `output_schema`，传给原生 `outputSchema`。视频工具可同时回传画面与音轨，详见[音频与视频工具输入](#音频与视频工具输入)。HTTP 多轮需回传完整历史；同一 WebSocket 连接内也可使用 previous_response_id 加增量输入。顶层 instructions 不自动继承。

Codex 桌面发送的 `{"type":"additional_tools","role":"developer","tools":[...]}` 也可作为 input 条目，保留其历史位置和可选 id。工具定义同时用于注册原生动态工具，不会被当成普通文本或直接丢弃。续接时从完整历史（包括同一 WebSocket 连接内 previous_response_id 引用的历史）恢复工具；后续同名定义覆盖旧定义，namespace 增量仅更新对应成员，未更新成员保留。顶层 tools 不跨请求自动继承。每批定义与最终合并目录均校验。命名空间工具默认可用，搜索和生图默认自动接入。`tool_choice=none` 禁用动态工具，并在注入原生历史时清空 additional_tools 的工具数组。

原生线路在 `tool_choice=auto` 且目录可以完整表达为独立函数时使用 `thread/start.isolatedDynamicTools`，避免额外加载宿主工具和环境。这适用于无工具、普通顶层函数和 custom 工具，也适用于包含默认 `functions` 的固定桌面目录。仅由顶层提供且命名空间说明超过 1024 字符时使用常规路径，保留完整说明。

固定目录按顶层 `tools` 或历史开头的完整声明注册一次。没有顶层工具时，开头连续的 `additional_tools` 也可以按原顺序拼成完整桌面目录。后续重发完整目录或其中一部分时，逐项核对命名空间、说明、成员定义和相对顺序。仅在完全一致且声明没有额外元数据时省去重复注入。普通消息、开发者指令、客户端工作环境和压缩条目仍按原位置传递，不根据文字或标签去重。续聊、工具结果和显式压缩使用同一套判断。原始目录、ID 和完整历史仍参与匹配，续聊偏移按客户端原始历史计算。

桌面目录在原生侧使用独立函数，默认 `functions` 成员保留函数名，其他成员使用 `命名空间__函数名`，命名空间说明随首个成员发送一次。适配器对保留名和含点的函数名使用稳定别名，历史、模型输出和回调共用身份映射。客户端仍收到原来的 name 和 namespace。原生工具回调必须精确匹配已注册的身份，不会转给中转站宿主工具。

不含默认 `functions` 的命名空间目录、仅在历史中途出现的目录、新增、重排或修改过的工具、延迟加载、严格参数、工具输出 Schema、映射后超过 64 字节或重名的函数、托管工具和非 auto 选择继续使用常规路径。常规路径为 `functions` 等保留命名空间和 `mcp__` 前缀生成内部别名，原生线程可能附加工具上下文。两条路径都保持账户、Key、分组授权和完整上下文校验，工具表示与上下文不保证和直连逐字节一致。

Responses HTTP 和 WebSocket 共用 custom 适配：裸工具及 namespace 内均接受省略 format、`format.type=text` 或 `grammar`（lark/regex）。官方 app-server 的 DynamicToolSpec 仅支持 function/namespace，因此内部将 custom 映射为接收 `{"input":"原始文本"}` 的函数，同时转换注入的 custom 调用/结果历史；对客户端恢复 `custom_tool_call`、`custom_tool_call_output` 与 `response.custom_tool_call_input.delta/done` 事件，保留 namespace、call_id 和原始文本。工具仍由调用方执行。grammar 原文作为工具说明传递，**不提供原生 grammar 约束解码保证**。`/v1/native` 的动态工具协议保持独立。

### Guardian 审批输出

原生 app-server 的 `turn/start` 接收 `outputSchema`，没有独立的 `strict=false` 开关。中转站仅在客户端明确标记 `guardian`、指定 `text.format.strict=false` 且 Schema 与 Codex 的裁决或评分格式完全一致时，调整原生 RPC 副本。原有 `outcome` 或 `p_deny` 保持必填。风险、授权和理由三个可选字段在严格模式下可用 `null` 表示缺省。API Key 直连和显式压缩不经过此转换。

中转站收到完整审批正文后去掉可选字段的空占位，按原始 Schema 检查枚举、评分范围和字段依赖，再一次性交付正文。缺少裁决或分数、重复键和无效值会返回 `UPSTREAM_INVALID_RESPONSE`。审批阈值和最终处理仍由客户端决定。原生端明确返回 `text.format.schema` 的 `invalid_json_schema` 错误帧时，请求记录显示 `UPSTREAM_INVALID_JSON_SCHEMA`，原始报文不会作为报错转发。

### 客户端操作与托管工具

`computer`、`computer_use_preview`、本地 `shell`、`local_shell` 和 `apply_patch` 由客户端执行。原生线路把声明映射成动态函数，返回相应的专用调用条目。模型可见普通函数声明，专用模型的内建操作能力和安全分类器不能由该映射提供。客户端负责执行权限、人工审核、沙箱和截图采集。电脑操作保留 `pending_safety_checks`，存在待确认项时，结果必须包含对应 ID 的 `acknowledged_safety_checks`。不要替用户自动确认。

| 声明 | 响应条目 | 客户端回传 |
| --- | --- | --- |
| `computer` / `computer_use_preview` | `computer_call` 的 `actions` / `action` | `computer_call_output`，内嵌 `computer_screenshot` |
| `shell`，使用本地环境 | `shell_call` | `shell_call_output`，包含标准输出、标准错误和退出结果 |
| `local_shell` | `local_shell_call` | `local_shell_call_output`，支持通过调用条目 ID 关联 |
| `apply_patch` | `apply_patch_call` | `apply_patch_call_output`，保留成功或失败状态 |

工具截图的 `auto/low/high/original` 均可在完整匹配后续接存活回调。精度保留在客户端历史和匹配摘要中。当前原生回调只传原始图片数据，无法控制模型侧图片精度。原图仍受图片数量、容量、解码及账户权限限制。

远程 MCP、容器 shell、服务端工具搜索及远程图片或音频依赖可处理它们的 API Key 直连上游。混合分组只在本组已授权直连账户中调度这些请求，保留原响应链的账户绑定，不自动改投其他账户。纯原生分组可使用客户端声明的 MCP 函数、内嵌图片和音频。中转站不访问调用方提供的远程媒体地址和 MCP 服务。

工具映射与历史回放规则见[工具协议与排障](TOOL-PROTOCOL.md)，安装版复验入口见[桌面接入说明](RESPONSES-COMPATIBILITY.md#容量诊断和验证)。回归覆盖 HTTP JSON/SSE 入口、工具目录合并和连接内续接，以及本机原生进程连接合成上游的 function/custom 工具往返。

工具示例见 [responses_client.py](../examples/responses_client.py)。模型返回标准 `function_call`，由客户端执行，并在下一次请求中提交同 call_id 的 `function_call_output`。中转站不执行这些业务函数，也不伪造工具结果。一次响应中的多个函数调用必须全部提交结果后再继续。

## 原生传输与兼容范围

原生 HTTP SSE 收到上游或中转生成的响应 ID 后，连续 15 秒没有新事件时会发送同一 ID 的 `response.in_progress`，让客户端在长时间生成期间保持连接。进度事件和正文共用连续的序号，不重复发送工具定义或正文，不计入用量，也不会重置无输出计时。响应开始前只发送 SSE 注释。WebSocket 和 API Key 直连的事件保持原样。

通过 app-server 执行的 Responses 请求**不设生成总时长上限**。中转站从开始接收原生事件时计时，默认按阶段限制无有效输出的等待时间。

| 阶段 | 默认等待时间 |
| --- | --- |
| 向存活的原生轮次提交整批客户端工具结果后，等待原生回执 | 60 秒 |
| 等待首次活动、正文输出、原生工具结果、原生压缩或轮次收尾 | 300 秒 |
| 正在推理，或助手已发完一条非空中间消息，等待下一步输出 | 1200 秒 |
| 已启用客户端工具，确认当前推理项结束后等待下一项输出 | 120 秒 |
| 已观察到动态工具调用开始，等待生成完整调用 | 120 秒 |

客户端本地执行 Shell 等工具的时间不计入这 60 秒。续接存活回调时，每个调用都收到对应的成功完成通知或结果回显后，恢复普通首个输出的 300 秒期限，仍从提交整批结果后开始计时。如果先看到本轮开始推理、输出正文、调用下一个工具或压缩，直接按对应阶段等待。仅收到部分回执不会延长期限。断流后能否复用该线程仍需[校验完整回显和历史](#中断与断流后的续聊)。

原生程序返回已完成的助手消息，且带有非空正文和 `phase=commentary` 或 `phase=partial_answer` 标记时，模型还可能继续推理或生成工具调用。此时与后续推理共用一次 1200 秒等待期。开始输出下一条正文后，恢复正文阶段的 300 秒限制。最终答复、未标明阶段的消息和未完成的正文仍按 300 秒处理。

原生程序可能在工具参数全部生成后才通知中转站有工具调用。启用客户端工具时，中转站在同一轮收到 ID 匹配的推理开始事件 `item/started` 和完整的推理项 `rawResponseItem/completed` 后，从该项结束起等待 120 秒。此时下一项可能是正文、另一段推理或工具调用。新一段推理开始时恢复原有推理期限。禁用客户端工具或只使用原生搜索和生图时，不启用这段短等待。

启用客户端工具且使用默认分阶段超时时，即使没有匹配的推理结束事件，中转站也会检查尚未生成完整的函数调用。等待首次输出、推理或中间消息后续输出期间，连续 60 秒没有有效输出后，中转站只读检查当前工作进程临时诊断库中该线程的最新记录。只有同一轮、本次请求提交后的函数开始标记连续两次匹配，且调用已等待至少 120 秒、期间没有有效输出时，才会据此中断。原有阶段期限先到时按原期限处理。记录缺失、格式不匹配或读取失败时沿用原有阶段判断。生成超大参数也可能触发该限制，建议拆分调用。

非空文本、推理摘要增量、已校验的工具调用或工具结果会重新计时。原生回显的用户消息和开发者指令不算助手输出，也不会把超时阶段切换为“等待消息后续输出”。在同一段无有效输出的时间内，重复的阶段通知不会刷新期限。SSE 保活、用量更新、空推理摘要和未生成完的函数参数不算有效输出。推理强度设置本身不会延长首次等待时间。

超时信息会标出最近观察到的阶段，例如等待工具调用完成或等待推理后续输出。该信息不包含工具参数，也不能证明工具已执行。超时后中转站请求中断本轮，按失败结算并释放并发，不自动重发。SSE 和 WebSocket 返回 `response.failed`，非流式 HTTP 返回状态为 `failed` 的响应对象，错误码为 `UPSTREAM_TIMEOUT`。中断确认和清理可能另需几秒。

需要确认临近超时时是否仍在接收函数参数分片，可在启动前设置 `BRIDGE_NATIVE_WS_TOOL_DIAGNOSTICS=1`。适用范围和日志读法见 [A 方案的 WebSocket 工具参数诊断](TOOL-PROTOCOL.md#a-方案的-websocket-工具参数诊断)。

启动服务前可通过环境变量 `BRIDGE_NATIVE_OUTPUT_IDLE_SECS` 设置 30–1800 的整数秒数。有效值统一覆盖所有阶段，从开始接收原生事件或上次有效输出起计时，切换阶段不重置。未设置、设为 `0` 或其他无效值时使用分阶段默认值。原生程序与上游的连接仍可能更早超时，是否重连由原生程序及提供方配置决定。此设置不影响 B 方案、API Key 直连、显式压缩、`/v1/native` 或已交给客户端执行的工具等待期。

原生后端明确报告本轮失败（`error` 带 `willRetry=false`）时，中转站最多再等 5 秒收集用量和结束通知，保留失败原因。后端仍会重试的通知不会触发该处理。工具续接后，如果线程报告空闲、系统错误或未加载，5 秒后仍缺少结束通知，中转站通过 `thread/read` 复核同一线程的状态，不读取对话历史。确认线程已停止活动时返回 `UPSTREAM_INVALID_RESPONSE`。线程仍活跃、查询失败或结果不匹配时，继续按原阶段等待。只有匹配的 `turn/completed` 可以确认清理。

中转站内部的响应发送通道在终态前关闭时，仍连接的客户端会收到一次 `UPSTREAM_INVALID_RESPONSE`。SSE 已有响应 ID 时沿用该 ID 发送 `response.failed`，尚无 ID 时发送 `error`。WebSocket 在对应的流上发送带状态码 502 的 `error`。

原生 Responses 和 `/v1/native` 长会话各自按顺序缓冲事件。每个主接收器按需分配，最多积压 8,192 条，按 RPC 消息大小计算的缓冲预算为 32 MiB。为允许单条超大媒体及其完成通知，最近 8 条可超过字节预算。注入历史时产生的合成输入回显不占用队列。客户端恢复读取后按原顺序交付，单次等待下游队列或 WebSocket 写入的上限为 15 秒。

如果积压超限，当前响应以 `STREAM_BACKPRESSURE` 失败，错误信息显示丢失的事件数。原生事件通道关闭则报告 `STREAM_EVENTS_LOST`。中转站不会自动重发已提交的轮次。新轮次使用独立的接收队列，其他线程的输出不受影响。

本节仅描述原生账户的执行与资源回收；API Key 直连不使用这些原生进程和线程缓存。

```text
客户端 HTTP / SSE → 接入适配 → 原生 app-server → 模型服务
```

普通 Responses HTTP/SSE 和 Responses WebSocket 请求在同一账户内共享兼容的 app-server 进程，每个独立对话创建自己的原生 thread，允许多个 thread 同时推理；Key、账户、历史、指令与工具仍按请求校验，分组使用当前授权重新检查。成功请求后释放并发额度，新对话或不同 Key 不再要求重启进程。原生安装信息、代理、生图模式或有效配置变化时使用兼容的新进程；缓存优化开启时，目录内模型切换可沿用同一进程，目标模型不在已净化目录中则仅在准备阶段重建进程；在途请求不因其他对话切换而被终止。原生 `/v1/native` 长会话仍使用独占执行器；原生显式压缩复用账户认证，以 HTTP 在内存中收发上游条目。

共享进程可保留多个临时线程。同一 API Key、账户路由、instructions、工具及线程设置一致，当前分组仍有权使用该账户和模型，且调用方提交的历史完整匹配上一轮输入和输出时，追加 user 消息可沿用空闲线程。优化开启时，已完成轮次之后允许修改 `reasoning.effort`、`reasoning.summary`、`service_tier` 和 JSON Schema，由下一次 `turn/start` 应用；文本与 Schema 可互换，`json_object` 涉及线程指令而需重建。新增 system/developer 消息及推理强度 `configuration_update` 可随 user 消息一起注入，显式请求强度优先于历史设置。显式客户端会话头也参与线程隔离，单独的 `prompt_cache_key` 只参与账户选路。支持同一 WebSocket 内的 `previous_response_id` 和自行回传完整历史；分叉、修改旧历史或改变工具、顶层 instructions、verbosity 等线程设置会建立独立线程，跨 Key 不复用线程。完成轮次后切换模型时，优化开启、显式提供 `reasoning.effort`，目标模型在进程已净化目录中，并且模型默认摘要和串行工具提示规则兼容，才可沿用原线程；工具待答期间切换模型或省略新模型的推理强度时按完整历史重建。官方能力及本项目边界见 [原生会话能力对照](NATIVE-CACHE-CAPABILITIES.md)。

优化开启时，先从原始请求提取逻辑线程、会话和明确父线程身份，再单独识别普通原生轮次的 `request_kind="turn"` 标记。逻辑身份参与线程隔离，逐轮追踪元数据不作为线程稳定参数。历史摘要忽略 `internal_chat_message_metadata_passthrough` 中已知的消息追踪和内容来源字段（`turn_id`、`create_time`、`content_item_kinds`、`content_item_metadata`），兼容 Codex 桌面端回传历史时去除这些字段的行为。只调整匹配摘要，不改写发送的历史；正文、消息 phase、加密内容、工具调用与结果以及工具执行元数据仍需匹配，未知历史元数据变化仍回退完整历史。

身份字段的来源优先级为：请求／WebSocket 帧的 `client_metadata` 显式字段、帧内 turn metadata、请求体显式字段、连接级 `x-codex-turn-metadata`、对应请求头。turn metadata 支持 `x-codex-turn-metadata`、`turn_metadata`、`turnMetadata` 字符串；逻辑字段包括 `session_id`、`thread_id`、`parent_thread_id`、`forked_from_thread_id`／`forked_from_id`。请求头支持 `session-id`／`session_id`／`conversation_id`、`thread-id`／`thread_id` 和 `x-codex-parent-thread-id`。帧提供自己的会话身份时，不沿用连接的线程身份；同级重复身份互相冲突时禁用该请求的线程复用。标识最多 512 字节且不能含控制字符，turn metadata 最多 16 KiB，只保存身份摘要。

账户选路和原生线程隔离分别校验。当前逻辑线程 ID 优先，缺失时使用逻辑会话 ID 或会话头；相同缓存选路头不能合并不同逻辑线程。子代理和分支首次选路时，若模型与明确父线程在首选账户上最近一次准入的模型相同，就优先使用该账户。仅因并发满载时，沿用账户亲和等待时间，超时后可分流。子线程使用独立原生线程和账户绑定，缺少独立身份时不领取已有线程或工具回调。父身份、`prompt_cache_key` 和历史前缀都不能授权领取聊天状态。不会根据代理名称、request ID、turn ID 或 `root_turn_id` 推断身份。

部分代理切换账户时会清除会话、线程和窗口标识。对于未声明这些标识、无子代理标记的请求，只有请求体内同一份轮次元数据提供 `forked_from_thread_id`、非负整数 `forked_from_ordinal_exclusive` 和 `context_window_id` 时，才会结合顶层 `prompt_cache_key` 计算本地分支摘要。父线程、上下文窗口和缓存键均须为规范的 UUIDv7，缓存键的时间戳须晚于父线程且键值不同于上下文窗口。仅有连接头、沿用父缓存键或分支信息冲突时不启用该匹配。

该摘要和显式线程标识分开匹配。首次请求按完整历史建立独立线程，续聊仍需校验调用方 Key、账户、权限、参数及完整历史，上一轮输出还必须带有可核对的 `id` 或 `call_id`。即使是纯文本回复也不能省略原有输出标识。客户端缓存键和这个摘要都不会替换普通原生生成的上游缓存键。

亲和绑定在请求成功准入时建立或续期，TTL 默认 24 小时，可在系统设置中调整（1–720 个整数小时）。原账户仅因并发已满无法执行时，默认优先等候 5 秒。等待时间可设为 0–300 个整数秒，计入排队超时，0 秒允许立即分流。并发满载引起的临时分流保留并续期原账户。明确的独立会话因原账户额度耗尽或停用而改由另一原生账户处理时，普通请求成功完成后才更新首选账户。仅入队或被拒绝的请求不续期，API Key 直连不使用此机制。同一 Key 下，有独立且明确的线程或会话 ID 时，切换模型仍优先选择原账户。只有本地分支摘要、缓存提示、历史前缀或非独立身份时，亲和仍按模型隔离。换组不主动清除绑定，路由权限按当前分组和目标模型检查。命中原账户后仍须单独检查原生线程与回调的复用条件。修改时长不立即改写已有绑定的到期时间，新建或下一次续期使用新值。设置持久化，绑定仅保存在内存中，重启后清空。详细调度规则见 [账户亲和](OPERATIONS.md#多账户智能调度)。账户亲和 TTL、客户端工具等待期限、进程回收条件及上游 Token 缓存有效期相互独立，亲和续期不保证缓存命中。

推理条目的 `content` 缺失、`null` 和空数组也按同一种无明文内容的形式计算匹配摘要。官方客户端可能在回传时补上 `content: null`，不应因此重建线程；非空推理内容、摘要和加密内容仍严格比较。此规则只用于优化开启时的线程匹配，不修改响应或注入的历史。

参数摘要按已确认的原生执行语义合并等价表示：`reasoning.effort/summary`、`text.verbosity` 的缺省与 `null` 等价；未提供 instructions 与空字符串等价；未提供 service_tier 与继承账户配置的 `auto` 等价。无显式会话标识时的账户亲和使用线程设置摘要，调整逐轮设置不改变亲和提示。上一轮的顶层强度不会自动延续，无有效历史更新时使用 `low`。摘要优先恢复账户配置的 `model_reasoning_summary`。未配置时采用该进程启动目录中当前模型的 `default_reasoning_summary`，模型省略此字段时才按原生默认值 `auto` 处理。默认值无法确认则重建，避免继承旧请求的覆盖值。不递归删除工具或 Schema 内有意义的 `null`。

工具等待期间允许修改推理强度、摘要和服务等级：通过官方 `features.step_model_switching` 启用 `turn/settings/update`，在新请求准入、领取及整批结果校验完成后更新，收到 `status: applied` 才回答任何回调。服务等级恢复到新建线程报告的默认值；未知默认值需要重建。该更新不改写未来轮次的线程默认值。模型、工具、历史、输出格式、verbosity 等仍严格匹配；更新被拒绝、目标消失或连接异常时清理该 turn，不自动重放。

原生函数及适配后的 custom/namespace 工具可以保留待答回调。向客户端返回完整工具调用响应后释放本次请求并发额度，原生 turn 继续等待结果。下一次请求须提供全部最终工具结果；在鉴权、路由和完整历史校验通过并取得新请求额度后，才一次性回复对应回调，沿用原 thread/turn 生成下一次响应。每次客户端请求分别生成 Response ID、事件序号和用量。等待状态只保存摘要、回调身份和资源句柄，不保存一份聊天正文。竞争领取同一待答回调返回 `RESPONSE_CONTINUATION_BUSY`（HTTP 409，流式协议使用错误事件）。

中转站无法从两次 HTTP 请求间的静默判断工具是否还在执行。默认从每批回调转入等待时起保留 2 小时，到期后回收原生线程。客户端的本地任务可以继续执行。查询、排队、无效的领取尝试和工具参数中的 `yield_time_ms` 都不会续期。启动前设置 `BRIDGE_NATIVE_TOOL_WAIT_SECS` 可调整为非负整数秒，设为 `0` 仅关闭按时间回收。长期未回传结果的会话仍占用原生资源，也可能延后需要账户空闲的自动升级。此设置不改变上游模型无输出超时、工具回调配对等待时间或 `/v1/native` 的连接期限。

生成或等待工具期间，相关密钥、分组授权、账户启停、分组成员或路由变化会触发复核。调整队列、记录保留期限、请求体大小等设置不触发复核。无变更时每 30 秒复核一次，通知积压丢失时立即重新读取权限。仅有明确有效期的密钥会按剩余时间提前复核。工具结果返回时仍需重新鉴权，无需等待定时复核。

全部工具结果之后可以追加用户消息、开发者文本和代理消息。用户文本可以混排图片、录音。开发者文本支持携带[受支持来源元数据](NATIVE-CACHE-CAPABILITIES.md#能力对照)的 `<command_sessions>` 状态。中转站按原角色和顺序排队，消息不能出现在工具结果之前或夹在结果之间。

待答状态每账户最多 32 条、全局最多 1,024 条。该上限统计等待工具结果的会话数，不是单个会话的历史条数。工具等待和空闲线程都受共享进程的线程数及上下文字节预算约束，不因客户端历史超过 1,024 条而停止复用。达到待答数量上限时，优先回收相应范围内等待最久且尚未领取的回调。原生连接关闭、等待到期、资源压力、账户停止、撤权或配置失效都会触发清理。不能确认清理时退役进程并等待其他活动请求结束。工具目录变化、客户端压缩或替换旧历史、不支持的控制消息、补充工具输出以及原生回调无法等价表示的图片 detail 使用完整历史重建；一旦发送了工具结果，失败或结果未知都不自动重放。内存状态丢失后仍可在原有响应链绑定校验通过的前提下完整回放。

原生自动压缩完成后可以继续复用同一线程。桥保留客户端完整输入与已交付输出的摘要，并将其与当前原生线程、已确认的压缩检查点一起保存；该摘要用于验证客户端续聊，不要求它等于原生压缩后的模型输入。下一请求仍须完整匹配客户端历史，只追加新消息或回复已核对的工具回调，不重新注入压缩前历史。HTTP JSON、SSE 和 WebSocket 展开后的历史共用这一规则；可跨多次原生自动压缩继续对话，压缩摘要由原生管理，桥不额外保存正文。

客户端自行触发的自动压缩与服务端线程内部压缩分开处理。前者走[独立 HTTP 压缩](RESPONSES-COMPATIBILITY.md#压缩与终态)，以便把真实的加密条目交给客户端。客户端随后替换旧历史时，服务端按新历史重建线程。普通推理的模型连接仍由官方 app-server 持有。

**超长历史重建**。A 方案开启缓存优化时，若 Codex 普通生成无法复用线程或待答工具回调，且工作进程支持远程压缩 v2，中转站会检查固定工具目录下的完整历史。粗估长度超过工作进程模型窗口、可在完整回答或配对工具结果后切分、两段各自不超过窗口的 90% 时，先通过当前账户的 HTTP 压缩通道提交旧段一次。只有收到完整加密压缩条目并再次确认授权，才把该条目和剩余历史交给新线程。中转站保留原始客户端历史指纹供续聊校验，内部摘要不返回给客户端。此步骤会增加一次上游压缩的延迟和用量。压缩失败或取消后不再生成，不自动重放。窗口未知、无法安全切分、音频、已有压缩条目或需省略跨账户推理等情况沿用原路径。估算不作为计费用量，不保证上游一定接受请求。

压缩开始与完成通知必须属于当前 thread/turn 且条目标识匹配；未确认完成、通知不一致、线程关闭或带压缩检查点的线程收到在途追加输入时不保留线程。工具调用交还客户端前已经完成的压缩，以及回复工具结果后原生执行的压缩，均可继续保留同一 thread/turn；待答期间未经新请求领取便出现压缩或新的模型输出时撤销待答状态，领取时也检查事件，避免与后台检查竞态。客户端自行改写、缩短或替换历史仍走完整历史重建；原生显式压缩（专用端点、压缩控制项或有效的轮次元数据）使用账户认证的 HTTP 压缩传输，不创建持久线程，返回真实加密条目。原生线程复用不表示压缩前的 Token 缓存原样保留，实际缓存命中仍以上游用量为准。

启动环境变量 `BRIDGE_NATIVE_CACHE_REUSE=0` 可关闭上述优化，使用纯文本摘要亲和，并在工具交还后中断原生 turn；默认 `1` 启用优化。它不改变官方 app-server、不绕过响应链绑定，也不保证上游实际缓存命中。实际效果以返回的 cached tokens 和现有管理台统计为准。

共享 Responses 线程设置 `thread_unload_delay_secs=0`，缓存中的线程保持订阅；资源不足时原子选中空闲线程并取消订阅。仅收到成功确认不代表资源已释放，必须等 `thread/closed` 或通过完整分页的 `thread/loaded/list` 确认不存在。清理总期限 5 秒，无法确认则安全退役进程，等待正在生成的请求完成。正在生成和等待工具结果的线程不参与普通 LRU 淘汰；工具等待的超时、超预算和资源压力取消仍通过原有所有权守卫确认中断。额外进程默认空闲 120 秒回收；开启原生缓存优化且仍有已完成的可复用会话时延至 300 秒。常驻进程不因年龄淘汰。

### 新线程预连

开启缓存优化时，使用内置 OpenAI 提供方的原生 ChatGPT 账户自动按需预连，无需单独配置。

预连适用于允许原生复用、使用隔离固定工具目录的新会话，包括无工具的普通文本请求、顶层固定工具和符合条件的桌面 `additional_tools` 目录。每个常驻执行器只记录上一次符合条件的新线程配置摘要。60 秒内连续两次使用同一密钥、分组、提供方、模型和相同的线程参数并成功返回后，才可能为下一次新会话准备一个空线程。首次访问、已有会话续聊、携带 `previous_response_id` 的请求、子代理、派生分支和 API Key 直连不会触发预连。原生线程启动名额已满时直接跳过预连，不排队。

- 只发送临时 `thread/start`，不注入消息、不调用工具、不发送 `turn/start`。原生客户端可能发出 `generate=false` 的连接预热。当前密钥、账户路由、模型和分组授权通过正常准入与复核后，新请求才能一次性领取同配置的空线程，并注入本次完整历史。普通续聊及工具回调仍走原有匹配流程。
- 每个账户最多 1 个预连空线程，整个中转服务最多 32 个。只对近期有重复需求的账户按需分配。领取后释放预连名额，未领取的空线程在 30 秒后开始关闭，确认释放后归还名额，不自动补建。
- 预留后至少留 1 个空余线程名额，上下文字节占用不能超过进程预算的一半。执行器有运行、预留、关闭或等待工具的线程时跳过。后台在创建空线程前检查可用内存，低于 1 GiB 或检测失败时直接归还预留，不发送原生请求。空线程占用原有线程和上下文预算，资源不足时优先回收。
- 预连上限只约束备用空线程。正在使用的会话可继续复用原生线程，原生客户端自行管理到上游的 WebSocket，连接断开时同一线程也可能重新建立连接。
- 在 `request_preflight` 中，`preconnectedNativeThread=true` 表示本次使用了提前创建的空线程，`reusedNativeThread=true` 表示续用已有对话或回调。前者不保证网络连接仍然有效，实际延迟取决于原生客户端与上游网络。

共享进程启动配置（修改后重启生效）：

| 环境变量 | 默认 | 有效范围 |
| --- | --- | --- |
| `BRIDGE_NATIVE_MAX_THREADS` | 64 | 整数 1–256 |
| `BRIDGE_NATIVE_CONTEXT_BUDGET_MIB` | 128 | 整数 32–1024 MiB |

原生缓存优化开启时，非法配置阻止启动，上表预算按每个共享 Responses 进程计算。线程预算包含预留、运行、空闲、工具等待和关闭中的状态；未确认关闭前不返还容量。字节预算包含存活线程实际接纳的新增输入、工具结果和去重输出，不按每轮完整历史重复累计；它不是 Token 上下文窗口或进程实际内存上限。输出使预算超限时不打断模型，完成后回收；单线程超预算不继续缓存。资源充足时不设线程 TTL；资源不足时优先淘汰同一逻辑身份已被后续成功对话取代的空闲线程，其他空闲线程按最近成功使用顺序排序。账户亲和时间不改变该策略。已卸载线程的临时目录保留到进程树退出；累计 256 个待清理目录后轮换。`BRIDGE_NATIVE_CACHE_REUSE=0` 时上述两项配置不生效，使用 32 线程／64 MiB 累计预算及关闭优化时的工具收尾行为。

普通生成线程的缓存只保存在原生进程内存中，桥保存历史摘要用于匹配，不另存一份正文。原生显式压缩使用账户认证的 HTTP 传输，正文和真实加密条目只经过请求内存，见 [能力对照](NATIVE-CACHE-CAPABILITIES.md)。响应正文不持久化供 API 查询，HTTP 无法按响应 ID 读取/续接；这不禁用普通空闲线程的原生执行缓存，客户端工具等待期限由 `BRIDGE_NATIVE_TOOL_WAIT_SECS` 单独控制；客户端可自行回传完整历史。进程回收后自动走完整历史路径，不依赖缓存才能完成请求。每轮仍重新鉴权并检查账户身份、路由和配置；相同且已验证的外部令牌不重复登录原生进程。

`scripts/test_account_concurrency.py` 使用已安装 app-server、隔离账户与本地模拟上游，覆盖同 PID 的并发对话、跨 Key 历史隔离、多线程续聊、单请求取消、并发工具回调、轮换时保留在途请求及账户停止。`--thread-reclamation-only` 使用低容量配置验证同一对话较早历史状态的空闲线程优先回收、热点线程保留、连续创建超过 32 个线程时仍复用进程、增量预算和 256 个待清理目录轮换，并扫描隔离数据目录确认正文不落盘。关闭优化时单独验证原累计限制。以上验证不消耗真实模型额度。

HTTP 和原生 WebSocket 推理使用已准备的安装信息，请求前不重复执行程序哈希、发布者签名和应用归档的完整安装校验。服务启动、账户接入及后台校验的触发条件见 [Codex 安装与更新](CODEX-INSTALLATION.md)。切换版本后，已启用原生账户的旧能力记录会标为过期，预热时按新后端重新读取模型、推理等级、服务等级和工具能力。此过程不发起模型推理。

托管安装手动切换会中断在途原生请求和待答工具回调。自动升级只等待原生账户空闲，API Key 直连流量不影响切换。两种方式都在旧版账户进程全部退出后才启用所选版本，已发出的请求不会自动重放。

自动检测或独立模式刷新安装后，新请求按新安装选择进程。原有请求继续持有自己的活动租约。仍在等待工具结果的原生轮次可在原进程完成，仍须匹配原 Key、账户、路由、启动参数与会话历史，并复核当前权限。旧进程占满槽位且仍在等待回调时，新请求可能返回 `CONCURRENCY_LIMIT`。旧进程空闲后自动回收。

独立 OAuth 推理进程可以复用该账户目录中最近 24 小时、原生版本匹配且包含请求模型的 `models_cache.json`。缓存不可用或配置了自定义目录时，由原生程序导出模型定义。工作进程通过 [`model_catalog_json`](https://learn.chatgpt.com/docs/config-file/config-reference) 装载临时副本，应用[客户端工具隔离](TOOL-PROTOCOL.md#当前行为与排查方向)及[客户端优先压缩](NATIVE-CACHE-CAPABILITIES.md#客户端优先压缩)策略，不改写原始缓存。模型目录不是回答缓存，也不代替每轮认证或改变调用方指定的 `reasoning.effort`。显式账户接入检查与诊断继续使用原生模型发现。

原生目录下载包含完整响应体的 5 秒超时；下载失败后可能每轮重复等待。使用目录快照的成功请求结束后，若目录已满 1 小时，桥异步启动短时原生进程刷新目录，每账户最多一个、全局最多两个。首次失败后至少等待 5 分钟，连续第二次失败等待 15 分钟，第三次及以后等待 30 分钟；退避从本次尝试结束时开始计时，成功后清零失败次数。到达时间门槛后仍由后续成功请求触发，不会在空闲时定时下载。退避状态保存在服务内存中，停止账户或重启服务后重置。刷新使用临时原生账户目录，只把已经验证的当前 Access Token 注入进程内存，不复制 RT、不发送模型推理。只有原生实际保存了新的有效目录（下载结果仍要求时间戳在最近 4 分钟内）、账户绑定与配置仍一致时才原子替换缓存，并保留原生的真实时间戳、身份标签与 ETag；RPC 返回成功本身不视为刷新成功。外层等待上限仍为 20 秒，原生单次下载的 5 秒超时不变。刷新失败保留原目录，最多使用 24 小时；持续超时超过上限后仍可能恢复原生同步等待。更换凭据、重新绑定和退出登录会清除旧目录；停止账户、删除账户及服务关闭会取消并回收刷新进程。

在“系统设置 → 环境与诊断 → 服务日志”开启 DEBUG 后，`request_preflight` 按 requestId 记录收到请求到提交 `turn/start` 或工具结果前的各段准备耗时，`measurementEnd` 区分这两个终点，并记录 `nativeProcessId`、`reusedNativeProcess`、`reusedNativeThread`；`native_turn_start_ack` 仅记录新 turn 的原生确认时间。它们不以首个回答 token 为终点，也不能当作上游服务实际收到请求的时间；模拟上游的收包计时见 `native_config` 集成测试的 `synthetic_upstream_received` 输出。`wire_capture` 集成测试另验证连续轮次复用同一原生 WebSocket 连接，且每条消息只到达模型一次。

### 压缩缓存诊断

A 方案通过 HTTP 发送自动或手动压缩时，默认 INFO 级别的服务日志会记录 `compaction_preflight`，可按 `requestId` 关联请求记录。`cacheKeySource` 的 `native_thread`、`isolated_session`、`absent` 分别表示沿用原生线程、使用隔离会话键、没有发送缓存键。`matchedHistoryItems` 是精确匹配的历史条目数，未匹配时为 `null`。`initialInjectedItems` 是建线程时按原生格式注入的历史条目数，不含置顶的固定目录和单独提交的本轮媒体。`nativeLayout` 表示是否使用原生生成布局，`restoredItemIds` 和 `restoredCommandStates` 分别统计补齐的条目标识和命令会话状态。日志不含缓存键值、原生条目标识或正文。上述字段描述本地准备情况，实际命中量看上游返回的 `cached_tokens`。

当 A 方案唯一匹配当前原生线程并能还原生成布局时，`reasoning.context: "all_turns"` 的 HTTP 压缩副本会区分两种强度变更。

- 建线程时随旧历史注入的 `configuration_update` 缺少原生来源标记。若已记录首轮提交的标准强度，且调整后生效的强度不变，中转站使用该首轮强度作为顶层值，从副本中移除这批旧变更。`filteredInjectedUpdates` 记录移除条数。切换模型后不沿用之前记录的首轮强度。
- [官方采样和压缩共用同一窗口的首轮强度](https://github.com/openai/codex/blob/cc8ab2ea5654c15673ca3095fee461c88429a0c3/codex-rs/core/src/session/reasoning_effort.rs#L107-L156)。例如 Lite 线程从 `high` 调到 `xhigh`，首次压缩保留顶层 `high` 和生效的 `xhigh` 更新项。安装摘要后，下一窗口从 `xhigh` 开始，若未再改，第二次压缩的顶层也是 `xhigh`。数值或自定义强度按当前授权参数处理，不恢复旧数值。
- `rpcComparison.effortMatchesFirstTurn` 核对已编码的压缩请求顶层强度与本窗口首轮提交的标准强度，证据不足时为 `null`。该字段不代表历史更新后实际生效的强度。

摘要续聊时，使用 OpenAI 条目元数据的原生 Lite 线程可依据本线程的注入回显，补齐 HTTP 副本中缺失的上下文消息创建时间和摘要轮次标识。每个窗口最多核对 64 个候选，缺少唯一标识、回显冲突或客户端已有值时不补写。以上调整均保留用于授权和续聊匹配的完整客户端历史。

手动停止或断流后，若原生线程通过[中断校验](#中断与断流后的续聊)，会保留原先的注入范围、工具目录、调用及结果的标识和已确认的条目格式。清理期间收到的工具结果也要核对回显。未完成的增量不会写入这份记录。客户端续聊通过完整历史校验后，后续压缩可以继续使用这些信息。

对比自动和手动压缩时，先核对 `trigger` 和 `phase`，再看两类独立的检查。下标均从 0 开始。

- `ledgerCheck` 检查客户端历史。`reason=matched` 表示唯一匹配。仅有一个同作用域、同设置的可比较候选且历史内容不一致时，`historyDifference` 给出首个差异所在的左闭右开区间。每 32 条保留一个内存检查点，最多 64 个，更长的尾部合并为一个区间。无候选、设置不同或多候选时不猜测差异位置。
- `rpcComparison` 从准备提交的 HTTP 请求体读取 `input`，按唯一 ID 与原生回显核对。建线程时的注入回显单独保留最多 1,024 条指纹，后续注入与实时事件合计最多保留 1,024 条指纹，`observed` 是两者合计。`checked` 和 `unchecked` 统计可核对和无法核对的条目，不含末尾触发项。查看[上一轮输入前缀](NATIVE-CACHE-CAPABILITIES.md#压缩请求的前缀诊断)时使用 `prefix` 下的独立计数。

`different`、`firstDifference` 和 `differentBlocks` 记录差异数量、首个差异及前 8 个有差异的区块编号。每个区块 32 条。`differentByKind` 按 HTTP 条目类型和差异原因统计，每条按相对顺序（`order`）、内容（`payload`）、来源信息（`metadata`）的优先级只计一次。包装为原生函数的自定义工具计入 `function_call`。原生进程内部的最终模型请求不可见。日志不写入正文、摘要值或上游状态。

按当前原生进程的提供方设置，非 OpenAI 提供方的回显指纹排除内部消息元数据。Responses Lite 的回显指纹还会排除消息和工具结果中图片的 `detail`。HTTP 侧按实际序列化的字段核对。诊断不修改客户端历史、续聊校验或出站请求。

### 原生请求计时与验证

原生请求的“模型首响”可在 app-server 报告推理或回复开始时记录，“首响”则等到有可交付输出。两者之差还可能包含从推理开始到可交付输出的等待，不能直接当作提交前开销。排查时按请求 ID 查看 `request_preflight`。检查排队时间、`reusedNativeThread` 和 `history_injection` 中的 `items`、`batches`、`rpcMs`。进程复用并不代表会话线程也复用。模型首响可能包含提交后等待原生确认、网络传输和上游处理的时间，不能仅凭这个值判断模型计算时长。

工具缓存续接验收运行 `python3 scripts/test_account_concurrency.py --binary target/debug/codex-relay --check-long-tool-wait`（Windows 程序名加 `.exe`）。该检查使用安装版 app-server 与合成上游，按默认配置实际等待 302 秒后核对原生 thread、turn、会话头、缓存键和历史前缀。将参数换为 `--check-cache-expiry` 时，仅在隔离实例中设置 15 秒上限，验证过期后使用完整历史重建且只提交一次。两种检查都覆盖并行工具、连续工具轮次、custom/namespace、图片结果、并发领取 409、请求占额释放及独立用量。它同时调用 `scripts/test_native_cache_websocket.mjs` 验证 Responses WebSocket 的 `previous_response_id` 工具往返和下一轮用户消息。抓包断言同一工具链的原生缓存键、会话头及历史前缀稳定，并且模型调用只发生一次；隔离测试目录的 `tool-wire.json` 保存合成请求，`result.json` 保存断言结果。启动环境变量 `BRIDGE_NATIVE_CACHE_REUSE=0` 用于关闭优化的对照测试。模拟用量只能证明统计和协议正确。

桌面端续聊兼容验收运行 `python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only`。安装版 app-server 同时充当客户端和桥后的执行器，经隔离中转站访问 localhost 合成模型；真实生成三轮带有不同轮次元数据的请求，验证客户端清理消息来源元数据后仍沿用同一原生线程、缓存键和会话头，模型可见前缀不变且每轮只发送一次。`desktop-wire.json`、`desktop-result.json` 保存合成抓包及断言结果；该验收要求默认启用缓存优化，不消耗真实模型额度。

加上 `--desktop-first-reasoning` 可验证首轮包含推理条目的续聊：由安装版客户端实际完成缺失 `content` 到 `content: null` 的回传转换，要求第二轮立即续用首轮线程，且保留原有加密推理内容。

逐轮参数验收可运行 `python scripts/test_native_cache_audit.py --binary target/debug/codex-relay.exe --cases turn_effort turn_tier settings_reset tool_turn_settings tool_settings_changed`。前两项由官方客户端实际切换强度和服务等级；后两项检查工具链结束后切换、等待工具结果时修改允许参数均能复用。`settings_reset` 使用隔离代理构造“显式参数 → 默认值”的转换，核对上游真正收到的强度和等级，避免仅验证线程 ID。`python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --turn-settings-only` 另外覆盖 JSON Schema、摘要切换及默认值恢复、追加指令和 WebSocket 待答参数更新，检查前缀与缓存身份以及工具结果仅发送一次。

用 `python3 scripts/test_native_cache_audit.py --binary target/debug/codex-relay --compare-requests` 逐字段对照请求体。此检查需要已检测的本机 Codex 及支持音频的 Astra 目录。在本地模拟环境中，代理先记录官方客户端实际发出的请求，再将同一次请求交给中转站。分批声明和重复声明用例仅改变发送给中转站的目录分批方式。对照端按工具身份映射、custom 包装和显示默认值核对模型侧请求，单独检查原生身份和缓存键隔离。其余字段和历史顺序必须一致。检查范围见 [请求体对照脚本](../scripts/native_request_parity.py)，报告中 `compared_requests` 为实际对照次数。

扩大客户端往返检查可运行 `python scripts/test_native_cache_audit.py --binary target/debug/codex-relay.exe`；`--cases` 可选择单项。该检查覆盖文本与分段消息、空/非空推理内容、摘要、function/custom/namespace、并行工具、图片及错误文本结果。工具目录分批与重发、参数空值、auto、默认值恢复、工具等待时的参数变化、并行开关和逻辑身份用例在隔离代理中调整请求；其他用例直接使用安装版客户端发出的历史。检查同时断言回调次数、每请求用量、线程/会话头/缓存键和模型可见前缀。消息密文被客户端移除时应回退，不能为了复用而忽略真实上下文变化。报告保存在 `.cache/native-cache-audit-*/result.json`，失败项返回非零退出码；默认 Rust 测试不代替此检查。

逻辑身份矩阵可使用 `--cases identity_header_rotation identity_thread_change identity_conflict identity_anonymous_child`，检查连接头变化、显式线程切换、冲突身份和无独立身份的子线程。双账户亲和与 WebSocket 逐帧身份验收使用 `python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --affinity-only`，入口与范围见 [本地调度负载验证](OPERATIONS.md#本地调度负载验证)。macOS 将二进制路径替换为实际的 `target/debug/codex-relay`。

真实收益需按相同模型、账户与任务类型对照开关两组的现有统计：对已知缓存用量的请求计算 `Σ cached_input_tokens / Σ input_tokens`，同时比较未缓存输入 Token 总量及请求延迟，并记录未知用量占比。未知缓存用量不按零填充，也不由模拟上游结果推断真实命中率提升；这些验收脚本不消耗真实模型额度。

A 方案的模型 HTTP/TLS、代理、认证、压缩、重试由原生 app-server 处理；不创建过滤路由，不用中转站 HTTP 库请求模型。HTTP Response ID 与 SSE 事件封装由适配层产生；回答、函数参数、call_id 和用量来自原生事件。函数参数和推理摘要在原生完整条目到达后发出，文本支持增量输出。原生函数之外的宿主工具行为仍受 [原生工具边界](NATIVE-DIRECT.md#工具执行边界) 约束。

A 方案的原生适配提供标准 Responses **文本与函数工具子集**。未支持的可选参数在原生请求解析时自动忽略，不转发、不执行，也不因这些参数返回 400。例如 `temperature`、`top_p`、`background`、`truncation` 以及未知顶层字段。工具控制参数见下表。`reasoning`、`text`、已知 `text.format` 和已支持工具定义中的未知选项同样移除。除 [Guardian 审批输出](#guardian-审批输出)的原生出站适配外，JSON Schema 内容保持原样。

自动忽略仅针对可选控制参数。`model`、`input` 等必需字段，以及已支持参数的类型和值仍需合法；格式无效的媒体、未适配的文件内容、其他工具类型或被明确关闭的能力仍报错，不会悄悄删除用户消息或绕过能力开关。仅提供被忽略的 `prompt`/`conversation` 不能替代 `model`/`input`。返回字段描述实际行为：`background=false`、`truncation=disabled`、`temperature/top_p/max_output_tokens=null`。JSON 与 SSE 采用相同规则。

## 参数能力边界

下表以 A 方案的原生适配为基准，单独列出 B 方案处理不同的参数。API Key 直连由上游校验和执行。

| 参数 | 当前行为 |
| --- | --- |
| `model`、`input`、`instructions` | 经鉴权、消息校验和转换交给原生后端；输入类型受本文限制 |
| `reasoning.effort/summary`、`text.verbosity` | 原生配置/轮次参数，已覆盖参数映射测试 |
| 数字 `reasoning.effort` | 顶层或 `configuration_update` 可传无符号 64 位整数或相应十进制字符串。以 `2048` 和 `"2048"` 为例，两者使用同一模型目录标识。A 方案的原生 RPC 使用字符串，B 方案的 HTTP 和 WebSocket 使用数字。生成前检查当前模型是否声明了该档位。显式压缩需要当前账户和路由的有效目录，并按实际生效的强度发送。负数、浮点数和溢出值不能作为数字档位。API Key 直连保留原始表示 |
| `persistent` 和新增的 `reasoning.effort` | 扩展值限 1–64 个 ASCII 字符，以字母或数字开头，其余可含字母、数字、点、下划线和连字符。原生线路在提交轮次或工具结果前检查当前后端 `model/list` 的 `supportedReasoningEfforts`。模型未声明时返回 `REASONING_EFFORT_UNAVAILABLE`。官方客户端也可发送已展开的持续任务上下文和 `disabled`，中转站保留这种输入，避免重复注入。API Key 直连保留原始参数。模型和账户的实际能力由上游决定 |
| `reasoning.context: "all_turns"` | 推理强度采用完整历史中最后一条 `configuration_update.reasoning.effort`，没有更新则使用顶层 `effort`，二者均未指定时遵循[各线路的默认强度规则](#原生账户的参数与工具适配)。普通请求仍优先使用显式顶层 `effort` |
| `text.format.type=text/json_schema` | 普通输出 / 原生 `outputSchema`。已识别的 [Guardian 审批输出](#guardian-审批输出)还会在交付前校验 |
| `text.format.type=json_object` | 适配层指令与 JSON 对象校验；不提供逐 token 正文，不伪造原生 JSON mode |
| `service_tier` | 支持 auto/default/flex/fast/priority/ultrafast；default 使用标准速度、auto 继承原生配置。显式 ultrafast 在发送 turn 或回答工具回调前检查当前原生进程的模型目录；未声明时返回 SERVICE_TIER_UNAVAILABLE，不静默降速。目录声明不代替上游账户授权或实际计费等级 |
| `stream`、`store`、`previous_response_id`、`metadata` | 中转站实现 SSE 和同一 WebSocket 内的历史续接；store=true 被忽略，响应返回 store=false；metadata 仅随响应返回 |
| `tools`、`tool_choice` | 支持函数、命名空间、custom、客户端操作、搜索、生图和 input.additional_tools。auto/none 保持原语义。required 校验至少一次调用，指定工具时只注册唯一匹配项，未声明或有歧义时拒绝。未知选择仍回退 auto |
| `web_search.search_context_size/filters/user_location/external_web_access` | 映射到独立原生线程：搜索上下文 low/medium/high、最多 100 个允许域名、approximate 位置及实时访问布尔值；false 使用 cached，默认 live。账户位置策略优先；参数改变会重建线程，避免继承旧限制。生图工具选项仍未映射 |
| `parallel_tool_calls` | false 限制每条响应最多一个客户端调用，true 允许多个。true 不向开发者指令追加并行提示，由原生程序决定实际并行调度。Responses Lite 已将该值设为 false 时，Bridge 不再追加串行提示，仍会拒绝交付额外调用。工具为空或禁用时不追加并行或串行提示。开启缓存优化且合并历史后的工具目录为空时，切换此参数不会单独触发线程重建。已声明工具时仍校验该参数，即使 `tool_choice=none` |
| `include` | B 方案独立 OAuth 支持显式请求 `output.encrypted_content`，同时请求 `reasoning.encrypted_content`。A 方案忽略选择列表，保留支持的输出及加密推理历史 |
| `background`、`truncation` | 忽略，实际为 false / disabled，不提供后台任务或自动截断 |
| `stream_options` | 忽略；适配层 SSE 当前不生成混淆填充 |
| `max_output_tokens` | B 方案独立 OAuth 生成拒绝非空值。A 方案和 SIWC 忽略此字段，无法限制生成长度 |
| `temperature`、`top_p`、`top_logprobs` | 忽略，不控制原生采样 |
| `prompt`、`conversation` | 原生适配路径忽略，不加载模板或 Conversations |
| `context_management` | B 方案独立 OAuth 生成拒绝非空配置。A 方案和 SIWC 忽略。API Key 直连交给上游处理，见下文 |
| `prompt_cache_key` | 普通原生生成将它用于本地账户亲和及辅助区分分支。[显式压缩](RESPONSES-COMPATIBILITY.md#压缩与终态)默认要求缓存提示与逻辑身份一致。在空闲和待答工具线程中精确匹配唯一线程时沿用其原生缓存键、会话和窗口标识。待答工具须完整配对。共享父会话缓存键的子线程还需核对独立的线程和分支身份。关闭优化时忽略 |
| `prompt_cache_retention` | 忽略，不能控制原生或上游保留策略；不代表关闭缓存 |
| `prompt_cache_options`、`prompt_cache_breakpoint` | 原生 app-server 线路在发出 turn 前返回 HTTP 400／`INVALID_INPUT`（WebSocket 返回同码错误事件）。API Key 直连将字段交给上游，是否支持由上游决定 |
| `safety_identifier`、`user` | 忽略，不更改原生安全标识 |
| `client_metadata` | 优化开启时先提取本地会话、线程和父线程身份；普通推理只传递 `x-codex-turn-metadata` 中的 `request_kind="turn"`，不转发自定义标签 |
| `max_tool_calls` | 忽略 |
| function `strict=true` | 交付前按 JSON Schema 校验参数。校验器只解析本地 Schema，禁止读取文件或远程引用。原生生成阶段没有强制解码开关 |
| 未知顶层参数、已支持配置对象中的未知选项 | 忽略；不影响保留的参数、消息、metadata 或 JSON Schema 内容 |
| 内嵌音频 | user 消息和工具结果支持 `input_audio.audio_url`，原生模型须声明 audio |
| [视频按需读取](#客户端按需读取视频) | `video_read` 和 `input_video_reference` 支持 `execution: "client"`。原生动态工具请求元数据、带时间戳的画面和音轨 |
| 原始视频文件、通用文件、远程媒体、其他托管工具 | 原生适配拒绝。视频工具可返回图片和音频 |

`python scripts/probe_native_response_options.py` 在独立原生进程和临时配置中连接本机模拟上游，记录实际发送的参数到 `.cache/native-response-options.json`，不读取真实凭据、不调用真实模型。`native_responses` 集成测试进一步覆盖 JSON 对象、verbosity/service tier 和工具图片数组的实际原生链路。

`python scripts/probe_native_search_tiers.py` 使用隔离的官方 app-server、合成凭据和 localhost 上游，核对实际搜索请求中的域名、位置、上下文大小及实时访问设置，并检查下一个独立线程恢复默认值。测试目录专门声明 Ultrafast，以验证等级传递；不证明真实账户拥有权限或速度提升。成功运行产生 4 次合成模型请求和 2 次合成搜索请求，报告位于 `.cache/native-search-tiers.json`。

管理 API 的账户能力目录保留模型 `serviceTiers` 和 `defaultServiceTier`，未知元数据返回 null，不虚构默认等级。前端类型由 `web/contracts/admin.ts` 推导，并由 `pnpm test:contracts` 验证真实 Rust 响应。调用方 Key 的强制快速模式仍按既有策略覆盖为 `fast`。API Key 直连按生效值原样发送。原生账户将 `fast` 转为 `priority`，适用于普通推理、`/v1/responses/compact` 以及通过 `/v1/responses` 触发的自动和手动压缩。

工具结果支持可选 name/namespace，并校验其与对应 call_id 的身份一致。官方 code-mode 的具名 functions.exec notify() 补充输出按顺序保留，既不提前完成调用，也不重新打开已经完成的调用；普通最终结果仍须唯一匹配。

原生请求详情的 parameterHandling 只记录字段路径、处理方式及原因，不记录参数值，也不向标准 SSE 插入警告事件。原生 Responses 的 HTTP 和 WebSocket 入口从 `client_metadata["x-codex-turn-metadata"]` 的 JSON 字符串识别普通轮次。仅当 `request_kind` 精确等于 `"turn"` 时，中转站才向原生程序传入 `{"request_kind":"turn"}`。客户端提供的 `user_id`、邮箱、设备标识、`root_turn_id` 和其他自定义标签均不转发。安装和会话标识由原生进程管理，不同对话保留各自的线程。

`access_programs.cyber` 映射到原生 cyberAccessProgram；原生只向 OpenAI 提供方发送，原生进程自身使用 API Key 认证时还受其功能开关约束。此处指原生进程的认证方式，不是管理台 API Key 直连账户；授权是否可用由上游决定。

### 如何理解参数兼容说明

管理台的“参数兼容说明（N 项）”展示原生适配记录到的参数处理差异，N 是说明条目数，不是失败次数。“已忽略”表示该参数不能控制下游行为；“适配”表示通过转换实现部分语义，不保证与直接调用完全一致。这些说明本身不表示请求失败，也不保证请求成功，需结合请求状态、错误码和客户端工具结果判断。以下解释针对原生路径；API Key 直连没有这些原生过滤提示，也不能据此推断上游一定支持所有字段。

- 适配器保留原生返回的受支持条目，无法补出上游未提供的数据。B 方案的加密输出和 Lite 工具历史见[桌面请求兼容与隐私边界](../experiments/official-transport/README.md#桌面请求兼容与隐私边界)。普通 HTTP 续聊仍需客户端回传历史。
- **工具并行**：响应回显调用方开关，省略时默认 true。false 时会阻止第二个客户端调用并返回失败。模型漏调必选工具、选择未注册工具或严格参数校验失败时也会报告失败，不自动重放模型请求。客户端应检查响应终态再执行工具。
- **缓存与速度**：`prompt_cache_key` 用于本地选路及辅助区分分支。实际命中以原生报告的缓存读取 Token 为准，可查看管理台或 `usage.input_tokens_details.cached_tokens`。原生报告的缓存写入量单独返回为同级 `cache_write_tokens`，不计入命中。未报告时保留未知。管理台统计和普通 SDK 的 `usage` 按本次请求中的模型步骤累计。没有新模型输出时，相同响应 ID 和用量的重复完成通知只计一次。执行托管工具后出现新的模型输出时，即使上游复用响应 ID，也累计新步骤的用量。需要显式缓存断点的调用方可选择确认支持该参数的 API Key 直连。用 `node scripts/cargo-with-memory.mjs test --locked --test responses_api --test api_key_upstreams` 验证原生拒绝和直连字段保留，测试使用本地合成上游。
- **Codex 上下文用量**。A 方案识别到 `request_kind="turn"` 后，在客户端与执行线程历史一致时，成功响应的 `usage` 使用最后一次生成的实际用量。线程内部压缩后，客户端仍持有旧历史。本轮和沿用同一压缩检查点的后续成功响应返回 `usage: null`，避免把较小的线程用量写成整段客户端历史的长度。Codex 可以从上一次可信用量起估算新增历史，达到自身阈值后通过 HTTP 请求压缩。管理台仍累计上游实际报告的压缩和生成用量。失败、未完成、普通 SDK、客户端显式压缩、B 方案和 API Key 直连沿用各自的用量规则。
- **元数据与追踪**：原生上游无法通过客户端自定义标签关联请求。上述过滤仅作用于请求级元数据，不清理输入正文、历史条目或工具参数中的信息。API Key 直连仍保留客户端元数据。中转站本地识别子代理标记是独立逻辑，可识别的字段范围不等于转发范围，见[子代理请求标记](OPERATIONS.md#子代理请求标记)。
- **custom 工具与 grammar**：工具仍可调用，原始输入文本交给客户端执行；grammar 仅作为工具说明，不提供约束解码。客户端仍需处理格式或解析失败，不能把出现该提示当作已经发生工具错误。所有 custom 声明都会记录这项适配说明，即使没有设置 grammar。

例如 `input[0].tools[0].tools[0]` 和 `input[16].tools[0].tools[0]` 表示请求历史中两个位置上的工具声明（索引从 0 开始），可来自 `additional_tools` 或 `tool_search_output`。相同工具在历史中多次声明时可以出现多项说明；路径本身不表示消息被丢弃或工具执行失败。

实现依据：[参数诊断与过滤](../crates/relay/src/responses/compatibility.rs)、[custom 工具转换](../crates/relay/src/responses/tool_catalog/registration.rs)、[客户端调用事件](../crates/relay/src/responses/events/calls.rs)和[响应字段与事件](../crates/relay/src/responses/events.rs)。

### context_management 与直接转发

官方 `context_management` 的 `compaction` 条目用于在正常 Responses 生成中按 `compact_threshold` 触发上游压缩，输出包含供后续会话使用的不透明压缩条目，不需要客户端另行调用 `/responses/compact`。语义以[官方压缩说明](https://developers.openai.com/api/docs/guides/compaction)为准。

| 账户执行路径 | 当前行为 | 能否保留上游参数语义 |
| --- | --- | --- |
| API Key 直连 | 在原生 `Request::parse` 之前分流；HTTP/SSE、上游 WS 优先及下游 WebSocket 桥接均保留 `context_management`，压缩条目及扩展字段随上游响应返回 | 可以传递该语义；实际阈值计数、触发和压缩由上游实现，仍需上游支持 |
| B 方案独立 Codex OAuth | 普通生成拒绝非空配置。客户端可以另行发起显式压缩 | 不支持自动阈值 |
| A 方案原生账户 | 普通生成通过官方 app-server RPC 执行并忽略该字段，自动压缩由原生配置控制 | 原生 `model_auto_compact_token_limit` 不能完整表达该参数 |
| SIWC | 普通生成忽略该字段，显式压缩使用独立接口 | 不支持自动阈值 |

需要上游原生语义时，可在“添加账户 → API Key”配置支持该参数的 Responses 服务，并为调用方使用仅包含相应 API Key 账户的分组。混合分组的首次请求仍可能选中原生账户，不能仅靠请求带有 `context_management` 保证走直连。例：

```json
{
  "model": "<上游支持的模型>",
  "input": "<消息或完整历史>",
  "store": false,
  "context_management": [{"type": "compaction", "compact_threshold": 200000}]
}
```

`200000` 只是示例，不是所有模型的推荐阈值。完整历史续聊应原样保留上游压缩条目；响应 ID 和加密历史仍受调用方 Key、分组、账户、模型及提供方绑定约束。API Key 路径不把压缩结果转换成原生函数工具，也不在中转站估算该阈值。直连指模型请求由中转站 HTTP/WebSocket 客户端发送，不能再称其网络连接由官方 app-server 持有。

原生映射复验入口是 `python scripts/probe_native_context_management.py`：使用隔离配置和模拟上游，对比字段是否进入上游请求、原生阈值的触发时机，以及压缩条目是否通过 RPC 返回。只设置原生自动压缩阈值不能替代完整的 `context_management` 语义；升级原生程序后应按实际行为重新核对。报告写入 `.cache/native-context-management-probe.json`，无需真实凭据或模型用量。

原生自动压缩后的线程续用验收使用 `python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --compaction-only`；加上 `--compaction-position after` 验证轮次结束后的压缩。安装版 app-server 连接本地模拟上游，验证 Codex 连续两轮不因累计用量重复压缩、管理台统计完整，以及多次压缩后的 JSON/SSE 和 WebSocket 续聊、并行工具回调、线程及缓存身份、压缩后前缀、历史编辑和跨 Key／逻辑线程隔离。配置阈值仅用于隔离测试触发原生压缩，不是对外 `context_management` 参数映射，也不使用模拟缓存数值宣称真实命中率改善。

显式压缩和普通生成的自动阈值是两项独立能力。请求发出后不自动切换执行路径。

原生显式压缩遇到上游 HTTP 429 时，先按结构化错误区分账户额度与专项限制。普通限流时，当前账户按有效的 `Retry-After` 进入冷却，非流式 HTTP 响应也返回以秒计的等待时间。缺失或无效时沿用账户的默认退避。等待期只约束后续请求，已发送的压缩请求不会由中转自动重放。

`api_key_upstreams` 回归覆盖参数保留、JSON/SSE/WS 压缩条目及扩展字段返回、压缩历史回放。这证明中转链路保留上游结果，不证明真实提供方按阈值执行了压缩；后者需对选定账户和模型另行验收。

## 保存、容量与生命周期

两条路径默认只持久化响应归属、加密条目指纹与请求统计，不保存完整响应正文。启用[请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)后，新请求的客户端正文及响应内容会限长保存到 SQLite 请求记录；这些记录供管理员排查，不用于 Responses 查询或续聊恢复。失败诊断记录的是脱敏、限长且省略请求原文的快照，不能作为会话正文恢复来源。API Key 直连的 store、查询/删除和续接行为见[API Key 直连行为](#api-key-直连行为)。Responses 直连和原生线路共用[请求体大小上限](CLIENT-ACCESS.md#请求体大小上限)，直连上游的响应和 SSE 事件不受此选项限制。

**以下保存、缓存和原生历史预算规则仅针对原生适配路径。** `store` 省略、null、false 或 true 均正常处理，响应始终返回 `store:false`；显式 true 的保存要求被忽略。参数处理记录仅标明该选项被忽略，不记录正文。HTTP 查询/删除响应返回 404，HTTP 按 previous_response_id 续接也返回 404；客户端应保留并回传完整历史。

同一 WebSocket 连接内仍支持 previous_response_id 增量续聊。正文仅在该连接的内存缓存及原生执行线程中临时保留，连接缓存关闭后释放；断线重连或服务重启后应省略 previous_response_id 并完整回放。原生线程缓存的独立生命周期见上文。

完整普通文字历史不因消息 ID 而强制绑定账户；原生账户使用软亲和维持选路，原账户不可用时可重新调度。工具和加密条目默认沿用已有绑定，原生线程和工具回调仍须通过完整归属及上下文校验。

**原账户不可用时的续聊**

每次请求准入前，中转站检查原账户是否暂停，并按调度器对当前模型的判断检查额度阻塞、限流冷却、故障恢复及账户或模型隔离。原账户暂时无法接单时，如果当前 Key 仍有权使用原账户和模型、路由身份未变且历史可独立提交，中转站按现有分组优先级、模型授权、能力和容量重新选择账户。普通并发占满仍按原绑定排队。单次会话预算耗尽不会触发账户切换。冷却期结束后，允许原账户执行恢复探测时仍优先沿用原绑定。

触发限流或额度耗尽的请求会把错误返回客户端，客户端后续提交的完整请求才会重新选路。发送前再次检查原路由的授权与身份。原生 WebSocket 可以使用同一连接、同一 Key 缓存的完整历史，仍只选原生账户。确认接受后才更新实际提交的加密输入绑定，并解除本次回传的完整工具条目对旧账户的限制。拒绝、取消或断流时不自动重发。

工具调用须同时提供调用参数和对应结果。直连上游的后台请求、预热请求及使用托管提示词或会话的请求不能这样切换。依赖上游的 `previous_response_id`、`item_reference`、尚未返回结果的工具、托管状态和无法确认完整性的历史不能这样切换。切换不会转移原生线程、工具回调或旧响应 ID 的归属。

**跨账户的加密推理**

客户端仍应回传完整历史。普通续聊出现多个来源时，先检查压缩摘要、工具等必须保留的条目。若这些条目只绑定一个账户，优先使用该账户；若只有加密推理有绑定，优先使用最后一条有绑定的推理所属账户。原账户不可用时按上述规则重新调度。所有来源都必须通过当前授权与路由身份检查。

确定目标账户后，原生和 API Key 直连只在发往上游的输入中省略确认属于其他账户、未被引用且带非空 `encrypted_content` 的 `reasoning` 条目。同账户及归属未知的推理、纯明文推理、消息正文、工具记录和压缩摘要保留。其他条目仍使用同一密文时也不省略。省略的推理不转移归属，不修改客户端历史或原生线程的完整历史匹配依据。仍需多个账户的普通请求返回 `RESPONSE_CHAIN_MISMATCH`。

**压缩混合账户的历史**

显式压缩支持 `POST /v1/responses/compact`、`/v1/responses` 输入末尾唯一的 `compaction_trigger`，以及通过 `x-codex-turn-metadata` HTTP 头或 `client_metadata["x-codex-turn-metadata"]` 标记的压缩。元数据为不超过 16 KiB 的 JSON 字符串，包含 `{"request_kind":"compaction"}`。仅用元数据时需要非空输入数组和独立请求，不接受互相矛盾的标记。WebSocket 按帧识别，不继承握手中的压缩标记。仅设置 `context_management` 或回传旧压缩摘要不会触发显式压缩。

原生显式压缩不向上游发送顶层 `metadata`，也不复制客户端的 `client_metadata`。中转站按当前请求和会话重新生成协议标识，仅采用已识别的压缩触发方式、原因、阶段、策略及适用的窗口编号，详见[压缩与终态](RESPONSES-COMPATIBILITY.md#压缩与终态)。

多账户历史须能独立提交，所有来源均须通过当前 Key、模型授权及路由身份校验。工具调用与结果须配对，不能依赖上游 ID、托管状态或待答回调。直连 `/v1/responses` 的混合历史仅用元数据标记压缩时，出站补入唯一的末尾 `compaction_trigger`。按上述规则过滤旧推理后只提交一次，保留的密文能否被接受由上游判断。成功后仅新生成的压缩条目绑定压缩账户。原历史和旧引用仍归原账户，续聊应使用新的压缩条目替换已压缩的历史。失败、取消或断流不会触发自动重发。

SQLite 中的续聊绑定只保存条目指纹及 Key/分组/账户/提供方/模型绑定和有效期，不保存原始加密内容、输入消息或模型回复；请求原文调试另按上文开关控制。指纹绑定每次写入或续期后保留 15 天。有效续聊每次都校验权限和归属，同一绑定距离上次写入不足 1 小时则跳过重复续期。从最后一次有效续聊算起，实际保留时间可能比 15 天短，差值小于 1 小时。已有记录在下次写入或续期前沿用原到期时间。服务重启后，客户端回传完整历史仍可通过有效指纹找到原账户。当前 Key、分组及模型下查不到有效绑定时（例如账户重新导入、绑定过期或历史来自其他调用作用域），完整历史按新请求正常调度，由上游判断是否接受其中的加密内容；成功或有效的不完整响应会为已接受的加密输入及输出建立当前作用域的绑定。持久化绑定不跨 Key、分组或模型使用；存活的原生线程、工具回调及连接内存历史可在同一 Key 改分组后继续使用，但必须通过当前账户及模型授权检查，也不会在请求发出后自动切换账户重放。原路由身份已改变时返回 `RESPONSE_CHAIN_MISMATCH`。

同一 Key、分组和模型共用一份授权范围记录，同一账户与提供方摘要共用一份路由记录。每条历史指纹占用 57 字节逻辑预算，包含类型、完整的 32 字节摘要、范围与路由编号、到期时间。共享记录单独计入预算，最后一条关联指纹被清理后一起释放。普通消息和推理条目内联回传时跳过 ID 摘要计算。输出条目仍可被后续请求单独引用，因此保存其 ID 指纹。上游响应 ID 和搜索会话保留各自所需的路由信息。管理台显示的已用量是有效绑定的逻辑大小，预算上限不会预占内存或磁盘。过期绑定清理后，SQLite 可以复用释放的空间，数据库文件不会因此自动缩小。

绑定元数据的逻辑预算默认 1 GiB，通过 `BRIDGE_RESPONSE_BINDING_BYTES` 设置（至少 1 MiB）。达到上限先清理过期绑定，仍不足时跳过本次响应绑定保存，保留已经完成的模型回复；已有绑定不被部分覆盖。依赖新响应 ID 的查询或续接可能不可用，客户端应保留完整历史。鉴权、账户或路由冲突及真实数据库读写错误仍会报错；搜索在发送前建立引用会话绑定的容量检查不变。该预算仅统计绑定元数据，不含 SQLite 空闲页、索引和 WAL。`/api/operations` 的 `responseBindings` 中，`count` 为全部有效持久绑定数，`historyCount` 为其中的历史指纹数。`sessionCount` 单独统计有明确身份的原生会话内存绑定，`lookups` 按加密内容、条目 ID、引用别名汇总首次选路查询和命中次数。会话数与命中统计在服务重启时清零。`bodiesStored` 为 false。

数据库不创建正文历史表。显式删除账户或密钥时清理当前绑定与连接缓存；程序不自动重建数据库。

同一 WebSocket 连接内，使用 `previous_response_id` 续聊时，同一 Key、模型和路由绑定下的响应共享未变化的历史前缀。从旧响应分叉不会改写已有记录。缓存额度仍按每条记录的完整历史、响应和默认参数的 JSON 大小计算，不代表实际内存占用。

Responses WebSocket 在全部流都无运行或排队请求时开始计算 1 小时空闲期，心跳不延长空闲期。连接建立已满一小时也不会中断进行中的请求。连接内已缓存的原生工具调用仍在等待结果，且回调期限晚于普通空闲或缓存期限时，连接和该记录可延长保留至回调期限。原生回调被领取、撤销或清理后，记录恢复原有到期判断。`BRIDGE_NATIVE_TOOL_WAIT_SECS=0` 仅取消原生回调的时间限制，连接和连接缓存仍按普通期限回收。

连接缓存最多 128 条 / 128 MiB，单条最多 96 MiB，普通记录 TTL 1 小时；优先淘汰旧记录并保护各流最新续接点。新响应超限或没有足够可淘汰记录时跳过缓存，保留已经完成的回复；无法按该响应 ID 续接时，客户端应完整回放历史。撤销 Key 或删除账户会同步失效相关连接缓存及绑定。

[请求体大小上限](CLIENT-ACCESS.md#请求体大小上限)默认为 128 MiB，支持自定义或按内存自动调整。该设置只检查客户端输入，不额外限制合并历史或累计输出。历史条目、输出条目和工具定义也不设额外数量上限。HTTP JSON 请求支持 `application/json` 和 `application/*+json`，媒体类型不区分大小写。支持 identity/gzip/zstd，不接受重复、叠加或无效的 Content-Encoding。大请求和压缩请求边读取边解析。中转站通过本机标准输入输出与原生 Responses 进程通信，按行收发 JSON，不设额外帧大小上限。历史通常按 8 MiB 分批注入，超过批次大小的单条文本、图文或工具结果会独立发送，保留消息边界和图文顺序。工具配置和历史可分块写入同一行。模型上下文窗口、原生自动压缩、上游限制及可用内存仍影响实际容量。[无输出超时](#原生传输与兼容范围)、断开连接或撤权时，中转站会清理对应轮次。停止实例时会回收所属进程树及临时数据。

本机配置实例与已启用接入的 OAuth 账户使用相同 Responses 适配，OAuth 接入方式见 [OAuth 账户](OAUTH-ACCOUNTS.md)。

协议依据：[官方 Responses 流式事件](https://developers.openai.com/api/reference/resources/responses/streaming-events)、[函数调用](https://developers.openai.com/api/docs/guides/function-calling)。

## 可选图片与扩展工具

本节的工具转换和媒体格式描述原生适配路径。API Key 直连仍受账户关闭项和排队容量限制，但具体输入格式、工具选项及输出由上游处理，不套用原生图片解码和工具选项剥离规则。

客户端 function/custom/namespace/MCP 工具默认可用；图片、音频、搜索、生图默认自动接入。配置好账户路由和调用方 Key 后即可请求，不需要专门验证或逐项启用。新鲜能力目录中声明支持的账户优先选用；目录未知、过期、原生升级、切换模型或服务重启均不构成拒绝请求的理由。实际不支持时返回原生程序或上游模型的真实失败，不伪造成功，也不默默移除能力。

“账户设置 → 高级能力 → 能力与原生版本”可手动关闭图片、音频、搜索或生图。管理 API：

- `POST /api/accounts/{id}/features`，`{revision, disabledFeatures:["imageInput"]}`，只关闭列出的可选能力；传空数组恢复全部自动接入。namespace 客户端工具属于基础能力，不能通过此开关关闭。
- `POST /api/accounts/{id}/features/verify`，`{feature:"imageInput"}`，仅在主动点击“运行诊断（可选）”时发送真实模型请求，消耗实际用量。诊断成功或失败均不修改能力开关。接口也接受 audioInput、namespacedTools、webSearch、imageGeneration；诊断证据保留模型、安装版本和时间。

能力策略使用 disabledFeatures，明确列出关闭的图片、音频、搜索或生图能力；features 只表示响应中的有效能力列表。普通 Responses API 请求无需这些管理参数。刷新目录、重启和诊断不会重新开启关闭项。Key 的模型授权、分组隔离、账户启停、额度、并发及历史绑定继续生效。

### 图片和音频处理

图片使用 user 消息中的 `{"type":"input_image","image_url":"data:image/png;base64,..."}`。支持 PNG、JPEG、WebP。中转站不另设单图字节数、图片总字节数或张数上限。仍校验 Base64、文件格式和完整解码，保留解码器的内存保护。不接收服务器文件路径或远程 URL。在途 `response.steer` 支持 user 文本、图片和音频。追加媒体时复核当前 Key、分组、账户开关和目标模型输入模态。A 以原生确认结果为准。B 在续发后按时间顺序保存已完成的输出和追加输入。

A 方案将最后一条能完整表达的新增用户消息交给官方 app-server 的 `turn/start.input`。支持单段和多段纯文本、内嵌图片、录音及混合输入，保留分段顺序和图片 `detail`。只有末项恰好是这条用户消息时才提取，末尾有配置变更或工具结果时保留整个输入顺序。仅有空白文本、没有新增输入的续聊仍按历史处理。官方后端决定图片缩放、最终精度和音频处理，使用 Responses Lite 时会移除 `detail`。中转不额外缩放图片或转码音频。

历史消息、带标识或注解的消息和已展开的视频帧继续通过 `thread/inject_items` 交给官方后端。单条消息或转换后的原生输入 JSON 超过 8 MiB 减 64 KiB，或其中的文本合计超过 1,048,576 个字符时，也走这条路径。两种路径只选一种，不会把同一条消息重复提交。正在等待的原生工具回调仍通过回调接口回复。

A 开启原生缓存优化后，WebSocket 客户端可以在首个模型输出前向活动响应发送一次 `response.steer`，追加一条只有一个非空文本段的 user 消息。中转站核对原生轮次、追加标识和实际写入的文本，确认本轮正常完成、没有工具调用及压缩检查点后，按“原始输入、追加消息、助手输出”的顺序匹配下一轮历史。使用同连接的 `previous_response_id` 时只发送新输入，手动回传完整历史时须保留追加消息。多次追加、追加媒体、已经输出或无法确认追加顺序时，下一轮按完整历史重建。

### 中断与断流后的续聊

下游断开 SSE 或 WebSocket 会立即触发取消。A 方案开启原生缓存优化时，清理期间会继续核对原生事件。如果确认该文字轮次已正常完成，或同时收到中断回执和对应的中断终态，可将线程留在原有预算内等待匹配。断流不会产生显式 `response.interrupt` 的成功回执，也不会触发模型请求重放。

用户直接提交的文字、图片和录音通过 `turn/start.input` 发送时，A 会按顺序核对写入原生历史的消息与对应的用户消息开始、完成事件。初始输入回显与生成中追加的 `turn/steer` 单独核对，缺失或内容不符时不保留中断线程。确认完整且满足上述终态条件时，中断后可带原历史和新消息继续。仅能通过历史注入的媒体输入或在途 `response.steer` 追加的媒体不适用此规则。

回传工具结果后，若生成文字时断流或收到 `response.interrupt`，A 会核对原生工具成功回执和写入历史的结果。工具结果可以包含文本、内嵌图片和音频。每个分段的类型、内容和顺序必须一致，图片[精度校验规则](NATIVE-CACHE-CAPABILITIES.md#能力对照)也适用于续聊。截图和安全确认、视频帧和音轨、命令及补丁结果也按原生收到的函数结果核对。工具结果之后追加的用户消息、开发者文本和代理消息须逐一确认。工具调用 ID、消息角色、客户端提供的消息 ID、顺序和正文均须与原生回传吻合。缺少回传、媒体有变化、出现额外原生命令状态或已发起新工具调用时，续聊会重建线程。

### 超时与续聊

A 方案开启原生缓存优化后，若中转站在等待首个有效输出时触发空闲超时，可在原有容量和空闲期限内保留线程。条件是中转站已核实输入和完整历史，同时收到原生中断回执及同一轮的 `interrupted` 终态。从本次提交到清理结束都不能有模型输出、新工具调用、新压缩或未经确认的上下文变更。已提交的工具结果须与原生完成事件和结果回显一致。超时请求仍按失败结算，释放活动占用，中转站不会自行再次请求模型。

客户端主动发起新请求时，若同一 Key 和会话在原账户上通过当前授权、完整参数及全部历史校验，即使没有追加用户输入，也可以在该线程开始新一轮。已写入原生历史的用户输入和工具结果不会重复提交。追加用户消息时仍遵循中断后的严格匹配规则。普通成功请求、手动停止和断流均不会获得原样重试资格。

若已产生部分输出、清理结果不确定或无法匹配，客户端重连时可能需要用完整历史重建线程。若重连请求不带 `previous_response_id`、以带唯一 ID 和非空密文的 `reasoning` 条目结尾，随后用户再次停止，确认中断后可保留这条重连线程。最后一轮须从用户文本开始，允许已完成的助手文本、推理、强度更新及配对的函数或自定义工具调用与纯文本结果。历史中有被省略的跨账户推理、存在未确认的原生工具活动或本次发生压缩时不保留。再次续聊时须保留原推理条目的 ID 和密文，并追加用户消息。此规则只保留新建的重连线程，不会恢复已经关闭的线程。

如果原生自动压缩已在此前的请求中确认完成，断流或明确中断后可以沿用原线程和压缩窗口，无需重新注入压缩前的历史。若在被中断的请求中或清理期间收到新的压缩事件，则不保留该线程。

重连时请携带完整历史和新增用户消息。若原生在断线时已写入一条完整回答，而客户端只收到片段或缺少该回答的 ID，中转站会按客户端历史重建。未完成的流式片段不计入可复用历史。仅切换为 WebSocket 不保证客户端发送中断请求，参见[客户端配置](CLIENT-ACCESS.md)和[复用边界](NATIVE-CACHE-CAPABILITIES.md#能力对照)。

namespace 工具格式为 `{"type":"namespace","name":"client","description":"...","tools":[{"type":"function","name":"echo","parameters":{"type":"object"},"strict":false}]}`。返回的 function_call 保留 namespace、name 和 call_id，调用方执行真实函数后回传 function_call_output。

搜索/生图分别使用 `{"type":"web_search"}`、`{"type":"image_generation"}`；搜索支持的参数见上方兼容表。A 方案的原生工具仅支持 `filters.allowed_domains`。顶层工具或历史 `additional_tools` 中的 `filters.blocked_domains` 如有非空列表或格式不正确，在发起推理前返回 HTTP 400。省略、`null` 或空列表表示没有排除限制。输出保留原生 web_search_call / image_generation_call、引用与 base64 结果。官方程序通过 `web.run` / `image_gen.imagegen` 执行时，中转站等待工具完成通知及对应结果，再转换为标准工具条目，不当作客户端函数。搜索来源 URL 写入 `action.sources`，原生回答中的引用标注原样保留；生图校验内联数据并保留 `revised_prompt`。原生网页搜索即使缺少状态字段，也会检查对应工具输出中的 HTTP 失败信息。独立搜索的任一子调用失败时整次搜索失败，不把上游诊断正文拼接到结果中。工具失败或结果不完整时返回失败，不自动重放；与客户端函数并行时也须等服务端工具完成。原生 `savedPath` 不用于读取文件或返回给调用方；原生程序自行管理生成图片，请求工作目录在所属进程退出后清理，不开放本地文件下载接口。桌面 `image_gen` 使用的独立 Images 接口见 [图片接口](IMAGES.md)；桌面独立搜索见下节。通用文件上传、实时语音、托管 MCP 与 file_search 不在此适配范围。

### 临时媒体文件

需要多次引用同一张图片、录音或文档时，使用同一客户端 Key 上传和请求。文件只保存在当前中转进程的内存中，按 Key 和上传时的分组隔离。中转在选路前将引用展开为内嵌内容，按展开后的大小检查请求上限，并按原有账户权限调度。共享原生账户不会接收外部文件 ID。

重复引用不会减少图片张数或音频时长的计入次数。上传图片和录音时，中转直接校验文件字节，只做一次 Base64 编码。A 和 B 可复用相同内容的校验结果，B 也可复用同一请求中相同缩放策略的图片及视频帧。B 在匹配的 WebSocket 续聊中只为新增部分准备媒体。中转不会根据客户端 UA 跳过内容检查。

```sh
curl "${BRIDGE_BASE_URL:-http://127.0.0.1:4317/v1}/files" -H "Authorization: Bearer $BRIDGE_API_KEY" \
  -F purpose=user_data -F 'file=@sample.wav;type=audio/wav'
```

- 将响应的 `id` 填入 user 消息、工具结果或在途追加消息，例如 `{"type":"input_audio","file_id":"file-relay-..."}` 或 `{"type":"input_image","file_id":"file-relay-..."}`。同一项只能使用一个来源。
- 文本可上传为 `text/plain`、`text/markdown`、`application/json` 等，使用 `purpose=user_data`。将 `{"type":"input_file","file_id":"file-relay-..."}` 放在 Responses 的 user 消息或客户端函数、custom 工具的结果数组中。单文件最多 16 MiB，展开后仍受请求体及模型上下文限制。原生 RPC 的 `fileId` 仅支持图片和音频。
- 对 user 消息中的中转文档，按引用顺序将文本放在该消息开头，逐行引用，区分文件内容和用户要求。不自动发送上传文件名、路径或本地 ID。其余部分的相对顺序不变。工具结果中的文档原位转换为 `input_text`，不加用户请求标题。此处理发生在选路前，使用本地 ID 的直连请求也会生效。客户端已经组装好的普通文本、图片和工具历史无需再次上传。
- `GET /v1/files/{id}` 查询元数据，`DELETE /v1/files/{id}` 删除附件。文件在一小时后过期，进程退出也会清空。删除只影响后续引用，已经提交的会话内容不受影响。
- `purpose` 支持 `user_data` 和 `vision`。图片限 PNG、JPEG、WebP，单张 4 MiB，音频单文件 16 MiB。编码后每个 Key 最多 64 份、48 MiB，进程总计最多 512 份、128 MiB。无权访问、已过期和已删除的 ID 都返回 404。

### PDF、Word 和 Excel

所有构建均支持直接上传 PDF、DOCX、XLSX。转换发生在选择账户前，A 和 B 共用，关闭 B 的传输开关不影响文档上传。

```sh
curl "${BRIDGE_BASE_URL:-http://127.0.0.1:4317/v1}/files" -H "Authorization: Bearer $BRIDGE_API_KEY" \
  -F purpose=user_data -F 'file=@report.pdf;type=application/pdf'
```

将返回的 `id` 放入 `{"type":"input_file","file_id":"file-relay-..."}`。中转站单独启动受限的解析子进程，提取结果按 `input_text` 发送。原文件不上传到模型提供方。单文件最多 16 MiB、提取文本最多 2 MiB，解析限时 12 秒。加密、无法提取文字或超限时返回错误。

- PDF 只提取文本层，不做 OCR，不保留图片与版式。混合页中的扫描内容可能缺失。
- DOCX 提取主体段落和表格文本，不含批注、页眉和页脚。XLSX 提取可见工作表的单元格坐标、值及公式文本，不计算公式。可见工作表中隐藏的行列也可能被读取，请先检查敏感内容。
- Office 压缩包最多 1024 项，单项展开最多 16 MiB、合计最多 32 MiB。XLSX 最多读取 20 万个单元格。旧格式 DOC、XLS 请先另存为新格式。

需要发送扫描件或保留 PDF 页面的视觉内容时，可用[本地文件示例](../examples/media_client.py)在客户端转换。先设置 `BRIDGE_API_KEY`，需要时设置 `BRIDGE_BASE_URL` 和 `BRIDGE_MODEL`。

```sh
python3 -m pip install pypdfium2 Pillow 'python-docx>=1.1' openpyxl
python3 examples/media_client.py slides.pdf "按页总结要点"
python3 examples/media_client.py scan.pdf "只核对所选页的表格" --pages 2,4-6
python3 examples/media_client.py report.docx "提取表格数据"
python3 examples/media_client.py prices.xlsx "按工作表汇总"
```

PDF 每页渲染为一张带页码说明的图片，需要模型支持视觉输入。`--pages` 从 1 开始，指定后只渲染并发送所选页，保留原页码。不指定时发送全部页面。每次最多 32 页、合计 16 MiB，超过限制或页码无效时停止。该选项属于客户端示例，不会让 `/v1/files` 自动执行 OCR。

DOCX 提取正文段落和表格，XLSX 读取可见工作表的单元格，包括公式文本，不执行公式。示例不会还原 Office 版式或嵌入图表，引用后的文本限制为 2 MiB。请先确认内容适合发送。中转站不读取客户端路径。运行 `python3 scripts/test_media_client.py` 可离线检查转换，PDF 测试另外需要 `reportlab`。

### 音频与视频工具输入

在 Codex 中选用支持音频的模型，例如 `gpt-6.3-astra`。如果客户端使用自定义模型目录，请确认对应条目的 `input_modalities` 含 `audio`。中转站的“账户设置 → 高级能力 → 能力与原生版本”列出账户目录声明的音频模型。内嵌音频默认开启，视频工具同时返回画面和声音时需允许 `imageInput` 与 `audioInput`。

`POST /v1/responses` 与 Responses WebSocket 使用相同内容格式。将示例中的省略号换成录音文件的完整 Base64。

```json
{
  "model": "gpt-6.3-astra",
  "input": [{
    "role": "user",
    "content": [
      {"type": "input_text", "text": "请总结这段录音。"},
      {"type": "input_audio", "audio_url": "data:audio/wav;base64,..."}
    ]
  }]
}
```

- A 和 B 支持 WAV、MP3、M4A、Ogg、WebM。Ogg 封装的 `audio/opus` 按 `audio/ogg` 发送。FLAC 和裸 AAC 在 Codex 请求提交前报错，请先转码。临时上传时通过文件头检查不表示目标模型支持该格式。API Key 直连仍取决于目标上游。正文包含媒体编码开销，受[请求体大小上限](CLIENT-ACCESS.md#请求体大小上限)约束。
- 内嵌录音会检查容器文件头、完整的 Base64 字符集与末尾填充。中转在这一步只解码开头和末尾，无需解码整段录音。
- A 在提交原生轮次或工具结果前检查当前进程的 `model/list`，包括续聊历史中的音频。目标模型未声明 `audio` 时返回 `INVALID_INPUT`，防止原生程序以省略提示替代录音。
- B 使用官方媒体库，单段录音限 20 分钟，无法探测时按 20 分钟计。按 24 kHz 单声道 PCM16 计算，历史音频合计不超过 64 MiB。超限时请分段或精简历史。B 要求同一账户、路由和模型最近一小时的有效能力目录包含 `audio`。目录缺失、过期或不支持时，B 在发送前返回 `CAPABILITY_UNAVAILABLE`，不切换到 A。
- 视频工具由客户端执行，按时间顺序回传 `input_text`、`input_image` 和 `input_audio`。中转保留 `function_call_output` 和 `custom_tool_call_output` 中的顺序及媒体数据。续接原生回调时分别转换为 `inputText`、`inputImage` 和 `inputAudio`。
- 原生入口不读取服务器文件路径、不下载远程媒体，也不直接解码整个视频。上游扩展 `input_video`、远程音频 URL 和第三方提供方的 `file_id` 仅可由已授权且支持对应格式的 API Key 直连上游处理。直连原始视频需同时允许图片和音频输入。

没有视频工具的客户端可使用[本地文件示例](../examples/media_client.py)。设置 `BRIDGE_API_KEY`，按需设置 `BRIDGE_BASE_URL`（默认 `http://127.0.0.1:4317/v1`）和 `BRIDGE_MODEL`（默认 `gpt-6.3-astra`）。视频及 WebM 输入需在客户端安装 `av` 和 `Pillow`。示例从首个视频流均匀抽取最多 12 张带时间标记的画面，有声音时附加第一条音轨，转换为 16 kHz 单声道 WAV。抽样可能漏掉短暂动作，长视频建议分段。

```sh
python3 examples/media_client.py meeting.wav "总结会议决议"
python3 -m pip install av Pillow
python3 examples/media_client.py demo.mp4 "按时间说明演示画面和讲解内容"
```

#### 客户端按需读取视频

原生账户支持 [Responses 视频理解协议](https://developers.openai.com/api/docs/guides/tools-video-understanding) 的客户端执行模式。视频保存在客户端。A 使用 app-server，B 通过客户端函数和工具结果传递视频请求与片段。客户端若已用普通函数工具返回视频片段，可继续使用原来的工具和回调。管理台“测试对话”的抽帧数量和时长限制仅适用于该测试窗口。

客户端在 `tools` 中声明一次 `video_read`，在用户消息中给每份视频分配 1 至 64 个 UTF-8 字节的 `video_id`。只允许读取对话中已引用的 ID。中转将引用和动态函数交给模型，并把模型发出的函数调用转换为下面两种 Responses 条目。

```json
{
  "model": "gpt-6.3-astra",
  "tools": [{"type": "video_read", "execution": "client"}],
  "input": [{
    "role": "user",
    "content": [
      {"type": "input_video_reference", "execution": "client", "video_id": "demo"},
      {"type": "input_text", "text": "请确认演示中第一次报错的时间和屏幕提示。"}
    ]
  }]
}
```

- 收到 `video_metadata_call` 后，回传 `video_metadata_call_output`。其 `output` 包含 `duration_seconds`、`width`、`height`、`source_fps` 和 `has_audio`。
- 收到 `video_read_call` 后，按 `modalities` 提取画面或音频。读取从 `start_seconds` 开始，到 `end_seconds` 或视频结束为止，不包含结束时刻。按 `frames.fps` 抽帧，指定 `crop` 和 `size` 时先裁剪后缩放。回传 `video_read_call_output`，设置 `execution: "client"` 和 `status: "completed"`。在 `output.frames` 中按时间严格递增排列 `timestamp_seconds` 与内嵌 JPEG/PNG 的 `image_url`。有音轨且请求音频时，`output.audio` 包含与请求相同的 `start_seconds` 和内嵌 WAV/M4A 的 `audio_url`。无法读取片段时可用简短的诊断字符串作为 `output`。

每项结果沿用原始 `call_id`，多项结果按调用顺序一起回传。保留相同模型和工具。HTTP 续聊回传完整输入和输出，保留调用 ID、时间、裁剪信息及已有的 `compression`。同一 WebSocket 可用 `previous_response_id` 追加结果。中转按实际收到的媒体检查账户权限，含音轨时校验映射后目标模型的音频能力。原生回调与历史重建都使用时间标记、图片和音频，原生程序没有公开帧间压缩控制。

原生账户无法读取 OpenAI Files API 托管的视频。`execution: "server"` 和托管视频 `file_id` 在原生路径返回 `INVALID_INPUT`，不会因视频协议自动切换直连账户或重发请求。中转站的 `/v1/files` 不接收原始视频。

### 桌面独立搜索

`POST /v1/alpha/search` 接受桌面原生 Search JSON：必需 `id`、`model`，以及 `commands` 对象或 `input` 上下文。原生账户的兼容请求通过官方会话调用 `web.run`，由原版程序发送搜索 HTTP。空对象 `reasoning: {}`、`settings.image_settings: null` 和 `settings.filters.blocked_domains: null` 与省略对应字段等效，不影响原生会话复用。非空 `reasoning`、实际的域名排除规则、图片搜索设置及其他不兼容的扩展字段在首请求发送前选择直连。API Key 账户和使用 B 方案的新搜索会话走直连。

原生账户通过 A 或 B 直接发送搜索 HTTP 请求时，使用按接入 Key、分组、账户、路由、模型和客户端搜索 `id` 隔离的上游 ID。上游回显该 ID 时，中转站将响应顶层 `id` 还原为客户端原值。搜索引用和加密结果保持原样。请求顶层和已识别的设置对象会过滤 `metadata`、`client_metadata` 及已知的调用方身份字段。查询、上下文、业务扩展字段和显式指定的搜索位置仍可传给上游。API Key 账户仍使用原始搜索 ID 和参数。

独立搜索的 `max_output_tokens` 控制搜索工具的输出预算。原生模式将 1 至 4294967295 的整数映射到线程设置 `tool_output_token_limit`，由 app-server 生成发给搜索接口的 `max_output_tokens`。省略或传入 `null` 时沿用原生默认值。其他值在新会话中走直连，保留原始参数。已绑定原生线程的搜索若要改动预算，请使用新的 `id`。

官方工具结果从原生工具输出提取 `output`、`results` 和引用，`transport=official-app-server-tool-turn`；不伪造原生未暴露的 `encrypted_output`。它增加文本模型调用，usage 统计原生文本推理。直连保留原始 `encrypted_output` 和未知字段。响应头 `x-codex-relay-upstream-transport` 标明 native-tools/direct-http。同一 id 的账户和传输模式在首个上游请求前固定，已执行失败不换路径重试。

独立搜索的 `settings.search_context_size`、`filters.allowed_domains`、`user_location` 分别映射到原生 `context_size`、`allowed_domains`、`location`；未指定搜索范围时使用 medium。未指定域名或位置时不额外发送空域名列表或仅有类型的位置对象。显式空域名列表、原生无法表达的设置或会继承账户本地域名及位置偏好的新请求在发送前选用直连。一个轮次内每次 `web.run` 都须有完成通知和对应结果，部分成功不算整轮成功。`usage` / `native_usage` 累加本轮每次模型响应的用量，不把线程累计值或最后一次调用值当作整轮用量。

A 方案为新搜索 `id` 选择路径时，论文检索 `literature_search_query`、子查询的 `domains`、包含完整网址的打开或查找操作，以及原生工具无法保留的扩展命令走直连。能否执行由上游决定。已绑定原生工具的搜索仍可打开或查找完整网址。遇到需要改走直连的命令时返回 HTTP 400，调用方需使用新的搜索 `id`。桌面对话可以继续使用。

显式指定操作时，中转站核对原生模型实际发出的每次 `web.run` 调用，允许同类操作按顺序分批。操作、次数、参数或 `response_length` 不符时，已完成的搜索结果会被丢弃，返回 HTTP 502（`UPSTREAM_INVALID_RESPONSE`）。这项检查不能撤回已发出的搜索。若上游本身返回错误，优先保留其错误分类。仅提供上下文时由模型选择命令。

原生搜索工具返回 HTTP 400 或 422 时，独立搜索接口和请求详情保留该状态，错误码为 `UPSTREAM_REQUEST_REJECTED`。仅从结构化错误中提取已知的搜索参数名作为 `error.param`，不转发上游错误原文或参数值。其他可识别的 HTTP 错误沿用上游错误分类，错误消息保留状态码。

原生搜索失败、超时或取消时，请求记录仍保留此前已经收到的模型用量；没有上游用量事件的部分保持未知，不估算、不重放。失败结果和清理是否确认分别记录。

官方搜索会话按 Key、分组、授权模型、账户、代理、参数及完整上下文隔离。同一会话串行执行，只有上下文相同或在原内容后追加时才复用存活线程。同一工作区、用户及登录代次下，令牌正常续期不会因到期时间变化使原生搜索会话失效。更换登录或更改有效配置仍须重新校验。绑定中只额外保存规范化搜索设置和输出预算的摘要。

桌面端只发送最近的对话片段。当用户消息从 A、B 滑到 B、C 时，原搜索 `id` 可以继续使用。中转站核对两个片段中 B 的完整消息，允许 B、C 之间包含助手回复。收到独立查询后，中转站在同一进程内确认旧搜索线程关闭，再创建新线程，仅传入本次片段。切换前若命令依赖旧引用，中转站返回 HTTP 409，原线程仍可在原上下文中使用。切换成功后请使用新结果的引用。

隔了多轮再搜索时，桌面端可能直接从 A、B 变为 C、D。若新片段由两条用户消息和可选的中间助手回复组成，两条用户消息均未出现在旧片段里，独立命令可在同一进程内另开一条线程。两组上下文和引用独立，同一个搜索 `id` 最多同时保留两条线程。跨线程引用、无法判断唯一续接目标或第三组无交叠片段返回 HTTP 409，不替换已有线程。已确认完成的搜索若结果校验失败，确认关闭该线程后可继续使用另一条线程。

原生工具进程可能因失败清理、空闲 120 秒、容量回收或重启而失效。桌面对话仍可继续使用原搜索 `id`。账户、模型、搜索设置和输出预算保持不变时，中转站可为下一次独立请求重新启动搜索工具。`commands` 须明确提供 `search_query`、`image_query` 或基于完整 HTTP(S) 地址的 `open`、`find`。`input` 可以省略、留空，也可以携带文本或对话消息。中转站保留这些上下文，已提交的调用不会自动重放。

恢复时仅提交上下文、携带旧工具调用记录或使用失效的 `ref_id` 会返回 HTTP 409（`SEARCH_SESSION_EXPIRED`）。恢复后请使用新响应中的引用。中转站为替换线程的 `turn…` 引用添加会话标识，发送后续原生工具请求前还原引用。更换搜索设置或预算时应使用新的 `id`。直连引用生命周期仍由上游决定。请求上限 32 MiB，独立搜索的原生工具输入另受中转站 8 MiB 预算限制；超限在首请求前选择直连。结果上限 64 MiB，等待上限 300 秒。

搜索会话 `id` 按 Key 和分组绑定账户、模型及提供方版本；后续引用继续使用原账户，不能静默切换账户。更换模型应使用新 `id`。数据库仅保存 ID 摘要和路由绑定，不保存搜索上下文与查询正文。Key 撤销或更换分组沿用原有绑定清理机制。

请求记录显示“网页搜索”，包括成功、上游失败、输入拒绝、取消及交付状态；错误详情保留 HTTP 状态与脱敏错误。已认证的未知 `/v1/*` 路径和错误方法显示“接口拒绝”，返回结构化 404/405 与 `x-request-id`，不再落入管理台静态文件处理器。无效 Key 仍只返回认证错误，不建立归属不明的业务记录。

搜索回归包括 `api_key_upstreams` 的 `standalone_search_*` 用例、`native_web_search` 安装版集成测试、`scripts/test_native_tools_relay.py` 的原生工具回归与 `web/tests/search-records.spec.ts`。`python scripts/test_images_api.py` 默认连接本地模拟上游，额外验证原生认证下的搜索、引用续接和失败记录，同时回归共用传输上的图片能力；不会发送真实搜索或真实生图。macOS 真实上游与便携包仍需在目标环境验收，不能用本地模拟通过代替。

`GET /v1/usage` 提供当前 Key 自助统计。`X-Request-ID` 可与管理界面的请求详情对应。仅当所需能力被可用账户的手动策略关闭时，调度返回 `CAPABILITY_UNAVAILABLE` 并列出能力及处理办法；没有启用路由返回 `INFERENCE_DISABLED`。不会因为缺少验证记录而拒绝，也不会静默改成纯文本请求。

工具待答期间允许在完整工具结果批次中附带合法的 `configuration_update`。配置项保留在历史中，最后一次强度设置须先通过原生 `turn/settings/update` 确认，再回答工具回调；缺失、重复或不匹配的工具结果仍拒绝续接。能力准入只检查工具声明与消息/工具结果中的媒体项，不扫描 JSON Schema、metadata 或函数参数中的示例数据。
