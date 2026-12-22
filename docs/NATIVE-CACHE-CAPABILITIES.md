# 原生会话能力与缓存边界

本表描述当前桥接实现的会话复用与缓存边界，安装版验证入口见下文。官方 RPC 可以管理会话，但不能保证上游 Token 缓存命中；同一线程、同一账户和公共前缀分别是不同条件。编辑历史后仍可能命中未变化的前缀，重建线程也不代表缓存必定为零。实际缓存用量以服务方报告为准，未知值保持未知。

## 能力对照

| 场景 | 官方能力 | 本项目行为 |
| --- | --- | --- |
| 完整历史追加用户消息 | 同一 thread 发起下一 turn | 校验身份、账户路由和完整历史后复用，只注入新增内容 |
| 回传历史时省略展示默认值 | 线程保留已完成条目 | 仅在本地匹配时归一化消息及函数、自定义工具调用的完成状态和空可选字段，以及助手文本的空 `annotations`、`logprobs`。正文、非空标注、阶段、工具参数、密文和执行元数据仍须匹配 |
| 纯文本客户端省略最新助手消息 ID | 继续已有逻辑会话 | 仅限明确的同一逻辑会话、全程纯文本、无工具、无压缩检查点且上一轮只返回一条助手消息。更换显式 ID、删掉更早的 ID 或省略非空 `phase` 均不匹配 |
| 追加用户消息时重复声明函数或自定义工具 | `thread/inject_items` 追加声明 | `additional_tools` 与完整有效目录完全相同且只含函数或自定义工具时，按原位置追加，不重复注册。改变工具定义或顺序仍重建 |
| 同一 Key 改分组 | thread 本身不绑定中转站分组 | 新分组仍允许原账户和模型时复用存活线程及工具回调；WebSocket 保留连接历史，新请求按新分组准入和记账 |
| 原生自动压缩后继续 | 原生在内存中替换上下文，thread 可继续使用 | 保留确认完成的压缩检查点；客户端仍回传完整历史，旧历史不重新注入 |
| 工具调用、结果、继续生成 | 回答挂起的原生回调，继续同一 turn | 释放工具等待期的请求额度，下一请求准入后领取；支持多工具、连续工具轮次、custom/namespace 和等价图片结果 |
| 完成轮次后修改推理强度、摘要、服务等级 | `turn/start` 的 effort/summary 与逐轮 serviceTierForTurn | 继续同一线程；省略参数时恢复已确认的配置默认值，默认未知时重建 |
| 完成轮次后修改 JSON Schema | `turn/start.outputSchema` 仅作用于该 turn | 文本和 JSON Schema 之间可切换；`json_object` 依赖线程指令，切换时重建 |
| 追加 system/developer 消息 | `thread/inject_items` 可追加历史条目 | 完整旧历史未改动且同时追加用户消息时复用；修改已有指令内容仍重建 |
| 交回工具结果时修改推理强度、摘要、服务等级 | `turn/settings/update`，需 `step_model_switching` | 在线程配置中启用官方功能；所有结果和身份校验通过、取得新请求额度后更新，确认 `applied` 才回答回调 |
| 工具等待期修改输出格式或工具目录 | live settings 不支持这些字段 | 完整历史重建；不修改运行中的工具注册或输出约束 |
| 完成轮次后修改模型 | `turn/start.model` 可切换下一轮模型 | 显式提供推理强度，且目标模型在进程已净化的目录内时可继续同一线程；仍校验账户、Key、当前分组授权和完整历史 |
| 工具等待期修改模型，或切换模型时省略推理强度 | 运行中模型切换与新模型默认值需要额外约束 | 按完整历史重建，不继承旧模型的默认推理强度 |
| 修改 verbosity、顶层 instructions | 配置属于线程 | 按线程配置隔离，完整历史重建 |
| 客户端编辑、删减或替换旧历史 | `thread/inject_items` 只能追加；已加载线程不能通过 resume 替换历史 | 重建独立线程，保证模型看到客户端实际提交的历史 |
| 回退到旧轮次 | `thread/revert` 要求已保存的 paginated 历史；ephemeral 不支持 | 保持普通对话正文不落盘，回退后按客户端完整历史重建 |
| 从旧轮次分支 | `thread/fork` 需要可读取的源线程历史 | 当前普通 ephemeral 线程不提供源存储历史；子/分支身份独立，首次可继承父账户，聊天状态按完整历史重建 |
| `thread/resume.history` | 官方标为不稳定、Cloud 专用；不能替换已加载线程；源码将外部历史按 Forked 初始化 | 不作为保持原线程 ID 的历史替换入口 |

工具等待期的参数更新只影响之后的生成，不改变已发送响应。RPC 拒绝、目标不可用、返回未知状态、连接错误或取消都会结束当前请求并清理所属线程；不回答剩余回调，不自动重放模型请求。输出格式、工具定义、逻辑身份、Key、当前分组授权、账户代次和完整历史校验继续生效，兄弟线程不能领取回调。

账户软亲和的滑动有效期默认 24 小时。原账户并发已满时默认优先等候 5 秒，可在[账户亲和设置](OPERATIONS.md#多账户智能调度)调整。原生工具等待上限为 5 分钟。原生进程按资源、健康和配置变化轮换，没有固定 30 分钟寿命。这些均不控制上游 Token 缓存有效期。普通原生请求的 `prompt_cache_key` 用于本地账户选路，也可与[完整分叉信息](RESPONSES.md#原生传输与兼容范围)一起区分分支。它不能单独授权领取线程，原生上游缓存键由官方 Codex 生成。

本文的正文不落盘规则描述原生执行缓存和历史存储。管理员显式开启[请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)时，会将客户端请求及响应限长写入请求记录，独立于线程缓存；关闭或重启后清空，调试记录不用于恢复线程或工具回调。

原生账户的显式压缩复用 `profiles/standalone.rs` 的账户认证、代理、槽位与取消清理，通过 HTTP 向官方 Responses 上游提交唯一的 `compaction_trigger`。正文和返回条目仅保存在请求内存，不创建压缩线程或 rollout；加密条目及其字段原样返回，不合成密文。上游失败或断线不重放请求，终态用量单独结算，未知缓存用量保持未知。普通 Responses 线程使用 ephemeral，内部自动压缩可继续同一线程。导出客户端配置启用远程压缩 v2；客户端安装压缩结果并替换历史时，中转站按完整历史重建原生线程。

## 按资源压力回收

原生缓存优化开启时，每个共享 Responses 进程默认容量为 64 个存活线程及 128 MiB 上下文数据，可通过 `BRIDGE_NATIVE_MAX_THREADS`（1–256）和 `BRIDGE_NATIVE_CONTEXT_BUDGET_MIB`（32–1024 MiB）调整，重启生效。资源充足时没有空闲线程固定 TTL；资源不足时优先淘汰同一逻辑身份已被后续成功对话取代的空闲线程，再按最近成功使用顺序淘汰。编辑前的线程在资源充足时仍保留，但不会被当作修改后历史直接续用。正在生成及等待工具回调的线程不属于普通淘汰候选。

普通输入只计新增原生条目，工具续接只计实际回调结果，原生输出去重记账；回传完整历史不重复计入预算，Token 用量结算保持原协议。单线程超预算在完成后关闭；工具等待超预算通过原有中断守卫清理。64/128 为工程起始值，不是最优值或 RSS 硬限制。

官方卸载通过取消订阅并确认关闭完成，不重建兄弟线程。确认后清除 RPC 事件通道、回调索引和预算；5 秒内无法确认则按已有机制退役进程。临时会话目录仍等进程退出才释放，每进程累计 256 个已卸载目录后轮换。额外进程空闲 120 秒回收，账户亲和 TTL 和上游缓存有效期各自独立。

存活线程预算包含预留、运行、空闲、等待工具和关闭中的状态；仅在确认原生线程关闭后返还容量。取消订阅 RPC 成功不是关闭确认，必须收到 `thread/closed` 或通过完整分页的 `thread/loaded/list` 确认线程已不存在。`BRIDGE_NATIVE_CACHE_REUSE=0` 时，上述两项启动配置不生效，使用 32 线程／64 MiB 累计预算与关闭优化时的工具收尾策略。

## 验证方法

`responses::` 库测试覆盖历史匹配、逐轮设置和工具续接，`profiles::resources::` 与 `rpc::reclamation::` 分别覆盖预算及关闭确认。安装版的并发、参数、压缩、资源回收和历史能力探测入口统一见 [开发检查](DEVELOPMENT-CHECKS.md#验证边界)，按本次改动选择执行。

历史能力探测使用 localhost 合成上游和隔离目录，核对回退、分支、历史读取与替换的实际支持范围。当前实现不启用实验存储；客户端回退或改写历史时保持完整历史校验并重建线程。升级安装版后需重新探测，不能从 RPC 名称或单项能力可用推断其他接口可用。

可用 `python3 scripts/test_native_cache_audit.py --binary target/release/codex-relay --cases compact_replay scoped_fork` 验证精简回传的工具回调和模型输入前缀，以及代理清理会话标识后，两个同源分支交替续聊时的缓存键稳定性与历史隔离。模拟用量只验证透传和结算，不证明真实缓存命中率。探测报告由脚本在本机生成，文档不保存单次运行结果；默认 Rust 测试不能代替安装版验证。

## 官方依据

- [App-server 会话、轮次、分支与设置接口](https://learn.chatgpt.com/docs/app-server)
- [官方 turn 协议定义](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/src/protocol/v2/turn.rs)
- [官方线程请求处理](https://github.com/openai/codex/blob/main/codex-rs/app-server/src/request_processors/thread_processor.rs)
- [官方 live settings 回归](https://github.com/openai/codex/blob/main/codex-rs/app-server/tests/suite/v2/turn_settings_update.rs)
- [Prompt caching 的公共前缀条件](https://developers.openai.com/api/docs/guides/prompt-caching)

官方能力和安装版行为可能变化；扩展支持时应同时检查协议、实现及安装版抓包，不能只根据方法名或模拟 RPC 测试判断可用。

## 显式压缩验证

官方客户端可用 `thread/compact/start` 触发压缩。中转站需要把上游返回的 `compaction.encrypted_content` 交给该客户端，供它安装压缩结果并续聊。目前服务端 app-server 的临时线程只报告 `contextCompaction` 完成，未通过 RPC 导出该条目。直接调用后再发送 HTTP 请求会重复压缩。因此[账户压缩传输](../crates/relay/src/profiles/compaction.rs)只发送一次 HTTP 请求，校验并返回上游原始加密条目。连接和身份隔离规则见[压缩与终态](RESPONSES-COMPATIBILITY.md#压缩与终态)。

`scripts/test_account_concurrency.py --explicit-compact-only` 验证这条执行路径；`scripts/probe_native_memory_compaction.py` 及其 `--flags-only` 模式用于复验安装版 RPC 的压缩与结果导出能力。按改动选择执行，环境与完整命令见 [开发检查](DEVELOPMENT-CHECKS.md#验证边界)。
