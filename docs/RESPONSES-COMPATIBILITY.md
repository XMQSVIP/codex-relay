# Codex 桌面与直接 API 接入

客户端共用调用方密钥和 `http(s)://主机:端口/v1`，执行路径由所选账户决定：

```text
桌面界面 → 桌面官方 app-server → 中转站 → 服务端官方 app-server → 模型
SDK/curl → 中转站 → 服务端官方 app-server → 模型
桌面或 SDK/curl → 中转站 → B 方案的独立 OAuth 或 SIWC 账户 → 模型
桌面或 SDK/curl → 中转站 → API Key 账户配置的上游 Responses 服务
```

SDK/curl 所在机器无需安装 Codex，不需要桌面会话或专有请求头。默认不限制 User-Agent，若管理员启用了[模型请求 UA 白名单](NETWORK-ACCESS.md#模型请求-ua-白名单)，客户端须符合相应规则。A 方案的普通生成使用 prepare 检测到的官方原版程序，由它持有模型 HTTP/TLS、WebSocket、代理、认证及内部自动压缩；显式压缩使用账户认证的 HTTP 传输。API Key 账户已有独立的直接转发路径，无需 app-server；下文的原生 RPC 映射与限制针对原生账户，API Key 路径差异见[context_management 与直接转发](RESPONSES.md#context_management-与直接转发)。

## 桌面配置

将 [配置片段](../examples/codex-desktop-relay.toml) 合并到**客户端**的 Codex 配置，设置 `CODEX_BRIDGE_API_KEY` 为控制台创建的调用方 Key，再重新启动桌面以读取环境变量。可关闭 `supports_websockets` 改用 HTTP/SSE；两者使用同一模型、Base URL 和 Key。

服务端账户的原生配置必须指向真实模型提供方。如果客户端与服务端在同一台机器，应使用服务端独立账户配置，避免修改桌面配置时同时改变服务端模型地址。接入检测及请求调度会检查自身监听地址、配置的公开地址和本地 DNS 别名，指回本中转站时返回 `RELAY_LOOP`。无法识别外部反向代理的任意多跳回环，部署时仍需检查代理拓扑。

桌面通常会提交 namespace 工具，默认直接可用。图片、音频、原生搜索、生图也默认自动接入，不要求验证记录、目录新鲜度或绑定默认模型；实际支持情况由原生程序和模型决定。账户“高级能力”允许显式关闭图片、音频、搜索、生图，此类策略导致拒绝时会列出具体能力。管理端使用 disabledFeatures 保存明确关闭项。动态 MCP/插件函数通过客户端工具目录传入并由客户端执行，不会启用服务器上的同名 MCP 插件。

## 普通 API 示例

[Python 工具循环](../examples/responses_client.py)、[JavaScript 工具循环](../examples/responses_client.mjs) 均在调用方执行业务工具。最小 curl 示例（Windows 用 `curl.exe`，参数引用规则按所用 shell 调整）：

```sh
curl "$BRIDGE_BASE_URL/responses" \
  -H "Authorization: Bearer $BRIDGE_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"gpt-6.1-sol","input":"你好","store":false}'
```

省略 stream 返回完整 JSON；加 `"stream":true` 返回 SSE。原生适配路径忽略 `store=true` 的保存要求，响应始终返回 `store:false`；其 HTTP 查询、删除和 previous_response_id 续接返回 404，多轮需回传完整历史，顶层 instructions/tools 不跨普通请求自动继承。保存在 input 中的工具目录属于历史，会随历史恢复。API Key 直连的存储、查询与续接交给上游处理。

## 原生 RPC 映射

| Responses 语义 | 中转站调用的原生协议 |
| --- | --- |
| 初始化 | 已检测版本的 `clientInfo`，`initialize` 确认后发 `initialized` |
| 指令、工具、线程 | `thread/start`，顶层 `instructions` → `developerInstructions`，`baseInstructions` 设为空；`dynamicTools` 由合并目录注册 |
| [临时附件](RESPONSES.md#临时媒体文件) | `/v1/files` 支持上传图片与音频、查看元数据及删除。引用按 Key 和分组隔离，在路由前转为内嵌数据 |
| [录音和视频工具](RESPONSES.md#音频与视频工具输入) | 用户录音以 `input_audio.audio_url` 注入。工具返回的画面和音轨按顺序映射为 `inputImage` 和 `inputAudio`，含音频时提交前校验当前模型的 `inputModalities` |
| [客户端视频读取](RESPONSES.md#客户端按需读取视频) | `video_read` 和 `input_video_reference` 的 client 模式映射到原生动态函数，支持元数据、按时间段读取、完整回放和 WebSocket 增量续接。原生账户不读取托管视频文件 |
| 历史及扩展输入 | 按顺序 `thread/inject_items`；按 RPC 字节预算分批 |
| 当前纯文本、图文及音频输入 | 末项是能完整映射的新增 user 消息时走 `turn/start.input`，保留顺序与图片精度参数。带额外字段或过大的消息整条注入历史，见[图片和音频处理](RESPONSES.md#图片和音频处理) |
| 模型生成 | `turn/start`；reasoning、service tier、JSON Schema 映射到原生轮次参数 |
| 已完成轮次的参数变化 | 同一 thread 的下一 turn 可调整强度、摘要、服务等级和 JSON Schema；省略覆盖值时恢复已确认默认值 |
| 已完成轮次的模型切换 | 完整历史和所有权匹配、显式提供 `reasoning.effort`，新模型在进程已净化目录内且模型默认摘要和串行工具提示规则兼容时，通过 `turn/start.model` 继续同一 thread；否则重建，缓存用量仍以上游报告为准 |
| 工具待答时的参数变化 | 开启 `step_model_switching`，校验整批结果后 `turn/settings/update`，确认 applied 才回复回调；只允许强度、摘要和服务等级 |
| 在途 user 文本、图片、音频 | `turn/steer`，携带 expectedTurnId；仅记录原生已确认的输入 |
| 客户端函数/custom/搜索 | 在真实上游响应边界向调用方返回全部工具调用；匹配等待状态时回复原生回调，其他情况按完整历史执行，不在中转站执行业务工具 |
| 断开、取消、撤权 | 共享取消 token、turn/interrupt 与拥有的进程树清理；不伪造成功 |
| 显式压缩 | 复用原生认证，以 HTTP 发送远程压缩；真实条目只经过内存 |
| 原生自动压缩后的续聊 | 将确认完成的原生压缩检查点与客户端历史指纹配对，后续只追加新输入或回复已验证的工具回调，保留同一线程；客户端改写旧历史仍重建 |

`additional_tools` 保留原始顺序，同名后续定义更新目录；namespace 增量按成员合并。`configuration_update` 保留在历史，最新 reasoning.effort 用于新轮次。`agent_message` 支持原生 input_text/encrypted_content。reasoning 支持官方 `content` 数组（`reasoning_text`/`text`）以及 summary、encrypted_content，并在原生输出转换后保留这些历史字段；compaction 及可识别的加密元数据按不透明值传递。未知语义 input 类型明确报错。

原生动态 RPC 只有 function/namespace。function/custom 的 `defer_loading` 映射到当前原生支持的 `deferLoading`；裸延迟工具通过内部命名空间适配，返回时恢复原始身份。custom 的注册采用字符串参数函数适配；返回时同时接受原生 `custom_tool_call` 和包装为 function_call 的结果，原样保留自由文本、call_id 和命名空间，不把代码当作 JSON 解析或在中转站执行。桌面通过 custom 代码工具调用 image_gen 时，代码交回桌面执行，下一轮接收真实工具结果和图片。客户端 `tool_search` 采用内部搜索函数适配，回传的 `tool_search_output.tools` 注册到后续工具目录。搜索调用 ID、执行位置、结果与工具顺序保留。原生保留 namespace 和 `mcp__` 名称使用稳定内部别名，返回时还原。`execution=server` 的历史搜索记录可回放，但注册新的服务端 tool_search 暂不支持。

第二层禁用工作区文档、宿主技能发现、shell、apps/plugins 等宿主执行能力，并把环境与工作区根设为空。原生仍可能注入权限/环境/工具上下文；内部线程 ID、原生元数据及请求头由第二层生成。自定义 grammar 作为说明传递，没有 grammar 约束解码；`json_object` 使用指令与最终 JSON 校验；`json_schema` 的严格性由原生 outputSchema 路径决定，不能独立控制 `strict=false`。已识别的 [Guardian 审批输出](RESPONSES.md#guardian-审批输出)在 RPC 出站时转成严格格式，返回时按客户端原始格式校验。

`access_programs.cyber` 映射到 turn/start.cyberAccessProgram。官方原生只为自身 OpenAI 提供方发送授权程序；API Key 模式还受原生功能开关约束，自定义提供方会省略该字段。中转站保留这项原生策略。普通原生推理从 `client_metadata["x-codex-turn-metadata"]` 中只向上游传递 `request_kind="turn"`。自定义标签不转发，顶层 `metadata` 仅随普通响应返回。请求详情记录参数处理结果（路径/方式/原因），不保存参数值。

请求详情中的“参数兼容说明”不等同于错误清单：`include` 不控制额外返回字段，`parallel_tool_calls` 不控制原生并行调度，`prompt_cache_key` 不控制原生缓存键；custom 的 grammar 也不保证生成格式。忽略缓存键不代表缓存关闭，工具声明出现适配提示不代表工具已经失败。各项对续聊、缓存、追踪和工具调用的实际影响见[如何理解参数兼容说明](RESPONSES.md#如何理解参数兼容说明)。

## WebSocket

连接 `/v1/responses`，提供相同 Bearer Key。消息直接包含请求字段：

```json
{"type":"response.create","model":"gpt-6.1-sol","input":"你好","store":false,"stream_id":"coding"}
```

- `generate:false` 预热只验证并保存输入/默认参数，返回空 completed 响应，不发模型推理。后续 previous_response_id 引用预热响应时可继承缺失参数；它不是上游 GPU 预热。
- 同一连接的响应可以通过 previous_response_id 续接；HTTP 查询仍返回 404。服务最多接受 32 个 Responses WebSocket 连接，每个连接缓存最多 128 条/128 MiB、每条响应及历史合计 96 MiB、普通记录 TTL 1 小时；淘汰旧记录并保护各流最新续接点。缺失返回 `previous_response_not_found`，客户端重新连接后应省略 previous_response_id 并完整回放。HTTP 查询/删除不暴露连接内缓存；客户端负责保留历史。
- 同一 Key 改分组不清空连接历史；后续 `response.create` 重新检查当前分组对账户与模型的授权，并按新分组准入和结算。原账户仍获授权时，可继续使用存活的原生线程和工具回调。`response.steer` 在入队和实际执行时复核该轮准入时的权限；换组后不能向按旧分组记账的在途轮次追加输入，新轮次须重新准入。
- `stream_id` 可省略，或为 1–256 个字母、数字、`_-.`。最多同时使用 32 个命名流和一个默认流。命名流满时，新名称可以替换最早完成且没有排队请求的空闲流。被替换的流解除最新响应的淘汰保护，仍在连接缓存中的响应可按 ID 续接。每个流 FIFO，不同流共用账户/Key/全局并发调度。待处理队列最多 64 项，按 64 MiB 预算排队。空队列可以接受单条超出预算的请求，在它出队前暂停接纳其他排队请求。
- `response.steer` 包含同一 stream_id、可选匹配的 response_id、user 文本、图片或音频 input。A 转为 `turn/steer`。B 按[生成中追加输入](../experiments/official-transport/README.md#生成中追加输入)排队，收到可续发的终态后继续。工具回调结果仍按原调用标识配对。
- `response.interrupt` 必须包含 response_id 和 `mode:"discard_partial_items"`，可选 stream_id 必须匹配。A 由第二层 turn/interrupt 确认，B 由上游 WebSocket 确认。成功后发 response.interrupt.accepted；失败发 response.interrupt.failed，重复已接受的中断幂等。原生实际中断产生 response.incomplete，incomplete_details.reason 为 interrupted，只将完整条目加入续接历史；用量缺失时为 null。正常完成与中断竞争以实际终态为准。中断不关闭连接，其他流继续工作。
- `response.create` 可带 `event_id`，最长 256 字节。同一连接最多保留 4,096 个 ID，包括排队和执行中的 ID。窗口内重复 ID 会被拒绝。窗口满时，新 ID 替换最早完成的 ID，已淘汰的 ID 再次提交会按新请求处理。不要依赖此窗口重试结果未知的请求。
- 连接空闲满 1 小时关闭。任一流有运行或排队请求时暂停计时，全部交付后重新计时，心跳不续期。仍在等待客户端工具结果的有限期原生回调可延长连接和对应缓存的保留时间，详见[保存与生命周期](RESPONSES.md#保存容量与生命周期)。每条消息重新鉴权，相关权限变更也会触发复核。关闭连接取消运行中的请求并丢弃排队请求，恢复需完整回放。

加密历史的持久化绑定按 Key、分组、账户、提供方和模型隔离，采用 15 天滑动有效期，同一绑定在 1 小时内合并续期。当前作用域有有效绑定时优先使用原账户。原账户暂停、额度阻塞、限流冷却或临时隔离时，只有原路由身份和授权仍有效、历史可独立提交，后续请求才能在发出前重新调度。普通并发满载时保留绑定。仅 ID 引用、仅保存在上游的响应和待答工具不能迁移。完整历史的所有来源仍须通过授权和路由校验。普通续聊可在出站时省略确认来自其他账户、未被引用的加密推理，原条目不改绑。压缩摘要和工具记录保留。仍有多个来源冲突时，只有显式压缩能合并历史，仅新生成的压缩条目绑定到压缩账户。普通续聊仍有冲突或原路由身份已改变时返回 `RESPONSE_CHAIN_MISMATCH`。查不到有效绑定时，客户端可提交完整历史，按新请求正常选路并由上游判断是否接受加密内容；成功或有效的不完整响应会为已接受的加密输入和输出建立当前作用域绑定。该路径不会恢复其他 Key 的线程、回调或连接历史，请求发出后也不自动换账户重放。持久化绑定与存活线程的区别见 [保存与生命周期](RESPONSES.md#保存容量与生命周期)。

新响应超过连接缓存预算，或没有足够可淘汰记录时，会跳过本次缓存并交付已经完成的回复；后续无法按该响应 ID 续接时，客户端应完整回放历史。连接缓存与响应绑定不提供正文查询服务；管理员显式开启[请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)时保存的请求记录另供排查。

## 压缩与终态

除专用端点和末尾唯一的 `compaction_trigger` 外，独立请求也可在 `x-codex-turn-metadata` 请求头或 `client_metadata` 的同名字段中传入 `{"request_kind":"compaction"}` 的 JSON 字符串。当 `compaction.implementation` 为 `responses` 时，客户端通过普通推理获取文本摘要，自动和手动触发都走本地摘要流程。请求头或正文任一处声明该模式时，中转站不凭元数据添加 `compaction_trigger`。`responses_compaction_v2` 和未指定实现的压缩标记仍按远程压缩处理。专用端点和显式控制项优先。标记冲突、预热、托管状态和空历史不能仅凭元数据识别为压缩。混合来源和出站过滤规则见 [保存、容量与生命周期](RESPONSES.md#保存容量与生命周期)。

[SIWC 实验账户](OAUTH-ACCOUNTS.md#使用-chatgpt-套餐siwc-实验)使用独立令牌，通过公共 HTTP 接口 `/responses/compact` 提交去掉压缩控制项的历史，保留有效的推理强度、缓存键及工具声明。不会向该接口传递 Codex 专属控制头或流式开关。是否获准由上游决定。

[B 方案独立 OAuth 账户](../experiments/official-transport/README.md)的流式 v2 压缩可以复用已完成生成的上游 WebSocket。只有密钥、分组、账户、连接归属、会话窗口、选项与完整输入输出历史均通过校验，且没有额外待提交内容时，才发送上一响应 ID 和压缩触发项。条件不满足时使用完整 HTTP 压缩。请求发出后不重放。

A 方案其余原生账户的显式压缩复用 `profiles/standalone.rs` 的账户认证、代理、槽位与取消清理，通过 HTTP 向官方 Responses 上游提交唯一的 `compaction_trigger`。正文和返回条目仅保存在请求内存，不创建压缩线程或 rollout；加密条目及其字段原样返回，不合成密文。上游失败或断线不重放请求，终态用量单独结算，未知缓存用量保持未知。

原生路径的显式压缩默认保留客户端明确给出的 `instructions` 和 `tools`，缺省时省略。中转站使用 app-server 提供的 UA 和来源，按当前请求生成追踪 ID，只从客户端的压缩元数据中取已识别的压缩选项和窗口编号。顶层 `metadata`、自定义轮次标签、客户端安装标识、内部功能头、路由提示和认证头不透传。远程压缩 v2 从请求头和正文的轮次元数据中提取已知的触发方式、原因、阶段和策略。自动压缩原因 `context_limit` 和 `context_window_exceeded` 按原值发送，触发信息冲突时不推断。`x-codex-exclude: tools,usage.attribution` 仅排除响应中的工具定义和用量归因，不移除请求工具或缓存用量。

启用原生缓存优化时，显式压缩可沿用当前逻辑会话的账户软亲和。调度仍优先校验加密历史绑定、当前授权和容量。匿名请求、身份冲突或仅有缓存提示时，不依靠历史前缀或父会话为压缩选路。压缩请求头和 `client_metadata` 使用按接入 Key、分组、账户、提供方路由、模型和逻辑会话隔离的标识。

A 方案默认只在客户端的 `prompt_cache_key` 与逻辑会话身份一致时发送缓存提示。若子线程的缓存键指向所属会话或父线程，生成与压缩必须各自提供相同的独立 `thread_id`、共享键及对应的分支信息。只有下述精确匹配成立时才沿用子线程的原生标识，不能凭父会话的键选用父线程或其他子线程。若同一 Key 和分组在该账户及路由下只有一个线程与模型、设置、工具目录和压缩前历史精确匹配，且没有内部压缩检查点，则 `prompt_cache_key`、`session-id`、`thread-id` 与该原生线程一致，窗口使用该线程的初始窗口，不采用客户端窗口编号。分支身份不明确、历史被编辑或需省略跨账户推理时不采用原生线程标识。空闲线程要求历史完全一致。等待工具结果的线程还要求固定工具目录、截至工具调用的完整历史一致，追加的结果能与所有待答调用逐项配对。回调尚未发布、已被领取、过期或失效时不沿用该线程的标识。匹配仅用于本次 HTTP 请求，不领取线程、不答复回调，也不替换历史。缓存读取量以上游报告的 `cached_tokens` 为准。

两种显式压缩入口都优先按请求和历史解析推理强度。缺省且无历史更新时，匹配只允许推理强度这一项留空，仍须校验推理摘要、服务等级、工具和其他参数。只有唯一匹配且上一轮为标准强度时才在出站副本中继承。多个候选即使其中一个使用默认强度也不猜测。明确指定的强度或历史更新不被继承值覆盖。

精确匹配且使用固定工具目录时，中转站按原生生成时的布局发送开发者指令、工具声明和配对调用。Responses Lite 的工具目录只在历史开头出现一次。仅在匹配的原生线程使用 Lite 且成功按该布局转换后，才发送 `x-openai-internal-codex-responses-lite: true`。动态工具、未识别的调用等不适合转换的历史沿用默认提交方式。走独立 HTTP 压缩后，原生线程仍含旧内容。客户端用摘要替换旧历史时，首轮按新历史重建，之后可增量续用。

A 方案在上述匹配通过后，仅在压缩出站副本中还原原生工具目录 ID，补齐已核实且无冲突的调用与结果 ID。建线程时经 `thread/inject_items` 注入的旧历史沿用当时的工具名称、助手回复状态和结果数组。仅对后续实时生成的条目应用 Lite 命名空间、回复展示字段和单段文本回调转换。

对能按唯一标识核对的实时输出，以原生 RPC 回显为准，区分字段缺省、`null` 和空数组，保留助手消息的 `annotations`、`logprobs`、推理条目的 `content` 以及调用的状态和默认命名空间。自定义工具参数的包装格式及被合并的 2 至 16 段纯文本，只有重建结果与原生摘要完全一致时才还原。每条线程最多保留 1,024 条助手消息和推理条目的格式信息，记录标识摘要、字段状态和必要的分段长度与校验摘要，不额外保存正文、密文或工具参数。这些信息不参与授权或线程匹配。

原生进程可能在新用户消息之前或确认输入后、模型输出前追加空命令会话状态。仅在消息内容、来源、轮次和位置均可确认时按原位置补入。出现在用户消息前的状态还要求完整核对该用户消息的原生回显。采用 OpenAI 条目来源信息的 Lite 线程还会对齐该状态和已回显工具结果的轮次与时间戳。客户端标签本身不能触发补入。尚未提交的工具结果、其他不透明字段、工具执行记录和用于续聊匹配的原始历史不受这一步影响。

A 方案对已匹配的原生线程通过 HTTP 压缩时，使用项目锁定的 `codex_api::ResponsesApiRequest` 确定顶层字段顺序，并使用官方推理、文本控制和 `codex_protocol::models::ResponseItem` 类型序列化能无损转换的值。历史逐项处理，不再为已匹配的原生回复预先删除完成状态或空的 `logprobs`。缺少唯一回显时保留助手消息已有字段。工具目录中的 JSON 参数结构及官方类型无法完整表示的扩展字段沿用兼容序列化。未提供的选项不会因构造官方类型而补入。客户端身份过滤和缓存键选择仍在序列化前完成。

服务日志里的[分段诊断](RESPONSES.md#压缩缓存诊断)核对的是压缩输入和原生 RPC 回显，无法据此确认上游缓存命中。独立 HTTP 压缩不能继承原生进程的 WebSocket 连接及其增量请求状态。

实时助手消息和函数调用的 `completed` 状态按原生输出还原。自定义工具转回函数时，仅当还原冒号后空格能使参数字符串的摘要与原生调用完全一致，才采用该格式。已核实的实时回调若在两端分别生成了 `fco_` 加 UUID 的结果标识，仅在客户端携带简单轮次和时间戳、原生回显可核对且标识无冲突时，才在压缩副本中采用原生标识和时间戳。上述处理不改变工具参数的值或配对用的 `call_id`。

客户端选择远程 v2 压缩时，自动和手动触发都需要拿到上游签发的加密条目。当前原生临时线程的 RPC 和 Hook 无法导出该条目，因此 A 方案只提交一次独立 HTTP 压缩请求，不会先在服务端执行 `thread/compact/start`。普通推理和线程内部压缩仍由官方 app-server 直接连接模型上游。详见[显式压缩验证](NATIVE-CACHE-CAPABILITIES.md#显式压缩验证)。

[显式压缩、独立图片和搜索共用的原生 HTTP 客户端](../crates/relay/src/codex_http.rs)在 macOS 默认使用系统 TLS，其他平台使用 rustls。设置了 `CODEX_CA_CERTIFICATE` 或 `SSL_CERT_FILE` 时使用 rustls 加载额外的 PEM 证书，前者优先，空值跳过，证书文件最大 1 MiB。所有路径均校验证书。支持流式解码 gzip 和 zstd 响应，解压后上限为 64 MiB。

`POST /v1/responses/compact` 返回 `response.compaction` 对象；普通 Responses 的 JSON/SSE 及 WebSocket `compaction_trigger` 返回 Responses 事件。加密条目沿用原有 Key、分组、模型、账户及路由代次绑定。普通生成与内部自动压缩仍由官方 app-server 执行。导出配置启用 `capabilities.remote_compaction = "v2"`；API Key 直连 compact 保持原行为。

原生账户的远程压缩使用 SSE 时，HTTP 200 只表示已开始传输。客户端需要收到 `response.output_item.done` 中的压缩条目和 `response.completed`。上游仅在完整 JSON 或完成事件中给出压缩条目时，中转站先用原条目补发条目事件。仅收到部分条目或 `[DONE]` 不算成功。

原生账户的压缩请求收到上游 HTTP 400、413 或 422 时，可用请求 ID 在服务日志中查找 `compaction_rejected` 事件。事件包含 `requestId`、`httpStatus` 和白名单内的结构化错误码 `upstreamCode` 与参数名 `param`。未知或缺失字段记为 `null`。错误提示也只附加已识别的错误码和参数名，不透传原始错误正文或参数值。

流开始后压缩失败时，中转站通过 `response.failed` 返回错误，保留已知用量。若上游在流开始前以 HTTP 400 拒绝压缩并报告上下文超限，WebSocket 的 `error` 帧返回 `status: 400`，顶层 `code` 与 `error.code` 均为 `context_length_exceeded`。管理台请求记录仍显示 `UPSTREAM_CONTEXT_LENGTH_EXCEEDED`。此时应精简历史，或在新对话中提供任务摘要和当前工作进度。若仍看到 `stream closed before response.completed`，可用响应头 `x-request-id` 对照请求记录，并检查中间网关是否保留了完整的 SSE 终态。该提示本身不能区分超长、上游拒绝和网络中断。

普通原生对话收到 `contextWindowExceeded` 时，管理台同样记录 `UPSTREAM_CONTEXT_LENGTH_EXCEEDED`，Responses 的 `response.failed` 事件返回 `context_length_exceeded`。客户端应缩短或压缩历史后再提交。普通参数错误仍按上游拒绝处理。

原生 function 调用适配为 custom 或工具搜索调用时，输出使用对应类型的 `ctc_` 或 `tsc_` 条目 ID，所有相关事件保持同一 ID；配对工具结果的 `call_id` 不变。显式压缩默认保留原条目 ID。按原生生成布局将 custom 调用和结果转回 function 时，省略不适用于新类型的条目 ID，保留用于配对的 `call_id`。客户端历史不变。

模型失败返回 response.failed 或入口 error；原生条目标记 incomplete 时保留 response.incomplete。WebSocket 的入口及执行错误带有 HTTP 语义的数值 `status`，使官方客户端及时结束失败的压缩请求；上游拒绝沿用中转站的错误映射，不回显上游原文。用量来自原生事件，不根据文本估算。当前原生 raw completion RPC 不暴露全部上游 incomplete_details，所以不能恢复其未提供的终态原因；原生错误会明确作为失败返回。

`NATIVE_TOOL_SCOPE` 表示本轮返回的工具不符合调用方工具目录或工具策略，并不表示网络连接故障。JSON、SSE 和 WebSocket 保留具体校验原因及有长度限制的工具 name/namespace，不回显参数或代码。模型沿用提示词里的原始 function/custom 名称时，适配器允许精确匹配本轮已声明的工具；原生别名映射优先，RPC 回调仍只允许实际注册的原生身份。未声明工具、错误命名空间及 `tool_choice=none` 继续拒绝。该映射和失败诊断由原版 app-server 与模拟模型测试覆盖，实际桌面操作仍需现场验证。

默认 namespace、工具结果身份、错误参数回放和重复调用 ID 的检查范围见[工具协议与排障](TOOL-PROTOCOL.md)。

## 容量、诊断和验证

Responses 的 HTTP 正文、解压后正文和单条 WebSocket 消息受[请求体大小上限](CLIENT-ACCESS.md#请求体大小上限)控制。默认为自定义 128 MiB，可改为按内存自动调整。合并历史、累计输出和原生标准输入输出帧不受该设置限制。历史通常按 8 MiB 分批，单条大消息独立发送。历史条目、输出条目和工具数量不设额外上限。函数名最多 128 字符、命名空间最多 64 字符。HTTP 支持 identity/gzip/zstd，保留 zstd 解压窗口保护。图片格式、缓存预算和上游能力边界见 [Responses 接口](RESPONSES.md)。

`GET /api/capabilities` 的 automaticCapabilities 为 true，账户记录有效 enabledFeatures 和明确 disabledFeatures。缓存目录辅助选路，付费能力诊断是可选排障工具，不改变开关。`responsesAdapter` 记录已检测原生版本、SHA-256、对照源码 revision，以及 `native`（原生支持）、`adapted`（适配支持）、`unsupported`、`unverified`。升级成未核验的二进制后，支持项变为 unverified，应重新执行协议兼容测试；此诊断状态不会成为客户端调用的验证门禁。

原生安装版本、二进制摘要和适配诊断由 `responsesAdapter` 提供；线程复用、模型切换和设置更新的当前边界见 [原生会话能力对照](NATIVE-CACHE-CAPABILITIES.md)。升级后应使用实际安装版本复验。日常按实际改动选择后端快速检查及相关目标，例如：

```powershell
pnpm check:quick:rust
node scripts/cargo-with-memory.mjs test --locked --lib responses::
node scripts/cargo-with-memory.mjs test --locked --test responses_api --test responses_tools --test responses_websocket
```

需要安装版 app-server 的原生或 SDK 验收另按任务选择，使用隔离配置、模拟模型与合成凭据，不调用真实付费模型；以下 Windows SDK 场景先构建脚本默认使用的 debug 二进制：

```powershell
node scripts/cargo-with-memory.mjs build --locked
$env:BRIDGE_NATIVE_INSTALLATION=(Resolve-Path .cache/launch-config.json).Path
# 可选。使用本机模型目录中同时支持图片和音频的模型，额外校验混合输入的顺序、次数和录音内容。
# $env:BRIDGE_NATIVE_AUDIO_MODEL="gpt-6.3-astra"
node scripts/cargo-with-memory.mjs test --locked --test native_responses -- --ignored --nocapture
npm install --prefix .cache/responses-sdk openai
python -m pip install openai httpx websocket-client zstandard
# 填本机已分配的私有 IPv4；此脚本只启动临时服务。
python scripts/test_responses_sdk.py --model-host <本机私有IPv4>
```

前端改动另运行 `pnpm check:quick:web` 及相关浏览器测试，管理接口字段变化必须执行 `pnpm test:contracts`；纯文档只检查内容与链接。完整检查的适用条件见 [开发检查](DEVELOPMENT-CHECKS.md)。

原生集成验证模型连接 PID 确实属于官方二进制。SDK 脚本覆盖普通 Python/JavaScript、原始压缩 HTTP、JSON/SSE、工具往返/并行、压缩恢复、WS 预热/多流/重连/追加输入/撤权，并启动第一份官方程序按桌面 RPC 发起编程流程，对比直连与经过第二份官方程序的结果。覆盖项还包括官方 turn/steer 触发 response.interrupt、重复中断与流隔离、notify 多次输出、裸延迟工具往返及多工具、多图片输入。HTTP 查询/ID 续接检查预期为 404；文本与加密历史检查完整回放。其他原生测试覆盖图片、namespace/custom、工具搜索、结构化输出。GUI 中的真实账户、真实模型与完整插件生态验收仍需单独执行，自动测试不宣称已覆盖它们。

桌面现场验收可依次进行：连接配置 → 文本对话 → 编辑临时项目并运行测试 → 图片与录音 → 视频和其他 MCP/插件工具 → 压缩后续聊 → 停止生成 → 重连恢复。观察控制台请求记录和客户端实际工具执行结果。Chat Completions、实时语音、托管 MCP/file_search、原生远程媒体和通用文件输入不在支持范围。
