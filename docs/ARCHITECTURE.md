# 后端模块与维护边界

项目保持单个 Rust 服务、单个运行数据目录和 React 管理界面。模块化在进程内完成，管理 API 和客户端协议仍使用现有入口。

Codex Relay（Codex 中转站）的 Rust 源码位于 `crates/relay/`，crate 导入前缀为 `codex_relay`。命名约定见 [项目名称与图标](#项目名称与图标)。

## 开发阶段约定

项目尚未正式发布，接口、配置、公共导入路径和数据库格式按当前设计直接调整，不保留旧开发版本的兼容层或迁移路径；修改时同步更新调用方、测试和文档。文档只描述当前实现与使用方法，不保留已失效的操作步骤、修复日记或阶段性验收记录。

数据库启动时初始化空库或校验当前结构。校验失败会报错并保留数据，程序不自动清空或重建；需要重新初始化开发数据时，先停止服务并备份，再由管理员处理。

## 原生安装与身份检测

公共入口仍在 [installation.rs](../crates/relay/src/installation.rs)。它组织安装准备、独立程序校验、桌面签名与后端版本核对。运行模式、更新周期和故障处理见 [Codex 安装与更新](CODEX-INSTALLATION.md)。

| 修改内容 | 主要入口 | 维护约束 |
| --- | --- | --- |
| 应用包布局 | [discovery.rs](../crates/relay/src/installation/discovery.rs) | 从 macOS 应用包或 Windows Appx 包定位候选文件。常规安装无需运行桌面。 |
| 进程识别 | [process.rs](../crates/relay/src/installation/process.rs) | 常规路径未命中时可按进程树定位。显式传入 `prepare --desktop-pid` 时只检查指定进程。 |
| 桌面客户端身份 | [archive.rs](../crates/relay/src/installation/archive.rs) | 从 `package.json.main` 定位入口目录，跳过 `node_modules`。仅识别 `clientInfo` 或 `--startup-client-info` 中的已知身份，允许字段换序、引号与空白变化。校验包名、产品名和版本，多个候选脚本返回错误。最多扫描 256 个脚本、合计 128 MiB，不执行归档代码。 |
| 安装记录 | [cache.rs](../crates/relay/src/installation/cache.rs) | 区分首次发现、账户接入校验和推理复用。新安装校验通过后才原子替换 `.cache/launch-config.json` 并通知后台。 |
| 临时故障 | [validation.rs](../crates/relay/src/installation/validation.rs) | 只允许复用当前服务已校验的匹配实例。重试不延长宽限期，身份、签名或完整性校验失败时禁止复用。 |
| 后台检查与旧实例回收 | [watch.rs](../crates/relay/src/admin/native_runtime/watch.rs) | 启动和定时检查调用 `check_saved`。回收任务独立运行，安装变化后使旧能力记录过期。 |

本机连接和账户接入使用 `read_for_inspection`，可在定时检查前发现版本变化。自动模式重新发现安装。手动指定的程序摘要变化时，先禁止使用失配记录，再唤醒后台检查器。同一记录的并发检测共享校验结果，最多等待 20 秒。检查器在原有管理互斥范围内识别托管程序，托管程序不接受摘要变化。独立模式按原路径重新验证版本与初始化协议。等待结束后再次核对模式、路径和摘要，防止检测期间切换到其他程序。推理不等待这次检查，也不逐请求计算摘要或扫描归档。

独立模式在保存指定路径时读取 Codex 版本、计算程序摘要并验证初始化协议，无需桌面或 ASAR。Windows、macOS 和 Linux 均提供托管安装和独立模式。`installation/managed/` 下载、校验和管理官方二进制。先查询 GitHub 的 `openai/codex/releases/latest`，仅接受非草稿、非预发布的 `rust-vX.Y.Z`。接口不可用时改查 npm 的 `@openai/codex/latest`。同次安装复用已验证的 GitHub 平台文件信息，指定版本时按标签查询。下载单文件发行包校验 SHA-256，下载源不可用或缺少对应架构时只回退到同版本 npm 平台包并校验 SHA-512。元数据异常或校验失败立即停止。两条路径都只写入指定的后端程序，检查架构并复用独立安装校验。管理接口 `POST /api/native-runtime/settings` 在安装锁内将 `autoUpgrade` 与检查记录一同持久化到 `native-codex/check.json`，默认关闭。手动检查只查询版本。仅后台检查可在开启自动升级后继续安装，要求已保存的托管路径、版本和摘要匹配，并且稳定版高于当前版及回退前的版本。

手动安装或启用已选中的托管版本时，先核对保存的配置、版本记录、程序路径和磁盘 SHA-256。确认一致后直接返回，不启动校验进程、不暂停账户，也不改写启用记录。

切换前在隔离环境中启动校验，不使用账户凭据。校验失败时，若进程未启动或已确认退出，清理本次解压和校验目录。无法确认进程树退出时保留目录。手动切换前检查取消状态和配置冲突，随后暂停原生账户准入和推理注册，取消在途原生请求和待答工具回调。API Key 直连账户仍可接收请求。自动升级每秒重新核对账户类型、调度租约和推理登记。只等待原生账户的请求、登录、维护和工具回调结束，再暂停原生准入。API Key 直连流量不会阻塞切换或旧版本清理。取消等待会保留已下载的版本。

托管安装和修复每次在 `native-codex/staging/` 下创建独立临时目录，下载和解压都在其中完成。解压任务持有安装锁，异步任务被丢弃时也不会提前解锁。解压后删除下载包，安装成功时将目录原子移入 `versions/`，修复只移出校验通过的程序。校验进程退出状态不明时保留临时文件。

手动删除和自动淘汰共用同一条路径。在安装锁与原生账户空闲检查保护下，将旧版本目录原子移至 `staging/.remove-<UUID>`，再从版本列表卸下。释放调度锁后立即尝试删除文件。失败或中途退出时，临时区中的目录本身就是待清理记录，不依赖版本列表或历史队列，也不会影响后来重新安装的同版本。

`installation/managed/staging.rs` 在服务启动时及之后每 60 秒检查残留，不依赖自动升级开关。持有原生环境操作互斥和 `install.lock` 时先检查整个 `staging/`。当前程序缺失时，沿路径向上查找最近仍存在的目录，确认真实路径位于临时区外才继续。遇到无法解析的链接、权限错误、配置引用、进程占用或临时区内的符号链接时，跳过本轮。清理只处理临时区内的文件，不扫描同级的 `.install-*`、`.remove-*` 或系统临时目录。

管理台升级统一提交 `install`，即使已下载也由后端核对版本顺序，低于当前托管版时拒绝。版本列表的 `activate` 允许显式回退。校验已安装程序时，在阻塞任务中计算一次 SHA-256，先核对摘要再启动，复用该摘要生成安装信息。自动升级如经历空闲等待，暂停准入后单独复核摘要。停止旧进程前和提交配置前均检查版本记录与文件状态。

托管版本列表的 `needsRepair` 表示程序缺失或已检测到摘要不匹配。管理接口 `POST /api/native-runtime/actions` 接受 `{"action":"repair","version":"0.180.0"}`。只修复有有效版本记录的程序。下载和隔离启动在准入锁外完成，提交时检查当前配置、版本记录、文件状态、原生账户空闲和目录占用。只原子替换原路径下的可执行文件，不切换版本、不改动回退记录。

两种切换都在调度锁外等待原生租约释放，并与账户配置、本机检测互斥。复用账户停止流程，取消未完成的登录，逐个确认主进程及共享执行器的进程树退出。停止失败或清理超过 60 秒时保留原安装记录。退出、超时和任务丢弃都会释放暂停守卫。成功时在调度锁内复查退出、取消及配置冲突后原子替换安装记录，随后恢复准入并预热已启用的账户。切换期间新到的原生请求沿用队列限制及截止时间，已中断的请求不自动重放。重新启用已安装版本时使用本次校验时间作为 `preparedAt`。

切换成功后在托管目录的 `history.json` 记录当前版、上一次实际启用的版本及待清理版本的安装时间。自动清理与手动删除共用准入、进程占用和当前配置检查，锁内移出版本目录，锁外递归删除。仍在使用时延迟重试。手动路径也可通过 `prepare --codex-path` 配置。Linux 不自动发现桌面，诊断不调用 Windows 工具。安装检测及诊断入口见 [开发检查](DEVELOPMENT-CHECKS.md#安装识别与诊断界面)。

## Operations：调度与运行记录

独立图片入口位于 `images.rs`，传输选择位于 `profiles/images.rs`，结算位于 `operations/images.rs`。兼容请求优先进入 `profiles/native_tools.rs` 的原版工具会话；参数不兼容或准备阶段确认工具不可用时，在原生 turn 发出前选择 `profiles/standalone.rs` 的认证加 HTTP 直连。图片复用 Key、分组、能力开关与并发调度；原生工具使用独占槽位并在图片完成后停止进程，不重放未知结果。默认记录不保存图片正文；请求原文调试开启时按客户端请求及响应的采集规则限长保存，见 [请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)。

外部调用方继续从 `codex_relay::operations` 导入 `Operations`、`Lease`、配置和查询类型。`operations.rs` 只声明子模块、导出公共类型，并保存跨模块共享的状态结构。子模块保持私有；原有 `runtime` 公共路径保留。

桌面独立搜索入口位于 `search.rs`，传输分支位于 `profiles/search.rs`。`upstream/bindings.rs` 以独立搜索命名空间固定账户及传输模式，只保存路由摘要。原生搜索在线程内保留引用，`warm::Worker` 的 `tool_sessions` 与 Responses 会话隔离，受同一进程池容量、空闲和健康回收边界约束。同一 Key、分组和搜索 ID 串行执行。只有完整上下文相同或追加时才复用原线程。已绑定的搜索会话沿用保存的传输模式，失效引用明确报错。API Key 和不兼容独立参数使用直连。`client_api.rs` 的已认证 fallback 负责记录未知路径和错误方法拒绝。

`profiles/native_tools/search_commands.rs` 用锁定版本的 `SearchCommands` 检查原生工具能否保留命令。新会话的论文检索、子查询域名限制、完整网址打开或查找及不支持的扩展在发送前选择直连。原生路径在还原引用后核对模型的 `web.run` 调用参数，等到终态再交付或拒绝结果，保留已确认用量。Responses 原生搜索工具的域名排除限制在 `responses/compatibility.rs` 过滤字段前拒绝。

桌面对话窗口向前滑动时，`profiles/native_tools.rs` 先检查交叠的完整用户消息和命令独立性。通过后持有原槽位，调用 `close_idle_thread` 确认旧线程关闭，再启动带独立引用的新线程。没有交叠且能独立执行的双用户消息片段可另开一条线程，最多同时保留两条。两条线程沿用同一串行锁、进程和累计预算，引用不能互用。只有收到轮次完成事件且确认失败线程已关闭时，才可在结果校验失败后保留另一条线程。搜索线程设置 `thread_unload_delay_secs=0`，仅在取消订阅后立即卸载。无法确认关闭时沿用原有进程清理路径，不发出新轮次。详见[桌面独立搜索](RESPONSES.md#桌面独立搜索)。

| 文件 | 修改什么功能时查看 |
| --- | --- |
| `operations/storage.rs`、`schema.rs`、`schema.sql` | 数据目录独占锁、SQLite 打开、当前结构初始化与校验、重启后的中断恢复 |
| `operations/settings.rs` | 配置类型、全局并发与队列、模型映射、revision 校验和统一保存 |
| `operations/settings/connection.rs` | 连接与调度设置的批量校验和保存 |
| `operations/settings/accounts.rs` | 本机连接、账户注册、并发策略、账户所属分组及删除 |
| `operations/proxy.rs` | 账户代理读取与更新 |
| `operations/settings/groups.rs` | 分组创建、修改、删除与批量调整成员 |
| `operations/settings/snapshot.rs` | 在同一把锁内按管理页面生成只读快照，按需读取账户健康与额度 |
| `operations/activation.rs` | 账户启用状态、保留路由配置、停用后的空闲等待与维护容量验证 |
| `operations/admission.rs` | 路由选择、权限与容量判断、公平入队、请求记录创建、即时占额 |
| `operations/scheduler.rs`、`scheduler/` | 综合评分、探索、原生账户亲和绑定、准入续期与失效、父线程继承及对应测试 |
| `operations/queue.rs` | 排队查询、管理员取消、服务退出、等待唤醒、出队占额、等待任务丢弃 |
| `operations/lease.rs` | 执行完成记录、释放额度、未完成租约被丢弃时的取消记录 |
| `operations/history.rs`、`operations/history/usage.rs` | 请求历史筛选与分页、汇总与趋势、清空已结束的请求记录 |
| `operations/request_content.rs` | 失败请求参数与响应的脱敏、裁剪及按需读取 |
| `debug_capture.rs`、`operations/debug_content.rs` | 可选请求原文采集、按调试版本写入、关闭或重启后的清理；不参与续聊恢复 |
| `operations/api_keys.rs`、`operations/api_keys/transfer.rs` | 密钥的有序分组授权、认证、编辑和备份导入导出 |
| `operations/model_trace.rs`、`operations/model_trace/updates.rs` | 模型检测状态、结果与更新包持久化 |
| `operations/inference.rs` | 推理路由管理、用量字段与汇总、模型执行结果记录 |
| `operations/telemetry.rs` | 执行阶段、时延、交付与清理结果 |
| `operations/runtime.rs` | 原生模型能力目录、账户健康状态、冷却与能力校验 |
| `operations/rate_limit.rs` | 原生和 API Key 直连账户的限流退避、单请求恢复探测和临时并发上限 |
| `operations/isolation.rs` | 账户认证和连接故障隔离、按目标模型暂停及恢复 |

## 状态一致性约束

- `Operations::inner` 中的配置、活动请求、等待队列、轮询游标和数据库写连接共享同一把锁。容量检查与占用、取消与出队、账户迁组与请求准入必须在同一个临界区完成。执行期间按请求 ID 匹配活动记录中的账户、Key 和分组，账户迁组不影响本次执行。Key 状态、模型授权和路由仍须复核。新请求、出队、续聊和追加输入按当前成员关系检查。
- 持有这把同步锁时，不执行原生进程启动、模型请求或其他异步等待。等待者先注册通知，再检查容量，避免错过完成通知。
- 需要记录的请求先写入历史，再发布活动或排队状态。非排队的管理任务 `auto_start` 和 `quota_refresh` 只登记活动状态。租约沿用准入时的记录决定，未创建记录的任务在完成、取消或丢弃时跳过状态与失败内容写入，仍释放名额并通知等待者。所有排队请求都保留记录。实际写入失败时仍触发存储保护，退出时必须释放等待者。
- 即时准入和出队都通过 `quota::journal` 认领额度探针。共享身份的探针与请求进入运行态必须在同一事务提交，失败时不能发布活动租约。代理切换会标记切换前的活动请求，即使后来切回同一代理，这些请求的结算也不会改变新连接的隔离或额度恢复状态。
- 纯直连分组在排队前跳过原生请求预解析，仍按直连 JSON 大小计算队列预算。含原生路由的分组继续匹配完整续聊上下文。批量操作从调度锁内读取版本、服务状态及必要的分组信息，避免为每个账户重复汇总概览和额度用量。
- 排队明细复用入队时写入日志的名称和时间。等待者由调度通知、密钥到期或原始截止时间唤醒，全部候选账户处于限流冷却或异常隔离时按最早恢复时刻唤醒，若不早于原截止时间则拒绝。其余情况常规兜底检查间隔 2 秒，存在恢复条件时沿用 250 毫秒检查。续聊认领发送通知，已观察到的认领标记持续到本次准入结束。
- 持久续聊绑定在锁外计算指纹，在授权事务内用 `json_each` 批量校验绑定和到期时间。直连接受的输入包含至少 128 个不同加密指纹时，写入前先在调度锁外异步排队，让短请求和流式校验可在大批写入之间执行。原生请求在选路、续期和结果发布时复用同一批去重指纹，生成中追加的输入单独计算。已接受的历史与输出在同一事务中发布。同一归属且距上次写入不足 1 小时的绑定跳过重复更新，过期记录、超出当前有效期的记录和元数据变化仍按当前规则处理。跳过写入也须核对归属，任何仍有效的加密指纹归属冲突都会使本批写入和计数回滚。概览计数在只读快照中扣除已过期绑定。后台清理遇到调度锁占用或其他数据库写入时让出并稍后重试，每批清理最多 256 条，写入超预算时在原事务内限量回收过期项并按仍有效的记录重新检查容量。
- [直连错误分类](../crates/relay/src/upstream/failure.rs) 只读取结构化字段，等待时间使用官方 `RetryAfter` 的单调时钟截止点。失败的追加轮次可同时保留先前已确认的用量和当前等待截止点。`Lease::finish_observed` 将限流提示交给账户冷却逻辑，服务拥塞与策略容量不会触发限流降并发。
- [直连进度计时](../crates/relay/src/upstream/progress.rs) 覆盖 B 方案的普通 Responses 和 API Key 直连。提交和等待第一条有效响应共享同一时限。后续读取用有效进展刷新时限，不因心跳、响应头或控制命令重置。详见[直连等待与错误处理](RESPONSES.md#直连等待与错误处理)。
- `rpc/remote_error.rs` 仅在数值错误码和官方固定消息均匹配时返回 `RPC_QUEUE_FULL`。预连接阶段只释放尚未启动的预留项，已提交的原生轮次不会重发。`operations/history/usage.rs` 的 `queueFull` 汇总中转等待队列拒绝和原生拒绝，两个来源仍按各自的执行阶段记账。
- `Lease` 和等待者的 `Drop` 负责清理未完成工作。修改这些路径时同时检查正常完成、取消、超时和任务被丢弃的情况。
- 已配置路由的账户可分配多个客户端执行租约；登录、凭据导入与原生维护租约保持账户级互斥。冷却恢复阶段额外限制一个探针请求，不依赖账户并发值等于1。

- 数据库由 `storage.rs` 打开，`schema.rs` 初始化并校验当前结构，基础表定义位于 `schema.sql`。首选分组存入 `api_keys.group_id`，备用分组按 `priority` 存入 `api_key_fallbacks`。仅空库会在同一事务内写入默认设置并创建基础表、备用分组表、模型检测表、历史指纹表和派生结构（`api_keys/schema.sql`、`model_trace/schema.sql`、`response_state/schema.sql`、`derived/schema.sql`）。绑定条数和逻辑字节数由触发器在写事务内增量更新，回滚一并生效。已有数据库版本不符、缺少必需结构或设置记录、密钥格式不符时拒绝打开，保留原数据。增加字段时同步更新定义与校验，不在查询路径临时建表。
- 账户配置、关联订阅清理、凭据失效时的额度清理及删除账户时的路由绑定清理在同一数据库事务中提交，成功后再更新内存配置和运行缓存；写库失败保留修改前的状态，账户删除保留待重试标记。
- 历史统计与账户用量使用独立的 SQLite 只读连接，在 WAL 读事务中取得一致快照；读取不访问 `Inner`。管理接口先异步排队再进入后台阻塞线程，最多一个统计任务执行。汇总、三个维度的排行和 24 段趋势共享一次扫描，明细按需在同一快照中读取。历史查询按筛选、时间边界和读取模式缓存最多 8 项。只读连接的 `PRAGMA data_version` 变化时丢弃旧结果。所有调度与写入仍共用 `Inner` 锁。
- 展示额度时，在 `Inner` 内取得账户和窗口边界，释放锁后通过独立的 SQLite 只读连接在同一 WAL 快照中计算窗口用量。本地用量按账户与窗口边界缓存，数据库提交、窗口过期、时钟回退和未来记录进入时间范围时重新判定。后台额度维护只提取调度证据，不触发展示用汇总。最近活动按推理完成时间判断，仍在排队或执行的推理视为活跃。
- 自动历史清理在后台线程中分批执行，每批最多 1,000 条并释放调度锁。接收请求不触发清理；手动保存时在首批删除的事务中提交设置和待回收记录的截止时间。每个数据库连接初始化时建立 `retained_requests` 临时视图，历史查询统一使用该视图，按同一快照排除尚未物理删除的记录并保留在途与排队请求。最后一批删除提交时清除截止时间。清理任务的互斥锁在获取 `Inner` 前取得，批次间不持有 `Inner`。
- 模块之间的内部辅助方法最多使用 `pub(super)`，不因拆文件扩大对外 API。

模块拆分不改变调度状态的锁顺序与一致性约束。只读历史快照与调度写入分离，但容量检查、记录写入和状态转换仍在同一临界区内完成。

软账户亲和的建立和续期位于请求记录写入成功后的准入临界区。独立会话因原账户停用或额度耗尽而分流时，准入记录候选账户。仅在成功结算、绑定仍有效、授权和路由未失效、绑定版本与最近准入序号仍匹配时更新首选账户，完成时不延长有效期。同一 Key 下，独立且明确的线程或会话 ID 跨模型共用首选账户，推导出的分支身份、缓存提示和历史摘要继续按模型隔离。选路仍校验当前分组、账户和目标模型的授权。父线程提示只能影响子线程首次账户选择。亲和设置持久化，绑定仅保存在内存中；详细规则见 [多账户智能调度](OPERATIONS.md#多账户智能调度)。

### 账户内执行器池

`profiles/pool.rs` 管理账户的有界进程槽位，`profiles/shared.rs` 协调共享 Responses。账户准备锁和槽位锁覆盖进程选择、必要的启动、会话领取及预算预留；释放前必须取得活动读租约。`prepare_shared_route` 在释放选择锁后读取认证和配置，同一次 `config/read` 的快照用于路由校验与摘要。完整历史匹配在锁外计算，领取时复核快照，防止并发请求消费或延长同一会话。

推理请求显式指定模型。`Provider::route_identity` 统一定义路由校验、续聊绑定、能力目录、额度、订阅、限流和调度状态的身份，不包含本机默认模型；更新默认模型或刷新其路由快照不会撤销这些状态。提供方、上游地址、认证身份标识、传输头名和 MCP 列表仍须一致。请求模型继续单独参与授权、续聊与调度隔离；原生配置摘要同样排除默认模型，避免打断存活的工具回调，其余原生配置继续参与进程及线程复用检查。入口在查找绑定和调度前对请求中的 `model` 应用一次[模型映射](CLIENT-ACCESS.md#模型映射)，并校验 Key 对原始和目标 ID 的权限。混合分组转入原生执行时沿用已准入的目标模型。

每个启用的原生账户预热并保留一个已认证、路由已校验的实例。预热本身不发送模型请求。账户就绪后由独立的[模型降智检测](ACCOUNT-MANAGEMENT.md#模型降智检测)任务执行默认开启的启动检测。额外实例按空闲策略回收，进程池受账户并发高水位限制。后台仅在账户空闲且仍允许接入时补齐常驻实例。资源不足只拒绝新预留，已预留请求仍可完成。线程、字节、工具等待及目录轮换上限统一见 [缓存与资源边界](NATIVE-CACHE-CAPABILITIES.md#按资源压力回收)。

`installation/validation.rs` 将本次服务运行中通过校验的安装记录与临时故障的截止时间关联。仅安装文件缺失、桌面或后端发现失败、指定查询超时允许复用。首次临时故障起计 30 分钟，使用单调时钟。重试不续期，其他错误立即终止复用，直至再次校验成功。启动校验失败或安装记录变化时不能沿用旧记录的授权。普通 Responses 和可续用的原生工具会话只能选择安装记录完全一致、健康且配置兼容的原有进程，继续检查模型、路由、凭据与上下文。无法匹配时不得为腾出槽位而取消工具回调或替换现有进程。

后台校验已保存的安装失败后，`admin/native_runtime/watch.rs` 仍按独立的 10 秒周期回收空闲进程。回收使用内存中的安装记录，不重新扫描安装文件。临时故障的复用期内保留匹配的常驻实例，到期后停止新的复用，空闲时按原有流程回收。失败记录不能替换工具回调所用的已验证运行环境。回收时比较安装记录的 `preparedAt`，保留记录比本次校验对象更新的实例。被占用的槽位、正在登录的账户和仍持有活动租约的进程留到下一轮检查。进程停止失败时保留槽位和工作目录，留待后续回收重试。

原生长会话、独立图片和搜索使用各自的独占执行路径；显式压缩通过 `profiles/compaction/host.rs` 在槽位锁内取得兼容进程的活动读租约，释放槽位锁后校验账户路由。认证头准备完成后释放读租约，HTTP 发送和取消仍由 `profiles/standalone.rs` 管理。没有可借用进程时，独占认证优先选择空槽位或在账户上限内扩容。压缩正文只经过内存。独立工具的路由校验、地址和认证头配置使用同一次原生配置读取的快照，避免校验后重新读取并采用其他配置。账户检查仍使用主槽，由调度层的维护互斥防止覆盖客户端请求。主槽仍持有活动请求或待答工具回调时，启动实例、账户检查、接入和能力检查返回 `BUSY`，不等待停止该进程，也不取消已有回调。

### 请求执行与资源移交

普通 Responses 的入口和 HTTP/WS 交付位于 `responses.rs`；原生执行协调位于 `responses/execute.rs`，准备和事件收集分别位于 `execute/prepare.rs`、`execute/stream.rs`。HTTP 响应结束、原生 turn 完成、原生 thread 关闭是三个不同的边界。

```mermaid
flowchart TD
    A[请求校验与准入] --> B[取得请求 Lease]
    B --> C[选择进程和会话，预留预算，取得 Activity]
    C --> D[释放选择锁，验证认证和路由]
    D --> E[启动 turn 或领取并回答工具回调]
    E --> F{原生事件结果}
    F -->|turn 完成| G[确认完成，保存可复用会话]
    F -->|可保留的工具等待| H[TurnGuard 和事件接收器移交 Waiting]
    G --> I[结算请求 Lease，交付终态]
    H --> I
    I -->|工具响应成功移交| J[等待客户端工具结果]
    J -->|下一请求重新校验与准入| A
    F -->|取消、失败或不可保留| K[中断本 turn，等待完成确认]
    J -->|过期、撤权或资源压力| N[等待守卫中断清理，不再结算旧请求]
    K -->|确认清理| L[释放所属资源]
    K -->|无法确认| M[标记退役，后台等待兄弟请求后退出]
    L --> I
    M --> I
```

准备阶段仅按现有条件重试；一旦发出原生 turn 或工具结果，结果未知也不能重放。工具续接必须先取得新请求额度、确认所有权并校验整批结果，再更新允许的逐轮设置。设置更新前、更新完成后及首个回调写入前均检查等待状态；准备期间已结束、产生新输出或发生压缩的轮次不能接收旧工具结果。账户软亲和只用于选路，不能授权领取线程。

| 资源 | 持有者及获取时机 | 移交与释放条件 |
| --- | --- | --- |
| 请求并发额度 `operations::Lease` | 准入时原子占额，交给请求任务 | 正常结算或 `Drop` 释放；工具等待期不占请求额度 |
| 账户取消注册 | 每个执行任务独立注册；保留的工具等待也登记 | 随任务或等待状态清理，不删除兄弟请求注册；账户停止先阻止新注册并取消全部记录，再等待执行器 |
| 进程读租约 `warm::Activity` | 选择锁释放前取得 | 可随 `TurnGuard` 跨请求持有；退役需要等待所有读租约释放，不能为单请求杀死共享进程 |
| 原生 turn `TurnGuard` / `Waiting` | 发出 turn 或原子领取工具等待状态 | 确认完成后 `disarm` 移交保护；丢弃时异步中断并清理，期间继续持有 Activity |
| 交付票据 `Handoff` | 保留工具等待后，在交付终态前发布 | 允许后续请求领取；交付失败或未完成票据被丢弃时撤销等待状态 |
| 线程预算 `resources::Reservation` | 选择会话时预留，随后绑定线程 | 只有确认线程关闭才归还账本容量；未完成的预留被丢弃时退役所属进程 |
| 会话目录 `Worker.directory` | 启动进程时创建，各线程使用子目录 | 进程树退出后统一释放；线程卸载不提前删除目录 |
| 原生诊断日志目录 | `backend/process.rs` 为每个 app-server 创建独立的临时目录，通过 `-c log_dir` 指定 | 进程树退出后清理。启动取消或最后一个持有者被丢弃时，由进程守卫接管清理。无法确认退出时保留目录 |

`backend/logs.rs` 在启动子进程前锁定归属文件，启动后写入目录名和原生进程号。服务通过 `TaskTracker` 管理清理任务，启动时立即扫描，之后每小时在阻塞线程上执行一次。扫描只在取得独占锁并确认进程退出后检查目录内容，逐项核对 SQLite 日志文件和占用状态，仅删除经过检查的文件与空目录。进程号被复用、目录包含未知内容或检查失败时跳过。退出时等待本轮扫描结束。

`profiles/resources.rs` 的账本状态如下。每次预留递增 Token 版本，旧任务的迟到清理不能释放新持有者的容量。所有状态均计入线程及字节预算；预算只累计新增输入、工具结果和去重输出，不等于 RSS，也不猜测自动压缩释放的字节数。

| 状态 | 含义 | 后续转换 |
| --- | --- | --- |
| `Reserved` | 已占预算，尚在准备 | 绑定线程后进入 `Running`；准备失败由预留守卫触发退役 |
| `Running` | 当前请求正在执行 | 可保留会话进入 `Idle`，工具移交进入 `Waiting`，其余进入 `Closing` |
| `Idle` | 已完成且可复用，也是普通 LRU 回收候选 | 再次领取进入 `Reserved`；回收进入 `Closing` |
| `Waiting` | 原生 turn 等待客户端工具结果 | 再次领取进入 `Reserved`；过期、撤权或资源压力触发中断清理 |
| `Closing` | 清理已开始，仍占预算 | 确认关闭后移除；失败则退役进程，不提前返还容量 |

RPC 通知和工具回调按 threadId 隔离。`TurnGuard` 从执行、工具等待到清理始终持有原始事件接收器，清理被取消时也不丢弃已排队的完成证据。取消发送 `turn/interrupt`，以 threadId 和 turnId 均匹配的 `turn/completed` 确认结束；即使中断回执失败或缺失，已确认的完成事件仍有效。线程卸载须收到 `thread/closed` 或通过完整分页的 `thread/loaded/list` 确认已不存在。仅有 RPC 成功回执不足以释放通道、回调索引或预算。无法确认时退役进程并等待兄弟请求；后台清理也持有账户注册和活动保护。

| 需要保持的约束 | 定向回归位置与用例 |
| --- | --- |
| 工具结果继续同一 turn，设置失败不回答或重放 | [continuation/tests.rs](../crates/relay/src/responses/continuation/tests.rs)：`tool_results_resume_the_same_turn_and_usage_is_per_response`、`rejected_or_unavailable_settings_never_answer_tools_or_replay` |
| 工具续接准备期间发生终态、输出或压缩时不提交旧回调 | [continuation/pre_submit_tests.rs](../crates/relay/src/responses/continuation/pre_submit_tests.rs)：`queued_invalidation_during_resume_preflight_never_answers_old_callbacks` |
| 清理沿用原接收器，精确终态优先于中断回执 | [continuation/tests.rs](../crates/relay/src/responses/continuation/tests.rs)：`cancelled_cleanup_attempt_keeps_its_original_notification_receiver`、`terminal_confirmation_wins_over_a_rejected_or_missing_interrupt_reply` |
| 未交付的工具等待先完成中断清理，再关闭上下文 | [profiles/shared/tests.rs](../crates/relay/src/profiles/shared/tests.rs)：`cancelled_uncommitted_tool_wait_is_cleaned_before_context_close` |
| 取消、线程关闭或未完成压缩不进入复用池 | [compaction_reuse_tests.rs](../crates/relay/src/responses/compaction_reuse_tests.rs)：`unconfirmed_compaction_or_closed_thread_never_enters_the_reuse_pool` |
| 交付失败撤销、并发领取拒绝、等待过期不续命 | [profiles/continuations.rs](../crates/relay/src/profiles/continuations.rs)：`uncommitted_delivery_is_revoked_and_success_detaches_cancellation`、`unpublished_or_claimed_continuations_reject_a_second_consumer`、`expiration_cannot_be_extended_by_an_invalid_claim` |
| 旧 Token 不能释放新预留，超额线程关闭后才返还容量 | [profiles/resources.rs](../crates/relay/src/profiles/resources.rs)：`counts_live_contexts_and_fences_late_cleanup`、`oversized_input_runs_alone_then_releases_only_after_close` |
| 单请求取消与账户停止的范围不同 | [profiles/pool.rs](../crates/relay/src/profiles/pool.rs)：`cancellation_and_registration_are_per_request_but_stop_covers_account` |
| 取消订阅回执不代表关闭，分页确认不影响兄弟线程 | [rpc/reclamation.rs](../crates/relay/src/rpc/reclamation.rs)：`acknowledgement_without_shutdown_times_out_and_keeps_channel`、`confirmation_uses_all_pages_and_cleans_only_its_own_channel` |

## Responses 事件与工具

- [events.rs](../crates/relay/src/responses/events.rs) 持有同一响应的输出位置、事件序号和大小计数。修改文本、推理摘要或客户端工具事件时，分别查看 `events/message.rs`、`events/reasoning.rs`、`events/calls.rs`。[events/native.rs](../crates/relay/src/responses/events/native.rs) 按调用 ID 跟踪原生搜索和生图，核对工具类型，等执行完成通知和内部输出都到达后才发出完成事件。`events/search.rs` 和 `events/images.rs` 分别校验并转换结果，内部输出不能当成客户端回调。
- [tool_catalog.rs](../crates/relay/src/responses/tool_catalog.rs) 负责原生名称映射和调用身份匹配。[registration.rs](../crates/relay/src/responses/tool_catalog/registration.rs) 负责校验声明、转换工具和合并后续声明。[history.rs](../crates/relay/src/responses/tool_catalog/history.rs) 负责转换原生输入和历史，保持调用与结果的关联及顺序。
- 调整工具转换时一起核对注册、输出事件和历史回放。单元测试见 `events/tests.rs` 和 `tool_catalog/tests.rs`，HTTP 与 WebSocket 集成回归见[开发检查](DEVELOPMENT-CHECKS.md#按模块选择回归)。

## Responses：逻辑身份与线程复用

`responses/affinity.rs` 生成账户选路摘要，`responses/affinity/identity.rs` 从请求体、turn metadata 和请求头提取逻辑线程、会话及明确父线程身份。HTTP 和 WebSocket 逐帧请求使用相同身份规则；冲突或缺少独立身份的子线程不能领取已有聊天状态。父线程、缓存选路键和历史前缀不能替代线程或工具回调授权。

`responses/reuse.rs` 的历史指纹属于客户端已提交和已收到的完整记录；`responses/reuse/context.rs` 单独跟踪原生压缩开始、完成及检查点。确认压缩后的线程可以继续对应同一客户端记录，只注入新增内容，不将客户端旧历史重新写回压缩后的原生上下文。检查点参与会话快照相等校验，未完成或不一致的压缩不能进入复用池。工具等待期由 `Waiting::unchanged` 在后台检查、原子领取和工具结果提交前检查异常上下文变化；失效状态持续保留，不能因触发事件已被消费而重新领取。清理由原有 turn 所有权守卫负责。

`responses/reuse.rs` 区分线程稳定设置与逐轮设置，完成轮次之间可由下一次 `turn/start` 应用推理强度、摘要、服务等级和 JSON Schema 变化；同时追加新 system/developer 消息不改写旧历史。工具待答期间仅允许经官方 `turn/settings/update` 确认的强度、摘要和服务等级变化，其余设置严格匹配。请求额度、所有权和全部工具结果校验必须先就绪，设置更新成功后才能回答回调。线程与回调复用继续校验 Key、账户、逻辑身份、完整历史及当前分组授权。同一 Key 改分组后，只要原账户和模型仍获授权，可续用存活线程与工具回调。工具等待期按当前 Key 权限检查，已准入请求仍使用其原授权快照；新请求按新分组准入和结算。WebSocket 连接缓存按 Key 归属，改分组不清空，撤销或删除 Key 仍清理缓存。`response.steer` 在入队及实际执行时复核该轮的准入授权快照，换组后不能向旧分组记账的在途轮次追加输入；新轮次重新准入。参数恢复和回退条件见 [Responses 接入](RESPONSES.md#原生传输与兼容范围)及 [官方能力对照](NATIVE-CACHE-CAPABILITIES.md)，相关回归位于 `responses/reuse_tests.rs`、`responses/turn_settings_tests.rs` 与 `responses/continuation/tests.rs`。

完成轮次后的模型切换通过 `turn/start.model` 实现，要求显式推理强度以及完整历史匹配。共享进程从启动时已净化的模型目录保存每个模型的 Responses Lite 标记和摘要默认值。模型默认摘要不同，或 `parallel_tool_calls=false` 时 Responses Lite 标记不同，改用新线程以免沿用原模型的设置和工具提示。新模型不在目录中时，只在准备阶段退役并重建进程，避免原生 fallback 恢复宿主工具。切换后不保留旧模型默认强度；工具待答期间仍严格匹配模型。

[推理强度解析](../crates/relay/src/responses/request.rs) 将数字档位统一为十进制字符串。A 方案用当前工作进程的模型目录校验，B 方案和显式压缩用当前账户、路由及模型的有效目录校验。B 方案的 HTTP 与 WS 共用 [Options](../crates/relay/src/profiles/oauth/official/protocol.rs)，发送时按官方格式编码为整数。完整历史中生效的强度也用于显式压缩和请求记录。

B 方案的 [Connection](../crates/relay/src/profiles/oauth/official/websocket.rs) 记录上游握手完成时刻。[连接池](../crates/relay/src/profiles/oauth/official/pool.rs) 区分 60 秒空闲与 60 分钟总寿命，生成和增量压缩都在提交前复核。调试事件 `official_ws_discarded` 仅记录原因和连接年龄。API Key 直连先核对响应 ID，再识别连接失效，迟到的上一轮错误不能关闭正在使用的连接。见[连接失效和排队行为](RESPONSES.md#websocket-失效和原生排队)。

API Key 直连的传输位于 `upstream/transport.rs`。转发使用按账户隔离的 HTTP 客户端池，路由身份或已解析代理配置变化时替换客户端，账户停止、删除或切换代理时清除。最多保留 128 个客户端，每台上游主机最多保留 4 条空闲连接，空闲 60 秒后释放。认证头逐请求设置，连接复用不缓存授权结论。WebSocket 握手使用相同代理配置的独立连接，拒绝升级的连接不会进入 HTTP 回退请求的连接池。等待共享 WebSocket、完成握手后，以及准备回退到 HTTP 时，在实际发送模型请求前重新校验取消状态、Key、分组和账户路由。WebSocket 的清理守卫覆盖首帧发送至终止事件；发送或接收中断时丢弃连接，不重放结果未知的请求，只有收到终止事件才允许后续轮次复用连接。

直连流式响应的模型结果与交付状态分别结算。已收到的完成、失败或不完整终态及用量不因后续断连、取消或传输错误而被覆盖；终态前断开仍按实际中断原因结算。

## Admin：管理接口与服务生命周期

`admin.rs` 保留 `AdminState`、共享的 revision 输入类型和统一路由注册表。领域处理函数位于私有子模块，注册表通过 `pub(super)` 引用处理函数及其请求类型。`router`、`authorize`、`run_job`、`serve`、`serve_with_network`、`Job` 和 `AdminState` 的公共导入路径不变。

| 文件 | 修改什么功能时查看 |
| --- | --- |
| `admin/access.rs` | 管理令牌校验、会话状态、Host/Origin 与后台登录检查 |
| `admin/accounts.rs` | 创建与删除账户、启停、登录与凭据绑定、维护操作的结算 |
| `admin/activation.rs` | 账户主开关、等待任务完成后停止实例、停用账户的维护操作 |
| `admin/routing.rs` | 路由启用、账户/分组检查、模型能力验证 |
| `admin/model_trace.rs` | [模型降智检测](ACCOUNT-MANAGEMENT.md#模型降智检测)的调度、取消和更新。下载的脚本由 `model_trace/worker.rs` 在独立 QuickJS 子进程执行 |
| `admin/api_keys.rs` | 密钥管理接口、客户端接入地址展示 |
| `admin/operations.rs` | 调度设置、分组与账户策略、队列操作、请求历史和统计接口 |
| `admin/diagnostics.rs` | 管理概览、桌面调试、诊断任务及报告 |
| `admin/native_runtime.rs`、`installation/managed/` | 官方 Codex 检查、代理下载、完整性校验、版本启用、回退和清理 |
| `admin/server.rs` | 监听器启动、停止请求、信号处理与服务退出顺序 |

注册表继续在同一位置给受保护的管理路由应用 `authorize` 和请求体大小限制。会话状态与登录入口、客户端 `/v1` 路由，以及最外层公网策略与安全响应头，保留各自原有边界。增加管理接口时，应把处理函数放入对应领域文件，再在受保护路由链中注册。

停止接口只发出取消信号，统一退出流程负责取消推理、释放等待队列、等待请求和任务结束，再停止桌面调试与账户进程。停止账户、取消登录和登出使用原有维护租约逻辑，不能因调度暂停或额度占满而失去清理能力。

`admin/setup.rs` 协调账户操作。额度和订阅刷新各自使用独立的 `Refreshes` 实例，分别记录账户冷却时间，并各自最多并发两次。独立账户读取额度和订阅时按账户互斥，同一账户的编辑等待检查完成。编辑之间仍然串行，批量操作和本机共享配置检查保留全局互斥。不要持有编辑锁排队等待另一账户的检查。

持有 `account_setup` 的维护入口使用 `account_lease_now`，不得在该锁内排队等待执行额度；普通账户检查与测试聊天仍使用等待准入。接入及能力检查的临时目录由所属 Backend 持有，沿用 `warm::stop_owned` 清理；停止失败或清理任务取消时保留槽位、进程和目录，等待后续清理重试，进程树退出后才释放目录。

登录、桌面凭据关联和凭据导入先取得独占维护租约，再通过该租约撤销原路由；额度不足等准入拒绝不能改动原账户的路由、额度或凭据状态。导入凭据仍先完成校验和令牌交换，成功后才撤销原路由并替换文件。

## Profiles：账户存储、认证与原生 Worker

`profiles.rs` 保留公开的 `Profile`、`ProfileView`、`Profiles` 类型、账户状态、共享 Worker 槽位及推理注册清理守卫。模块沿用同一份记录、槽位、删除锁、推理取消表和模型目录刷新状态。

| 文件 | 修改什么功能时查看 |
| --- | --- |
| `profiles/store.rs` | 账户元数据加载、创建、来源检查、目录保护与删除 |
| `profiles/pool.rs`、`profiles/shared.rs`、`profiles/resources.rs` | 账户进程槽位、共享 Responses 准备与续聊领取、线程及字节预算、资源压力回收 |
| `native_cache.rs`、`rpc/reclamation.rs` | 缓存启动配置、取消订阅后的线程关闭确认及 RPC 资源释放 |
| `profiles/workers.rs` | Worker 槽位、启停、状态查询、推理注册/取消和整体关闭 |
| `profiles/login.rs` | 交互式原生登录、进程内令牌导入、取消登录 |
| `profiles/oauth.rs` | 持久凭据绑定、桌面登录复用、身份校验、认证后读取提供方 |
| `profiles/direct.rs` | Responses/原生会话执行、Worker 复用 |
| `profiles/compaction.rs` | 显式远程压缩 HTTP 传输、内存条目收集与用量；认证及清理由 `standalone.rs` 共用 |
| `profiles/inspection.rs` | 路由接入检查、原生配置与模型能力验证 |
| `profiles/warm.rs` | 已有的 Worker 生存期、会话复用状态和空闲回收 |

认证结果按原生进程缓存，缓存键包含账户绑定代次及当前凭据文件内容摘要。有效期充足且绑定/凭据未变化时复用结果；过期、临近过期或摘要变化时重新读取原生认证，同一实例的并发刷新合并为一次。桌面复用及缺少过期时间的凭据最多缓存 30 秒；失败仅短暂合并，避免刷新风暴。API 密钥授权和路由策略仍逐请求校验。

- 删除账户前，Operations 必须先持久化禁用接入的意图；删除过程中保留原槽位，并按原顺序锁定 Worker 与记录，防止既有槽位引用绕过串行化。
- 停止账户先发送推理取消信号，再等待该账户的 Worker 锁；不要为新的执行路径建立第二套槽位或独立锁。
- 共享进程中的单次完成或取消只释放该请求的活动租约；进程退役、独占执行器退出及服务退出必须回收所属进程树。临时目录的释放应在原生进程结束后进行，避免 Windows 上文件占用造成清理失败。
- Linux 通过 `/proc` 线程子进程关系跟踪跨 `setsid` 的后代，用 pidfd 和创建时间校验身份；退出时暂停已知父进程后补全快照，再回收。跟踪不完整时保留清理错误和工作目录，不把未知状态当作已退出。
- 推理前的准备阶段可以按现有条件重试；发出原生 turn 后不得因拆分或抽象而自动重放模型请求。
- 路由检查与模型能力验证集中到 `inspection.rs`，但凭据验证仍由 `oauth.rs` 负责。检查结果的发布、租约结算和清理错误应保留原有顺序。

## Guard：受控上游过滤

默认服务和便携版不编译 `guard-diagnostics`。普通 Responses、API Key 直连、原生 WebSocket 会话和请求原文调试独立运行。原文由 `debug_capture.rs` 在客户端接口采集。管理台的读取提供方、桌面检查与桌面连接协议验证也无需 Guard。

开启该特性后，`guard.rs` 提供本地 HTTP 服务、一次性路由、上游转发和交付统计。`guard/request.rs` 过滤原生请求，`guard/events.rs` 校验事件身份和工具范围，`guard/events/sse.rs` 在完整流校验结束后交付完成事件。受控 LAN 请求通过 `inference/guarded.rs` 调用 `profiles/guarded.rs` 或 `shared_api/guarded.rs`，诊断探测位于 `probe/guarded.rs`。

普通执行只使用 `RequestJob` 和 `StreamSummary`。受控文本请求由 `TextJob` 携带提示词和客户端载荷。`streaming/guarded.rs` 的 `GuardedSummary` 把执行摘要和路由统计组合成诊断报告，序列化时保留 `summary.usage` 和 `summary.guard` 的原有层级。租约只结算执行摘要。原生会话的 `TurnGuard` 继续负责中断和清理，不依赖此特性。

## 验证

按 [AGENTS.md](../AGENTS.md#项目边界与模块导航) 选择模块对应的集成测试，库测试按模块筛选；共享执行的关键用例见上表。检查入口、完整检查的适用范围及原生安装环境要求统一见 [开发检查](DEVELOPMENT-CHECKS.md)。浏览器模拟、RPC 模拟与真实安装验收分别报告，不能互相代替。

## 项目名称与图标

展示名称统一为 Codex Relay（Codex 中转站），项目和 Rust package 为 `codex-relay`，crate 为 `codex_relay`，源码位于 `crates/relay/`，前端 workspace 为 `@codex-relay/console`。Windows 程序为 `codex-relay.exe`，macOS / Linux 程序为 `codex-relay`；包名前缀为 `CodexRelay-`，源码 ZIP 根目录为 `codex-relay/`。打包入口见 [Windows 开发](WINDOWS-DEVELOPMENT.md#源码与便携包)、[macOS 便携版](MACOS-PORTABLE.md) 和 [Linux 服务器](LINUX-SERVER.md)。

图标视觉源为 [原始 PNG](branding/relay-icon-master.png)，生成提示词保存在 [relay-icon-prompt.txt](branding/relay-icon-prompt.txt)。安装项目依赖与本机 Chrome 后运行 `node web/scripts/export-branding.mjs`，导出 `web/public/` 下的展示图、标签页、ICO 及 Apple 触屏图标；CI 使用配套 Chromium。预览生成于 `.cache/branding/relay-icon-preview.png`，不进入发布产物。
