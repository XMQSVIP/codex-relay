# Codex 中转链路对齐研究

对照官方客户端与中转站的搜索、传输、错误处理和账户生命周期。搜索、错误分类、等待时限、推理强度与连接复用部分说明当前执行边界。后续重点是模型目录、额度信号和用量统计。

## 比较依据

- [官方正式版 0.180.0](https://github.com/openai/codex/releases/tag/rust-v0.180.0) 对应 `cc8ab2ea56`，与 [Cargo.lock](../Cargo.lock#L635) 和 [B 方案版本文件](../experiments/official-transport/upstream.json) 一致。GitHub [版本比较](https://github.com/openai/codex/compare/60f833706f78dd3b923817d27484e6c6b1d79684...cc8ab2ea5654c15673ca3095fee461c88429a0c3) 显示，本机 `0.180.0-alpha.5.1` 对应标签与该正式版的源码差异仅在 `codex-rs/Cargo.toml`。这是公开标签的比较，无法证明本机二进制的每项构建选项相同。
- 主分支参考 [8eb11e410d](https://github.com/openai/codex/commit/8eb11e410dab255ba2cb9ab4545b73e4805a3e1a)。下文标记“主分支”的做法用于评估后续升级。其余官方源码链接固定在 `0.180.0`。
- A 方案通过原版 app-server 执行，B 方案指中转站直连官方 OAuth 服务，API Key 走自定义上游。SIWC 有独立的能力和额度限制。见[传输边界](../experiments/official-transport/README.md#生效范围)。
- **实测**使用新编译的调试版、已安装的官方 app-server、合成凭据和本地模拟模型与搜索服务。**源码**表示根据分支和数据流判断。**建议**需要另外实现。没有向真实账户发送推理请求，也无法从客户端源码得知官方搜索服务端的引用保留时长。

## 对照要点

| 章节 | 影响路径 | 行为或风险 | 证据 | 当前处理或待办 |
| --- | --- | --- | --- | --- |
| 1 | A 方案 Responses 搜索 | 原生工具无法传递排除域名 | 实测与源码 | 发送前拒绝，保留允许列表的支持 |
| 2 | A 方案独立搜索 | 模型可能改变命令，论文工具有额外的能力要求 | 实测与源码 | 新会话按能力选路，原生路径逐项核对命令 |
| 3 | B 方案 HTTP、SSE、WS | 上下文、额度、限流与容量需区分 | 源码与回归 | 只提取结构化信息，保留原始等待截止点 |
| 4 | B 方案、API Key 直连 | 早期停顿与长时间生成需要不同计时方式 | 源码与回归 | 提交和等待首个有效响应共享时限，后续按有效进展计时 |
| 5 | A 方案独立搜索 | 多轮未搜索时，对话片段可能没有交叠 | 实测 | 两组片段隔离，歧义或容量不足时拒绝 |
| 6 | A、B 的 Responses 解析 | 数字档位需同时满足格式和模型目录约束 | 源码与回归 | 统一标识并按目标协议编码 |
| 7 | 原生 RPC、B 方案与直连连接池 | 明确拒绝、连接失效和执行结果未知需分别处理 | 源码与回归 | 分类诊断，淘汰失效连接，已发出的轮次不重放 |
| 8 | B 方案目录、额度、OAuth | 目录与额度有增量信号可利用，缺失到期时间时刷新策略不同 | 源码 | 按账户身份更新，保留不确定状态保护 |
| 9 | 统计、兼容性测试 | 缓存写入量没有完整进入管理统计，部分新字段缺少对照测试 | 源码 | 先补契约样本，再决定是否扩展数据模型 |

## 1. 搜索限制应先于工具执行生效

[工具规范化](../crates/relay/src/responses/compatibility.rs#L281-L306) 在筛选字段前检查 `filters.blocked_domains`。顶层搜索工具和历史 `additional_tools` 均适用。非空排除列表或格式错误会在推理前返回 HTTP 400，即使同时提供允许列表也不会放宽限制。空列表、`null` 和省略字段等效。[原生映射](../crates/relay/src/responses/search.rs#L13) 仍保留允许列表。

独立的 `/v1/alpha/search` 使用[另一套判断](../crates/relay/src/profiles/native_tools/request.rs#L266-L285)，新请求遇到非空排除条件可以在发送前选择直连。[官方 SearchFilters](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/search.rs#L297-L302) 能表达排除项，[原生扩展构造设置](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/extension.rs#L75-L104) 也有自身限制。独立搜索的数据结构不能证明所有托管工具路径都能执行同一规则。

## 2. 区分工具完成和命令得到执行

[官方搜索工具](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/tool.rs#L108-L174) 将当前调用解析成结构化命令，再通过 [SearchClient](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/search.rs#L34-L47) 发送。A 方案独立搜索会把命令和上下文写入[工具提示](../crates/relay/src/profiles/native_tools/request.rs#L378)，由第二层模型产生 `web.run` 调用。[事件收集](../crates/relay/src/profiles/native_tools/events.rs#L45-L61) 跟踪调用 ID、完成、结果和原始参数。[命令校验](../crates/relay/src/profiles/native_tools/search_commands.rs) 根据还原引用后的请求检查每类操作的顺序、次数、参数和返回长度。允许按顺序分批，不接受额外操作或重复 JSON 键。若模型偏离明确命令，等终态到达后丢弃结果，保留已确认用量，返回 HTTP 502。已有明确的上游失败时保留对应分类。这个检查不能撤回已发出的操作，也不会自动补发。

论文搜索还有独立的能力差异。[官方工具注册](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/extension.rs#L158-L175) 依赖模型的 `experimental_supported_tools`，[解析器](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/tool.rs#L240-L255) 会拒绝未启用的论文搜索。中转站的[模型目录净化](../crates/relay/src/native_catalog.rs#L82-L100) 会清空这组声明。[独立搜索选路](../crates/relay/src/profiles/search.rs) 对新搜索 ID 的论文、子查询域名限制、完整网址打开或查找以及原生无法表达的扩展命令选择直连，由上游决定是否支持。已绑定原生工具的 ID 仍能按完整网址打开或查找，其他需要改变路径的命令会在发送前被拒绝。无需放开其他宿主工具。

## 3. 在脱敏前识别会影响客户端行为的错误

[B 方案流事件处理](../crates/relay/src/profiles/oauth/official/mod.rs) 先调用[公共错误分类](../crates/relay/src/upstream/failure.rs)，再清除敏感元数据并核对响应 ID。HTTP 错误的诊断 JSON 解析上限为 16 KiB，超过时按状态处理。原生 RPC 和显式压缩有各自的[原生错误转换](../crates/relay/src/execution.rs)和[压缩错误处理](../crates/relay/src/profiles/compaction.rs)。

| 输入样本 | 官方依据 | 中转站处理方式 |
| --- | --- | --- |
| WS `status_code=429`，等待提示在 `error.headers` 或顶层 `headers` | [WS 封装错误](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L996-L1068) | 兼容 `status` 和 `status_code`，嵌套优先。缺少已识别错误码时也能判定 429。仅提取允许的字段 |
| SSE `response.failed`，错误码为 `slow_down`、`server_is_overloaded`、`policy_capacity_unavailable` | [事件错误分类](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/sse/responses_error.rs#L30-L93) | 区分限流、服务繁忙和策略容量。按对应作用域处理，避免把服务拥塞变成全账户降并发 |
| HTTP 或 WS 429 的额度类型、组织用量上限和具名额度 | [官方 429 分类](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/api_bridge.rs#L241-L307) | 同时检查错误类型、错误码和额度范围。整户耗尽触发 ChatGPT 额度补查，专项限制仅影响当前请求。见[调度约束](ACCOUNT-MANAGEMENT.md#上游额度) |
| 普通推理 `context_length_exceeded` 或 `insufficient_quota` | [官方终态分类](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/error.rs#L138-L194) | 区分超出上下文与用量不足，对照已有[下游错误码映射](../crates/relay/src/client_api.rs#L14-L35)。能识别时返回具体错误，避免客户端把同一超长历史当作瞬时故障反复提交 |
| `Retry-After` 为数字秒或 HTTP 日期 | [官方 RetryAfter](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/http-client/src/retry_after.rs#L11-L47) | 收到提示时记录单调时钟的截止时间，交付和结算只用剩余时间。不要把每一次传递都当作新等待周期 |

[调度冷却](../crates/relay/src/operations/rate_limit.rs) 使用上游指定的截止时间，最长 1 小时。缺少有效提示时首个默认窗口为 30 秒。等待后使用单个恢复探针，成功后按原有策略恢复并发。没有解析人类可读的上游错误正文，也不推测额度重置时间。

## 4. 给建立连接和等待有效数据分别设时限

官方 [model-provider 默认流空闲时限](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/model-provider-info/src/lib.rs#L70-L78) 为 300 秒。主分支 [#69901](https://github.com/openai/codex/pull/69901) 进一步覆盖 HTTP 上传、响应头和首批数据的等待。该变更尚未包含在上述正式版内。

[B 方案](../crates/relay/src/profiles/oauth/official/mod.rs) 和 [API Key 直连](../crates/relay/src/upstream/transport.rs) 共用[进度计时](../crates/relay/src/upstream/progress.rs)。普通 Responses 生成不设总时长上限。首次有效响应和正文停顿的等待期限为 300 秒，明确推理和工具调用阶段分别为 1200 秒和 600 秒。握手和下游写入仍有独立时限。详见[直连等待与错误处理](RESPONSES.md#直连等待与错误处理)。

[虚拟时间回归](../crates/relay/src/profiles/oauth/official/tests.rs) 覆盖没有响应头、只有头没有正文、心跳和元数据。[B 方案本地上游测试](../crates/relay/src/profiles/siwc/tests/compact.rs)和[直连流测试](../crates/relay/tests/api_key_upstreams/streaming.rs)验证持续有进展的生成能超过 30 分钟，直连流测试还检查后续停顿超时和并发释放。[账户恢复测试](../crates/relay/src/operations/rate_limit/tests.rs) 检查延迟结算、作用范围和恢复时间。

## 5. 覆盖相隔多轮才再次搜索的场景

[官方 recent_input](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/history.rs#L14-L83) 从最近两条用户消息构造输入，保留其间最多约 1000 Token 的助手文本。取决于最近的聊天轮次，和中间调用过几次搜索没有直接关系。搜索 ID 来自[会话层](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/ext/web-search/src/extension.rs#L166-L170)。

[上下文比较](../crates/relay/src/profiles/native_tools/request.rs#L384-L419) 要求完整消息匹配。A、B 到 B、C 会在确认关闭旧线程后启动新线程。A、B 到 C、D 没有交叠，无法仅凭内容判定两个片段的先后。[线程选择](../crates/relay/src/profiles/native_tools.rs) 可在同一进程为第二个片段保留隔离线程，仍按搜索 ID 串行，累计容量限制不变。线程切换和失效恢复均要求[独立命令](../crates/relay/src/profiles/native_tools/search_refs.rs#L31-L98)。

同一进程最多同时保留两个搜索片段。跨线程引用、歧义和第三个无交叠片段会返回 HTTP 409。结果校验失败后，若能确认轮次结束并关闭相应线程，另一条线程可继续使用。未确认完成或关闭时沿用原有进程清理路径。参见[接口行为](RESPONSES.md#桌面独立搜索)。

## 6. 推理强度与可选参数要分层支持

- [官方序列化](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/common.rs#L286-L312) 将可解析为 `u64` 的自定义强度以 JSON 数字发送。[本地解析](../crates/relay/src/responses/request.rs) 接受无符号整数和对应字符串。两种输入共用同一十进制目录标识，A 方案使用 [model/list](../crates/relay/src/responses/service_tier.rs) 验证实际模型，B 方案以当前路由的有效目录验证。[HTTP、WS 和显式压缩回归](../crates/relay/src/profiles/oauth/official/tests_desktop.rs) 对照 SDK 的出站表示。API Key 直连保留调用方原始格式。
- **源码**显示，官方只在特定条件下启用 `stream_options.reasoning_summary_delivery` 和额外的加密输出，见[请求构造](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/client.rs#L1470-L1541)。[中转规范化](../crates/relay/src/responses/compatibility.rs#L312-L345) 不保留这些选项。适合优先在 B 方案用 HTTP 与 WS 成对夹具验证。不要因接口存在就对所有路径强制打开，也不要把加密内容跨账户迁移。
- **实测**A 方案对 `prompt_cache_options.ttl="30m"` 返回 400。官方核心有[缓存时长类型](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/protocol/src/turn_input.rs#L285-L293)，但 [app-server 当前入口](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server/src/request_processors/turn_processor.rs#L846-L860) 未传入此值。该路径应继续明确拒绝。B 方案如要扩展，单独验证上游支持和缓存隔离，不能据此承诺命中。

## 7. 区分队列拒绝、连接失效与执行结果未知

[官方入队逻辑](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server-transport/src/transport/mod.rs#L220-L257) 在队列满时返回特定的 `-32001` 和固定消息，也可能因出站队列满而无法发出错误。主分支 [Python SDK #71071](https://github.com/openai/codex/pull/71071) 对组合条件做了专门识别。[客户端证明](../crates/relay/src/rpc/attestation.rs#L40) 也使用 `-32001`。[本地 RPC 错误映射](../crates/relay/src/rpc/remote_error.rs) 同时匹配数值错误码与完整的官方消息，返回 `RPC_QUEUE_FULL`。统计面板合计中转队列与原生队列压力，请求记录按错误码区分。其他拒绝、超时和断线不推断为队列满。

[官方 WS 错误处理](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L1037-L1058) 区分连接寿命到期和 `previous_response_not_found`。[官方提示](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L441-L444) 给出的连接寿命为 60 分钟。[本地 B 方案池](../crates/relay/src/profiles/oauth/official/pool.rs) 按该上限和原有的 60 秒空闲时限筛选连接。收到这两类失效信号后，当前连接不再归池，其他连接和账户冷却不受影响。下一次客户端请求才能用完整且授权匹配的历史重新建链。详见[连接失效和排队行为](RESPONSES.md#websocket-失效和原生排队)。

## 8. 把模型目录、额度和凭据的生命周期分开

**模型目录**

官方从 [HTTP 响应](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/sse/responses.rs#L85-L94) 和 [WS 模型目录提示](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L1236-L1251) 触发[身份匹配及刷新](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/models-manager/src/manager.rs#L869-L906)。[B 方案目录读取](../crates/relay/src/profiles/oauth/official/account/catalog.rs#L77-L110) 走独立请求，未见把推理返回的 `x-models-etag` 接到刷新流程。可以按账户、提供方和登录代次合并并发刷新。相同 ETag 续期，变化时异步拉取，刷新失败不发布空目录。新目录只影响后续准入，不能改变在途请求的模型和授权。

**额度**

[官方 WS 接收器](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L1257-L1262) 处理 `codex.rate_limits`。B 方案普通 OAuth 的[事件过滤](../crates/relay/src/profiles/oauth/official/mod.rs#L293-L299) 会跳过该类事件，SIWC 有[专用分支](../crates/relay/src/profiles/oauth/official/mod.rs#L423-L440)。[额度归一化](../crates/relay/src/operations/quota.rs) 识别[工作区用量和点数限制](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/protocol/src/protocol.rs#L2781-L2806)及消费上限，保留缺失字段与明确解除之间的区别。常规 OAuth 仍有[独立额度查询](../crates/relay/src/profiles/oauth/official/account/quota.rs#L103)。可以用同一账户身份下的新快照补充查询，验证窗口重置时间和新旧顺序，不能用缺失值覆盖完整读数，也不能把账户额度转发给其他客户端。

**托管登录**

对有明确到期时间的托管凭据，官方和 B 方案都使用约五分钟的提前刷新窗口。缺少到期时间时，[官方管理器](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/login/src/auth/manager.rs#L3910-L3928) 还参考最近刷新时间，[本地 B 方案](../crates/relay/src/profiles/oauth/official/account.rs#L153-L242) 会进入刷新流程，且对新凭据的有效期有明确要求。建议先区分缺失、不可解析、曾成功刷新和上次交换结果未知。保留文件锁、代次复核、身份校验与未确认刷新保护。不要用时间推算代替有效性验证，也不要自动再次使用结果未知的刷新令牌。

## 9. 缓存统计和长期回归

[官方用量解析](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/codex-api/src/sse/responses.rs#L128-L161) 区分缓存读取和写入。[本地 Usage](../crates/relay/src/streaming.rs#L58-L112) 已保留两者，但[请求表](../crates/relay/src/operations/schema.sql#L1-L12)和[结算写入](../crates/relay/src/operations/telemetry.rs#L77-L122) 没有独立的写入量列。若希望解释“写入很多但命中很少”，可在请求详情增加写入量。未上报要显示未知，写入量不能加入命中分子，也不能重复计入总输入。涉及数据库结构、管理契约和 UI，宜独立实施并运行 `pnpm test:contracts`。

建议在[官方依赖更新](../experiments/official-transport/upgrade.mjs)时维护以下对照样本。官方可表达的请求由锁定版本的 SDK 序列化，项目自有扩展字段另建样本。比较模型实际收到的语义和最终结算，明确允许的身份重映射及字段过滤。不要以完整请求字节相同为目标。

| 样本 | 观测点 | 通过条件 |
| --- | --- | --- |
| 域名限制、网页打开、查找、论文检索 | 模型工具声明、实际工具调用参数、回包 | 未执行限制或执行了另一命令时不能报成功 |
| A、B → B、C，A、B → C、D，旧请求迟到 | 对话 ID、原生线程 ID、引用和请求次数 | 不能串上下文，不能误用旧引用，不能重复提交 |
| HTTP、SSE、WS 的 429 和上下文超限 | 状态、脱敏错误、原始等待截止点 | 相同错误分类一致，等待时间不重新起算，无原始敏感字段 |
| 首批数据停顿、流中断、正常长输出、客户端退出 | 租约、等待者、连接池、已确认用量 | 一次结算，取消可释放，未知结果不重发 |
| 模型目录变化、凭据轮换、同 Key 调组 | 账户身份、能力快照、路由与授权 | 无跨账户复用，旧代次不能覆盖新结果 |

## 验证入口与范围

- [原生工具隔离回归](../scripts/test_native_tools_relay.py) 通过真实 app-server 连接本地模拟服务。[模型夹具](../scripts/test_native_standalone_tools.py#L119-L122) 在 `search` 用例固定产生普通查询。回归覆盖域名排除预检、直连命令保真、故意改写已绑定会话的命令、引用隔离、失败用量与请求次数。
- 以下命令用于复核 B 方案、传输、连接池与错误脱敏的现有行为。上表中的新增样本仍需分别补充。

```sh
node scripts/cargo-with-memory.mjs test --locked --lib -- \
  profiles::oauth::official::tests::relay_routes_synthetic_oauth_once_and_delivers_sse_and_json \
  profiles::oauth::official::tests_desktop:: profiles::oauth::official::pool::tests:: \
  upstream::transport::tests:: rpc::remote_error::tests::
```
