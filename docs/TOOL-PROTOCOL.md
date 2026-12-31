# 工具协议与排障

本文说明 Responses 原生适配路径的工具身份、历史回放及失败诊断规则。该路径沿用未经修改的官方二进制，普通生成的模型网络连接由官方进程持有；API Key 直连的工具由上游处理。参数是否被忽略或适配，见[如何理解参数兼容说明](RESPONSES.md#如何理解参数兼容说明)。

## 当前行为与排查方向

Responses 原生工作进程使用派生的模型目录，将模型自带的 `tool_mode` 固定为 `direct`，关闭模型自带的协作、补丁和实验工具声明，并关闭请求输入等内置工具。原生模型目录的工具模式优先于 `features.code_mode`；单独设置该 feature 为 false 不能防止 `exec` 出现在模型请求中。派生目录只写入工作进程临时目录，不修改账号缓存、全局配置、推理等级或图像能力；客户端显式声明的 custom/function 工具仍按原有映射注册。独立 OAuth 账户的窗口默认值另见[客户端优先压缩](NATIVE-CACHE-CAPABILITIES.md#客户端优先压缩)。

优先使用有效原生缓存；无缓存或配置了自定义目录时，由同一个原生程序的 `debug models` 导出有效目录，再派生工具策略。导出失败、目录无效或请求模型缺失时在推理前报错，不降级到带宿主工具的默认目录。此路径要求原生版本支持 `debug models` 和 `model_catalog_json`。隔离回归 `native_responses` 检查实际上游声明，覆盖只提供 `content_feedback`、无参数调用与结果续接，以及 `tool_choice=none`，而不只是预设模型返回的工具名。

| 场景 | 当前处理与排查方向 |
| --- | --- |
| 顶层函数 `exec_command`、`shell_command` 或 `browser.open` 等带点函数名 | 原生注册和历史使用稳定别名，客户端收到原名。命名空间函数与同名裸函数分别匹配。 |
| 专用客户端操作 | 电脑、本地终端和补丁的专用调用及结果与动态函数双向转换。执行、截图和确认均由客户端完成，见[客户端操作与托管工具](RESPONSES.md#客户端操作与托管工具)。 |
| 顶层工具或开头连续的声明中有完整的 `functions` 和可选其他命名空间目录 | 符合[固定工具目录条件](RESPONSES.md#原生账户的参数与工具适配)时只发送一份注册目录，命名空间的完整说明放在第一个函数说明中。原生回调只接受注册名，回传时恢复客户端身份。判断重复时检查模型侧的 `additional_tools`，不能只看客户端输入。 |
| 常规路径的顶层工具或聊天分支历史携带超过 1024 字符的工具命名空间描述 | 原生 `dynamicTools` 注册副本按 Unicode 字符截取前 1024 字符，避免 `thread/start` 拒绝；模型仍收到完整描述。历史声明保留原位置及版本；仅顶层提供的超长命名空间，在新建线程时补充完整 `additional_tools`，续聊不重复补充，`tool_choice=none` 不补充。工具名称、参数 Schema 和回调身份不变，不裁剪成员函数说明。完整目录参与缓存匹配，描述尾部变化或移除工具均不能复用旧目录线程；补充项纳入原有容量及 RPC 帧大小检查。 |
| 声明 `web_search` 后原生模型调用 `web.run` | 该调用由官方程序执行，不是客户端函数。中转站等待 `webSearch` 完成通知和对应原生工具结果，再输出标准 `web_search_call`，保留搜索动作、来源 URL 和回答中的引用；不把内部函数调用或结果交给客户端执行。未声明搜索或 `tool_choice=none` 时仍拒绝。 |
| 声明 `image_generation` 后原生模型调用 `image_gen.imagegen` | 等待 `imageGeneration` 成功事件和对应工具结果，再输出标准 `image_generation_call`；校验内联图片、保留 revised_prompt，不读取或返回原生 `savedPath`。生图失败、结果缺失或非法图片均不算成功。 |
| 客户端回传工具结果 | 裸函数的结果可显式带默认命名空间 `functions`，仍须核对调用 ID 和函数名。其他命名空间必须匹配。客户端执行的工具搜索使用 `tool_search_call` 与 `tool_search_output` 配对。 |
| Shell 显示成功后长时间停在“正在思考” | 先按时间和会话核对中转站的下一条请求记录。没有新请求时，检查客户端是否已收齐并回传本批工具结果。已有请求时，查看“线程处理”和失败原因，区分等待原生回执、回传后等待模型首个输出和推理中停顿。各阶段时限见[原生传输与兼容范围](RESPONSES.md#原生传输与兼容范围)。重新执行有副作用的命令前，先核实上次执行结果。 |
| 模型直接输出自由文本 `custom_tool_call` | 原生端没有可等待的 JSON 函数回调。收到该响应的完成通知后将调用交给客户端并清理原生轮次，后续通过完整历史续接。按标准 `{"input":"..."}` 包装且回调完全匹配的 custom 调用仍可用存活回调续接。 |
| 模型用其他 JSON 格式传入自定义工具 `functions.exec` 的参数 | 仅对已声明且身份匹配的自定义 `functions.exec`，额外接受顶层 JSON 字符串和仅含字符串字段 `code` 的对象。原文交给客户端执行，保留 `call_id`，后续按标准 `input` 包装通过完整历史续接。不将 `cmd` 或不完整的 JSON 猜作代码，不自动重发模型请求。 |
| 服务端工具和客户端函数同时调用 | 等服务端工具完成后才交付客户端函数调用。搜索或生图期间不启动客户端回调的 5 秒等待计时。`parallel_tool_calls=false` 只限制客户端调用数量，服务端搜索和生图不占名额，但共用调用 ID 去重。 |
| 原生轮次已结束，但输出缺失或最终校验失败 | 结果失败与原生清理完成分别记录。已收到匹配的 `turn/completed` 后不再重复中断或等待同一终态；最终校验失败走统一失败收尾，保留已知用量及清理状态。 |
| 最终事件发送失败，或中断与自然完成同时发生 | 最终发送超时、断开或取消仍保留已收到的用量和清理确认，不留下未交付的工具等待。匹配的 `turn/completed` 是清理依据，即使中断 RPC 被拒绝或回执未到也有效；其他线程、轮次的通知不能确认本次清理。 |
| 工具等待期间自行结束，或通知队列积压丢帧 | 清理守卫持有原始通知接收器，并保存等待检查已读到的完成确认；撤销、过期或任务丢弃时不通过重新订阅丢掉排队中的终态。丢帧使响应失败，但仍继续中断并等待匹配终态，不能跳过清理或凭丢帧推断完成。 |
| 准备阶段取消或断开，工具等待期间出现新模型输出 | `turn/start` 在实际发送前复核取消和断开状态，包括自动时间上下文注入之后；已发送的轮次继续等待 ID 并清理，不丢弃启动确认或重放请求。等待期间出现文本或推理增量会使会话失效，不回答旧回调；用量和线程状态通知仍可正常接收。失效状态持续保留，后台检查读走异常通知后，并发领取也不能因队列已空而重新授权续接。 |
| 取消与续聊领取、结果提交同时发生 | 获取等待状态锁后重新检查撤销与过期；成功领取后改由新请求的独立取消注册负责。目录查询、设置更新及发送队列等待之后，首条工具结果提交前仍须确认等待状态有效；已提交部分结果后保留合法回显。未交付的工具等待被取消时，先确认轮次清理，再关闭线程，保留已知模型结果和用量。 |
| 不完整响应携带客户端工具调用 | 不保留为可续接的工具等待。中断仍在运行的轮次、确认清理后交付 `response.incomplete`；只有完整且通过最终校验的工具响应才能移交存活轮次。 |
| 已声明 function 返回原始名称 | 原生别名优先；允许精确匹配已声明的原始身份，未知工具和错误 namespace 仍拒绝。遇到 `NATIVE_TOOL_SCOPE` 时核对本轮目录与错误中的 name/namespace。 |
| 已声明 `functions.exec`，模型调用却省略 namespace | 原生别名和原始身份精确匹配失败后，仅为无 namespace 的模型输出补匹配已声明的默认 `functions` 成员；不猜测其他命名空间，不放宽原生回调校验。裸工具同名时保留原有优先级。 |
| custom/tool_search 历史转换与条目 ID | 转成 function 时移除原类型的可选条目 `id`，保留关联调用、进度通知和最终结果的 `call_id`；未改变类型的条目继续保留 ID。上游若报告 `ctco_…` 等 ID 前缀与条目类型不匹配，检查实际运行版本和转换后的历史。 |
| 桌面显示“原生请求未完成” | 结合 request ID 检查具体错误原因及有界工具标识；`UPSTREAM_REQUEST_FAILED` 需结合对应原生日志定位。工具校验诊断不含参数、代码或会话正文，不能仅凭通用错误码猜测失败工具。 |
| 裸工具历史中的默认 `functions` | 统一识别默认命名空间，历史调用与工具目录使用同一映射。 |
| 只提供 namespace 的工具结果 | 按 call_id 找到调用身份，转换 namespace；无 name 的最终结果继续保持无 name，避免误当作 notify。 |
| 模型返回格式错误的参数后，客户端报告错误并续聊 | 非严格函数的 arguments 按原始字符串保存和回放，解析及业务执行归客户端；非字符串仍拒绝。 |
| JSON 参数有重复字段 | 中转站解析的参数（custom 函数包装、严格函数、客户端操作、工具搜索函数、原生搜索和生图）拒绝同一对象内的重复字段，包括嵌套对象和转义后同名的字段。普通非严格函数仍按原文交付，含重复字段时不续接存活回调。 |
| 工具状态与工具搜索回放 | 不把 `failed`、`in_progress`、`cancelled` 等状态当成已完成。转换工具搜索调用时保留 `incomplete` 和加密元数据。原生 `tool_search_call` 与 `tool_search_output` 在交付前使用与历史回放一致的结构校验。 |
| 重复、空或过长 call_id | 在输出调用前校验，跨 function/custom/client tool_search 共用本轮调用 ID 集合。 |
| tool_choice=none 时返回工具调用 | 包括原生 tool_search 在内，均在输出前拒绝。 |

## 工具参数诊断

原生 app-server 的固定动态目录只接受独立的 function，不能注入额外的工具声明。动态注册没有可用的 `strict=true` 生成开关，`additionalProperties:false` 也不能保证模型始终只输出一个字段。直接注入 `custom` 声明无法建立对应的动态工具回调，原生进程可能自行报告工具不可用并继续生成。

桌面端的 `functions.exec` 使用自由文本传递 JavaScript。当 Lark 语法含 `@exec:` 且说明包含 JavaScript 和两个执行选项时，中转站会在发给模型的函数说明开头展示单字段示例，并将原有的自由文本要求限定到解码后的 `input`。`yield_time_ms` 和 `max_output_tokens` 是源码首行注释中的可选参数。客户端工具声明、历史原文和实际交付的源码保持不变。

```json
{"input":"// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}\ntext(42)"}
```

当注册名和官方桌面 Code Mode 的 Lark 语法匹配，且调用完整、未携带加密参数或加密内容时，中转站可以将外层误放的 `yield_time_ms`、`max_output_tokens` 还原为上述首行注释。只接受 0 到 9007199254740991 范围内的整数。源码必须非空、没有已有的 `// @exec:` 指令，且没有其他额外字段。原始源码逐字保留在注释下一行，交由客户端执行。由于参数摘要变化，下一次用完整历史续接，不领取原回调。

原生线路上，已注册的自定义 `functions.exec` 收到以下无法无损转换的完整 JSON 对象时，中转站会拒绝交付，并尝试让模型在同一轮纠正调用。

- 只有一个字段，且字段名既不是 `input` 也不是 `code`。
- `input` 是字符串，同时还有其他字段，且不含 `code`。此时日志会显示“input 必须是唯一字段”。中转站不会丢弃多余字段后直接交付代码。
- 对象含有重复字段，且调用未携带加密参数或加密内容。原生回调解析 JSON 时只保留每个同名字段的最后一个值。中转站按相同规则计算摘要，仅用于核对接收失败反馈的回调。重复字段中的任何一份源码都不会交给客户端。JSON 截断、带有尾随数据或顶层不是对象时，不走此纠错流程。

中转站最多等待 5 秒，核对本次模型输出的完成通知和唯一的原生回调。线程、轮次、工具身份、`call_id` 和包含所有字段的参数摘要均匹配时，才向原回调反馈一次校验失败，明确工具未执行并提示正确格式。模型继续生成可能增加用量。回调不匹配、等待超时或再次出现参数错误时仍会失败。中转站不重放请求，后续请求不复用含内部反馈的线程。

服务日志保持默认 `INFO` 即可。以下事件在 `WARN` 下也会记录，无需开启 `DEBUG` 或请求原文调试。双击启动时，在 `.cache/launcher-<管理端口>.stderr.log` 及其轮换备份中搜索报错里的请求 ID。前台启动时查看标准错误输出。

- `native_function_call_pending` 表示原生进程已看到函数开始事件，中转站在检查时尚未收到完整调用。`requestId` 用于关联请求记录，`ageMs` 是函数开始标记距检查时的毫秒数。它不能证明参数重复或工具已经执行。超时和回退条件见[原生传输与兼容范围](RESPONSES.md#原生传输与兼容范围)。
- `native_tool_arguments_rejected` 表示参数结构不符合要求，该次工具调用未交付。查看 `requestId`、工具名 `tool`、拒绝原因 `reason` 和参数结构 `shape`。顶层的 `yield_time_ms` 和 `max_output_tokens` 只记录类型。只有一个未知字段或 `input` 外另有一个未知字段时，`unknownFieldType` 会记录该字段的类型。日志不记录参数值或未知字段名。
- `native_tool_arguments_feedback` 表示校验失败反馈已进入原生发送队列。要确认模型是否纠正，请核对同一请求的最终状态和客户端收到的 `response.output_item.done`，检查是否有新 `call_id` 的 `functions.exec` 自定义调用（`custom_tool_call`）。仅有 `response.completed` 也可能是纯文本回答，不能据此判断工具已执行。
- `native_tool_arguments_normalized` 表示已识别 `functions.exec` 的替代包装。`shape` 为 `string`、`code` 或 `pragma`，不代表客户端已执行成功。

## A 方案的 WebSocket 工具参数诊断

排查原生工具超时时，可在启动中转站前设置环境变量 `BRIDGE_NATIVE_WS_TOOL_DIAGNOSTICS=1`，默认关闭。它只为 A 方案本机 Responses 工作进程配置限定范围的标准错误跟踪，可能增加日志解析开销。排查结束后移除变量并重新启动服务。不要全局开启 `codex_api::sse::responses=trace`，该目标也会输出完整的 SSE 内容。

启用客户端工具的请求触发中转站分阶段或自定义无输出超时时，在服务日志中按 `requestId` 查找 `native_ws_tool_progress`。这里的 WebSocket 指原生进程到模型的连接，客户端仍可使用 SSE。中转站只汇总本次请求内匹配原生线程和轮次的事件，不转存原生标准错误、参数正文或工具结果。记录不会改变超时时间、工具交付、结算或重试行为。

| 字段 | 含义 |
| --- | --- |
| `wsRequestSeen` | 是否观察到关联的 WebSocket 请求事件，不能据此确认请求成功 |
| `deltaCount`、`firstDeltaAgoMs`、`lastDeltaAgoMs` | 函数参数分片事件数，以及首个和最后一个分片距超时的毫秒数。最后一个分片离超时很近，说明临近超时时仍收到分片 |
| `argumentsDoneCount`、`lastArgumentsDoneAgoMs` | 参数结束事件数和最后一次距超时的毫秒数。参数结束后仍可能缺少完整调用项或工具回调 |

计数为 `null` 表示没有可归属的 WebSocket 观测记录，包括原生使用 SSE、跟踪格式变化或记录缺失的情况。计数为零表示在已观察到的请求或参数事件中未看到该类事件。跟踪可能丢失或延迟，不能据此断言上游断流。并行工具按请求合计，无法识别具体工具、分片字节数或内容是否重复。

## 工具输入重复告警

B 方案在 HTTP/SSE 和 WebSocket 上分别跟踪每个函数调用的参数增量和每个 custom 调用的输入增量。若请求持续进行，可用中转请求 ID 在服务日志中查找 `official_tool_input_repetition`（WARN）。可结合工具是否最终完成判断是否需要手动停止。模板代码和重复数据也可能触发告警，中转站不会据此中断、重试或改变用量。A 方案的原生工具检查和 API Key 直连不受影响。

从同一调用的首个非空增量起，至少 60 秒、64 个非空增量且累计至少 1 KiB 时才检查。之后有新增量时最多每 5 秒检查一次。按 UTF-8 字节流每 16 字节分块，比较最近至多 256 个完整块的指纹。已在窗口中出现过的块占比达到 85% 时告警。仅包含 ASCII 空白的块计入总数，不算重复。每次上游提交最多同时跟踪 16 个调用、记录 8 条告警，单个调用只提醒一次。无法识别归属的增量仍正常转发。

告警包含 `requestId`、调用类型 `kind`、持续时间 `durationMs`、累计字节数 `inputBytes`、非空增量数 `deltaCount`、窗口字节数 `sampleBytes` 和重复百分比 `repeatedPercent`。不会写出工具名、调用标识、参数、源码或指纹。

## 自动验证范围

- `exec_feedback_requires_one_matching_callback_and_never_replays_the_turn`：检查回调与完成通知的到达顺序、错配、并行、超时、取消、转义后同名的字段和重复错误，验证不重放请求。`native_responses` 还通过本机官方程序与模拟模型验证缺失、多余和重复字段的同轮纠正、错误参数不下发及两次生成的用量合计。
- `tool_identity_matrix_roundtrips_declarations_calls_and_results`：288 组历史映射组合，覆盖 function/custom、裸工具/显式 namespace、MCP/保留名称、defer_loading、默认 functions，以及结果的 name/namespace 字段组合。
- `omitted_functions_namespace_restores_desktop_exec_and_history`：覆盖省略/null namespace 的原生 custom、JSON 包装 custom 和普通 function 调用，验证 JSON/SSE 输出身份、原始代码和结果续接。`omitted_default_namespace_does_not_relax_callback_or_other_namespace_scope` 验证命名冲突优先级及错误命名空间拒绝；SDK 集成回归同时覆盖无 namespace 的 custom 调用及续接。
- `converted_tool_history_drops_typed_item_ids_but_preserves_call_links`：覆盖带 ID 的 custom 调用、进度通知、媒体结果、client tool_search 调用与结果，验证仅移除改变类型的条目 ID，保留原始历史、call_id、内容和未转换条目的 ID。SDK 模拟上游对 function 调用及结果的 ID 前缀执行 HTTP 400 拒绝，JSON/SSE/WS 续接携带真实形式的 `ctco_` 结果 ID，工具搜索历史另行覆盖 JSON/SSE。
- `gateway_evolution`：具体错误原因、清理错误优先级、诊断内容不进入序列化统计摘要。
- `scripts/test_responses_sdk.py`：Python/JavaScript SDK、JSON/SSE/WS、原始名称、结果续接、错误参数恢复、失败后同连接继续；并保留双官方程序、图片、notify、并行工具、压缩、中断和撤权回归。
- `namespace_supplements_are_injected_once_per_native_thread` 与 `namespace_description_tails_participate_in_reuse_and_resource_accounting`：检查完整描述只在新线程补充、禁用工具不补充、续聊增量计量，以及描述尾部变更或工具移除后的缓存隔离。
- `native_responses`：隔离合成凭据与模拟模型，校验模型连接进程归属，覆盖命名空间、MCP、custom、工具搜索和客户端执行边界；检查顶层及历史中超长命名空间的完整描述确实到达上游请求，并保留历史位置。
- `responses::execute::tests`：以完整 RPC 流程复现并验证终态后的工具缺失、空输出、不完整工具/推理、JSON 最终校验失败及最终交付超时；断言中断次数、失败/不完整事件、用量、清理确认及无残留工具等待。`responses::continuation::tests` 另覆盖中断被拒绝与完成通知的不同顺序、通知积压、工具等待清理时保留已读及排队中的终态，以及跨线程、轮次的终态隔离。
- `native_web_search`：通过官方 app-server 和本地模拟搜索、生图验证 `web.run` / `image_gen.imagegen` 的执行、内联图片、来源与引用、用量合计、与客户端工具并行时等待结果、失败不重试，以及取消清理后继续使用进程。设置 `BRIDGE_NATIVE_INSTALLATION` 后运行 `node scripts/cargo-with-memory.mjs test --locked --test native_web_search -- --ignored`，不消耗真实模型、搜索或生图用量。
- `scripts/test_native_tools_relay.py`：独立图片和搜索接口的隔离 HTTP 回归，检查搜索设置的实际上游参数、逐次模型用量合计、部分搜索失败不得返回成功，以及撤销 Key 后的清理。可用 `--installation <安装配置>` 指定本机官方程序，`--relay-binary <程序路径>` 指定待测中转站。

这些测试覆盖协议和适配行为，不能代替真实桌面 GUI、真实模型及全部插件生态验收。常规验证命令见[桌面接入说明](RESPONSES-COMPATIBILITY.md#容量诊断和验证)。

真实工具结果续接可使用 `python scripts/test_real_tool_roundtrip.py --real-upstream` 单独检查。该脚本在隔离实例发起真实模型请求，验证 `functions.exec` 自定义调用、带 `ctco_` ID 的结果回传及后续回答，会产生真实模型用量。脚本仅解释预先约定的固定回显，不执行任意模型代码，不修改运行中的中转站或现有账号数据；真实上游检查需要显式传入 `--real-upstream`。此检查覆盖工具结果续接，不等于所有桌面功能验收。

## 原始工具声明与执行权

通过 `thread/inject_items.additional_tools` 注入原始声明可以让模型看到工具，但不会自动把执行权交回桌面或 SDK。原生后端可能执行工具、写入结果并继续生成；观测 raw 事件或挂接 hook 不等于暂停派发。当前适配采用 `dynamicTools` 和实际注册的 `item/tool/call` 回调，并以别名避开保留名称，再映射回调用方的声明身份。

工具声明、名称映射、历史和事件的分工见 [Responses 事件与工具](ARCHITECTURE.md#responses-事件与工具)。回调逻辑见[调用身份匹配](../crates/relay/src/rpc/matching.rs)及[回调注册与回复](../crates/relay/src/rpc/tool_callbacks.rs)。`thread/sample` 返回的文本与用量不能代替完整 Responses 工具条目；复制 thread/turn RPC 也不能恢复逐字节相同的桌面 GUI 会话。复验入口见 [协议探测](DEVELOPMENT-CHECKS.md#协议探测与实验)。
