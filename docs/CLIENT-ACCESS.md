# 调用方密钥与接入

## API Key 上游直连

分组可包含独立 API Key 账户。客户端仍使用中转站签发的 API Key；中转站调度到此类账户后，用该账户保存的上游密钥直接访问配置的 API 前缀，全程绕过 app-server。

支持 Responses HTTP JSON/SSE 和 WebSocket、`/responses/compact`、`/responses/{id}` 查询与删除、`/models`、`/alpha/search`、`/images/generations` 以及 JSON/multipart 图片编辑。上游扩展参数、工具定义、响应字段和 HTTP 错误直接保留；不增加 Chat Completions，也不把 API Key 账户用于 `/v1/native`。

`store`、`background`、`previous_response_id` 由上游处理。默认仅为续接保存响应 ID、加密历史指纹与账户的路由绑定；启用[请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)后，客户端请求及响应内容还会写入请求记录，供管理员排查。绑定按客户端密钥、分组、模型和上游配置隔离，同一绑定在 1 小时内合并续期，采用 15 天保留期及 `BRIDGE_RESPONSE_BINDING_BYTES` 容量预算。上游存储时间仍由上游决定。查询、删除和续聊必须使用原客户端密钥；上游 WS 会话丢失后不会自动补历史或重放。

HTTP/SSE 模式下，客户端 WS 使用 SSE 事件桥接；WS 优先模式可复用上游 WS 续聊连接。WS 预热 `generate:false` 仅在上游 WS 可用时转发，HTTP 回退不把预热变为计费生成。所有上游连接遵循账户代理配置。响应的 `x-request-id` 为本站请求 ID；上游同名字段通过 `x-upstream-request-id` 保留。

桌面内置生图也可使用同一 Base URL 与 Key：`/v1/images/generations` 和 `/v1/images/edits`，详见 [图片接口](IMAGES.md)。

客户端使用 `/v1/responses` HTTP/SSE 或 `/v1/native` WebSocket，均使用 `Authorization: Bearer <API Key>`。标准 SDK 接入见 [Responses HTTP](RESPONSES.md)。完整消息协议、动态工具回调和运行示例见 [原生会话](NATIVE-DIRECT.md)。`GET /v1/models` 可查询 Key 可见的模型提示列表。可用账户的有效目录会补充 `input_modalities`、`supported_reasoning_efforts`、`default_reasoning_effort`、`service_tiers` 和 `default_service_tier`。同一模型的候选能力取并集，关闭的输入能力不参与汇总。目录过期或缺失时可能只返回 ID 等基础字段，最终以选中账户和原生模型为准。

## 设置

在“账户管理 → 添加账户”选择“使用本机 Codex”。Windows/macOS 自动模式会检测安装并读取本机配置，无需提前检测或启动官方桌面。使用独立模式或托管安装时，先[配置原生运行环境](CODEX-INSTALLATION.md)。确认检测结果、账户备注和分组后，点击“连接并启用”。

实例使用自己的工作目录与进程，自动识别本机 Codex 的提供方和凭证：ChatGPT 账户登录、第三方中转（含局域网与公网地址）以及官方 API Key。认证、令牌刷新和模型连接均由原生 app-server 完成。Bridge 进程须能访问同一 CODEX_HOME、系统凭据存储和所需环境变量。更换本机提供方或登录方式后，在账户详情“登录与凭据”中点击“重新检测并更新”，核对结果后点击“更新并启用”。新建本机配置实例使用 nativeConfig，存储类型为 native-config。这里的“独立”指进程与会话；多个实例可能使用同一上游账户和额度。实例归组后创建同组密钥。

### 主备分组

在“分组与接入 → 编辑密钥 → 授权分组”中，用上下箭头调整优先级，点击 × 移除分组。至少保留一个分组，最后一个可通过下拉框替换。点击“保存修改”生效。暂停或删除密钥影响所有分组。

新请求按优先级选择允许该模型且有可用账户的启用分组。各组共享密钥并发上限，用量只记入实际派发的组。绑定账户的请求不会改派给无关账户。详见[并发规则](OPERATIONS.md#并发规则)。

创建和编辑时用 `groupIds` 提交完整、有序、非空且不重复的分组 ID。新增授权只能选择启用的分组，已暂停的可保留。首项为首选分组，对应响应中的 `groupId`。

编辑时省略 `groupIds` 可保留授权。只提交一个分组的数组会移除全部备用分组。仅排序保留持久化响应绑定，移除分组会清除该组的绑定。

### 模型白名单和黑名单

在“分组与接入”选择目标分组，点击“分组设置”配置全组共用的名单。创建密钥或点击铅笔图标编辑密钥时，可对单个密钥进一步限制。每份名单最多填写 32 个完整的模型 ID，用逗号或换行分隔，区分大小写。空名单不增加限制。保存后新请求立即生效，密钥内容和到期时间不变。

- 非空白名单只允许列出的模型。两层都设置白名单时，只有双方都列出的模型可用。没有交集时，该组无法服务此密钥，可继续尝试其他授权组。
- 任一层黑名单都优先于白名单。例如分组只允许 A、B，密钥允许 B、C，则只有 B 可用。如果任一层又禁止 B，该密钥在此组就没有可用模型。
- 使用[模型映射](#模型映射)时，请求和目标模型都必须通过两层检查。账户还需支持目标模型。
- 分组和密钥管理接口均接受白名单 `models` 和黑名单 `deniedModels`。更新时省略某字段保留对应名单，传入 `[]` 清空。可向 `POST /api/api-keys/{id}` 提交 `{"revision":1,"models":["A","B"],"deniedModels":["B"]}`，使用密钥的当前版本号。按旧权限排队的请求会在复核时失去授权，在途请求也可能中断。

“系统设置 → 环境与诊断”中的“桌面连接调试”不参与 `/v1/responses` 或 `/v1/native` 调度，也不计入可用模型与 API 就绪状态。使用中转站无需启动桌面调试连接。

管理页面选择本机、局域网或公网地址后，可以复制对应的原生 WebSocket 会话地址。配置网络入口见 [网络接入](NETWORK-ACCESS.md)。

## 请求体大小上限

打开“系统设置 → 连接与调度 → 请求体大小上限”，选择模式并点击页顶的“保存更改”。所有分组的原生和直连线路共用此设置。保存后对新的 `POST /v1/responses`、`POST /v1/responses/compact` 和已有 Responses WebSocket 连接上的下一条消息立即生效。已经开始接收的请求沿用原设置。编辑期间若其他页面更改了这项设置，刷新后会保留草稿并暂停保存。点击“撤销编辑并载入最新值”后可以重新修改。

- **自定义**默认 128 MiB。输入正整数，1 MiB 为 1,048,576 字节。HTTP 传输正文和解压后正文分别检查，WebSocket 按一条完整消息的所有数据分片合计。文本、工具定义、Base64 图片、音频和 JSON 结构都计入。通过 `previous_response_id` 恢复的本地历史不占用本条消息的固定上限。超过上限时返回 413（`PAYLOAD_TOO_LARGE`）。
- **按内存自动调整**不设固定 MiB 上限。中转站按可用内存的一半作为所有自动模式请求共享的预算，按接收或解压字节数中的较大值向上取整到 64 KiB，再按三倍预留解析和转发空间。已知长度时先检查声明长度，分段传输和解压时随正文增长追加预留。WebSocket 续聊会在恢复本地历史前按缓存条目大小额外预留，已接收的在途追加输入也会保留相应预算。请求结束、取消或出错后释放预留。内存余量不足或无法读取时返回 503（`REQUEST_MEMORY_PRESSURE`），HTTP 同时返回 `Retry-After: 1`。此时尚未提交模型请求，可以稍后重试。

当 `Content-Length` 已超出上限时，服务会在读取正文前回复。部分先写完正文再读取响应的 HTTP/1.1 客户端可能显示 `Broken pipe`，支持 `Expect: 100-continue` 的客户端可以用它先确认服务是否接收正文。

WebSocket 在错误事件的 `status` 字段返回相同状态码。超限的单帧消息会被丢弃，连接可继续使用。分片消息在接收途中超限时连接会关闭，重连后需回传完整历史。

多路并发发送图片时，固定上限只约束每一条消息。以每张文件 2 MiB 的 10 张图片为例，Base64 编码后每条消息约 26.7 MiB，5 路并发仅图片文本就约 133 MiB。直连 HTTP 上传使用一次性请求体，发送完成后即可释放发送缓冲，续聊归属只保留所需的摘要。实际内存还包含转发缓冲、原生图片解码和会话历史。图片多且并发高时可使用“按内存自动调整”，并按需降低服务或密钥并发。

对于仅有 API Key 直连路由的分组，`/v1/responses` 和 `/v1/responses/compact` 可复用未压缩、长度已知且通过请求体限制检查的 JSON 原文。内存随实际接收的数据增长。中转仍会校验 JSON、鉴权并检查续聊归属、模型权限与调度条件。模型映射、快速模式、转入原生或上游 WebSocket 时需要完整解析，含重复字段的对象会按现有解析结果重新编码。压缩或长度未知的请求沿用流式解码，仍适用上方配置的请求体限制。

内存预留是估算，无法保证进程内存峰值。排队、历史缓存和图片解码仍有各自的资源保护。上述设置不改变独立 Images、搜索、`/v1/native` 或管理接口的限制。

管理接口 `GET /api/overview?view=connection` 返回 `operations.revision` 和 `operations.requestBodyLimitMiB`。向 `POST /api/settings/request-body-limit` 提交当前版本和设置值，例如 `{"revision":12,"requestBodyLimitMiB":128}`。值为 `0` 表示按内存自动调整。

## 模型映射

打开“系统设置 → 连接与调度 → 模型映射”，点击“添加映射”，在“请求模型 ID”填入客户端使用的 `A`，在“目标模型 ID”填入上游支持的 `B`，点击页顶的“保存更改”。此后客户端仍发送 `{"model":"A","input":"你好"}`，中转站使用 `B` 发起推理。删除规则并保存即可恢复原模型。

- 所有分组共用，默认没有规则。最多 64 条，模型 ID 为 1–128 个英文字母、数字或 `-_.:/`。请求模型不能重复，也不能指向自身。按完整 ID 区分大小写，只匹配一次。即使另有 `B → C`，请求 `A` 仍使用 `B`。未命中时保持原模型。
- 分组和调用方 Key 须同时允许 `A` 和 `B`，否则返回 HTTP 403（`MODEL_NOT_ALLOWED`）。有可用路由时，`GET /v1/models` 会列出授权范围内的映射名称。映射不保证账户支持目标模型。
- 映射适用于 Responses HTTP、SSE、WebSocket、显式压缩、独立搜索、图片生成和编辑，以及原生会话的 `thread/start`、`turn/start` 和 `turn/settings/update`。只替换请求的模型字段，工具参数、提示词和上游响应中的模型名保持原值。
- 保存后新请求生效，已排队和执行中的请求沿用已选模型。请求记录会显示 `A → B`，无需开启原文调试。调度、用量统计和续聊绑定使用目标模型。若修改规则导致 `previous_response_id` 对应的目标模型变化，请提交完整历史并开启新链。

管理接口 `POST /api/settings/model-mappings` 按当前 `revision` 整体保存规则。可从 `GET /api/overview?view=connection` 的 `operations` 读取版本和现有规则。下面的示例假设当前版本为 12，传空数组可清空映射。

```json
{"revision":12,"modelMappings":[{"source":"A","target":"B"}]}
```

## 使用密钥配置 Codex

在“分组与接入”的密钥列表点击某一行的终端图标（悬停提示“使用密钥”），选择接入地址、模型 ID 和客户端操作系统，然后点击“复制配置”。地址列表与“接入指南”一致；外部设备需要使用可达的局域网或公开入口，并开启外部访问。

模型默认使用 `gpt-6.1-sol`，`review_model` 跟随所选模型。候选会按分组和密钥的名单过滤。若可用账户的有效目录声明音频输入，可点击“选用支持音频的模型”，优先选取获准的 `gpt-6.3-astra`。音频候选与实际请求一样只应用一次模型映射，按目标模型的原始目录能力判断。默认模型不可用时优先选择获准的路由模型，再取首个候选。没有设置白名单时也可以手动填写其他未被禁用的模型 ID。

生成的完整配置使用 `OpenAI` 自定义提供方和 Responses 协议，通过 `experimental_bearer_token` 直接包含当前密钥；同时包含 `model_reasoning_effort = "max"`、`service_tier = "default"`、`capabilities.remote_compaction = "v2"`、`X-OpenAI-Actor-Authorization = "proxy-managed"`，以及 `features.image_generation = true` 和 `features.goals = true`。`proxy-managed` 是客户端的服务端托管认证标记，实际网关鉴权仍使用当前密钥。显式远程压缩复用原生账户认证，通过 HTTP 收发真实压缩条目，正文仅经过内存；中转站内部原生自动压缩后仍可沿用同一线程。

专用和非专用模板均不设置 `model_context_window`、`model_auto_compact_token_limit` 或 `model_auto_compact_token_limit_scope`。每位用户可以保留自己的窗口和压缩策略，未设置时沿用客户端的模型默认值。合并配置不会清除已有阈值。客户端发起的自动或手动远程压缩走 V2，结果由客户端安装。

A 方案的独立 OAuth 账户使用官方默认目录时，服务端 app-server 按各模型声明的最大窗口设置内部默认值，减少早于客户端的压缩。客户端配置不会传给服务端线程。服务端仍可独立触发压缩，模型实际容量也不会因此扩大。详见[客户端优先压缩](NATIVE-CACHE-CAPABILITIES.md#客户端优先压缩)。

默认开启“加速新会话（中转专用）”。**需要沿用本机 ChatGPT 登录时，请在复制配置前取消勾选。** 默认使用 HTTP/SSE，勾选“启用 WebSocket”后，Codex 使用同一 Base URL 下的 `/v1/responses` WebSocket。预览框可滚动查看完整内容，复制不会截断。

同时启用中转专用模式和 WebSocket 时，生成的 `[features]` 包含 `interrupt_on_cancel = true`。支持该实验选项的客户端和模型在点停止时可发出明确的中断请求，便于 A 方案校验后复用线程。该设置影响整个客户端，旧配置不会自动更新。恢复非专用客户端时请一并移除或还原此项。普通断流会立即触发取消。若中转站能确认原生终态，重连时提交完整历史和新消息也有机会复用线程，详见[中断与续聊边界](NATIVE-CACHE-CAPABILITIES.md#能力对照)。

将配置合并到**客户端用户级**配置文件，保留已有其他配置，然后完全退出并重启 Codex：Windows 为 `%USERPROFILE%\.codex\config.toml`，macOS/Linux 为 `~/.codex/config.toml`；设置了 `CODEX_HOME` 时使用该目录中的 `config.toml`。无需改写 `auth.json`。配置包含完整密钥，不应分享或提交到仓库。客户端与中转站同机时，服务端应使用指向真实上游的独立账户配置，避免请求回到中转站自身。

暂停、过期或缺少明文的密钥无法生成配置；弹窗打开期间检测到密钥失效或删除会自动关闭。自动复制失败或超时时，可在配置框中手动复制。复制配置不会修改客户端文件、保存到浏览器存储或发送模型请求。

### 加速新会话（中转专用）

中转密钥负责访问中转站。官方客户端仍可能加载本机的 ChatGPT 登录，并在新线程首次发送请求前查询署名偏好。该偏好决定 Codex 创建或修改 Git 提交、拉取请求时是否[加上 Codex 署名](https://github.com/openai/codex/blob/main/codex-rs/ext/git-attribution/src/world_state.rs)。[官方客户端](https://github.com/openai/codex/blob/main/codex-rs/ext/git-attribution/src/policy.rs)为这项查询设置了 5 秒超时。等待发生在模型请求发到中转之前，管理台的首响和排队时间不包含这段等待。

每次打开“使用密钥”时默认勾选加速，生成的配置跳过已保存的 ChatGPT 登录。只配置中转密钥、没有本机 ChatGPT 登录的客户端通常不会发起这项查询，开启后速度可能没有明显变化。已有客户端不会自动更新。需要启用时，在第一个表头之前添加或更新下面的顶层字段，然后重启客户端。HTTP/SSE 和 WebSocket 均可使用。

```toml
cli_auth_credentials_store = "ephemeral"
```

此设置作用于整个客户端进程，登录仅在内存中保留。已有登录文件不会被删除，依赖本机 ChatGPT 登录的能力和云端 Git 署名偏好可能不可用。它不改变中转密钥在配置中的保存方式，不调整服务端账户、分组和工具权限。同机部署时，**不要改动中转站读取的上游账户配置**。

取消勾选后，生成的配置不包含此字段。如果之前已经启用加速，请从客户端配置中移除该字段或还原其原值，完全退出并重启 Codex。

已配置中转的 CLI 也可只对本次启动使用 `codex -c 'cli_auth_credentials_store="ephemeral"'`（macOS、Linux 或 PowerShell）。该方式不写配置文件。使用单独的 `CODEX_HOME` 时，请确认需要的本地 Skill 和工具也能在该目录中找到。

## 下载 Codex 模型列表

在“分组与接入 → 接入指南”点击“下载模型列表”，保存服务端 Codex 模型目录 `models.json`。也可以在密钥列表的“使用密钥”窗口下载。从密钥窗口下载时，只保留当前目录中分组和密钥共同允许的模型。没有匹配项时会提示原因，不生成空文件。

将 `models.json` 放在客户端用户级 `config.toml` 所在目录。在 `config.toml` 的第一个表头（如 `[model_providers.OpenAI]`）之前添加或更新以下顶层配置，然后完全退出并重启 Codex。

```toml
model_catalog_json = "models.json"
```

每次下载时，管理接口 `GET /api/model-catalog` 优先读取中转服务运行用户的 `$CODEX_HOME/models_cache.json`。未设置 `CODEX_HOME` 时，使用用户主目录下的 `.codex/models_cache.json`。缓存须与已检测的 Codex 版本匹配，更新时间在 24 小时内，文件不超过 4 MiB，包含 1–512 个模型。服务端只将模型定义写入隔离的临时目录，由 Codex 解析并补齐字段，不导出缓存标识或登录凭据。缓存缺失、过期、版本不匹配或解析校验失败时，自动改用 `codex debug models --bundled` 返回的内置目录。

下载不会主动联网刷新目录或发送推理请求。如果新模型尚未出现，请先让服务端同一用户的 Codex 更新模型缓存，再重新下载。若安装校验失败，请在“系统设置 → 环境与诊断”重新检测安装。客户端和服务端宜使用相同版本，升级后可重新下载。移除该配置行即可恢复客户端默认目录。

目录用于 Codex 的模型选择和能力配置，不授予访问权限，也不会自动补入第三方模型。查询某个密钥的模型提示列表仍使用 `GET /v1/models`，该响应不能直接用作 `model_catalog_json`。

## 全部导出与批量导入

在“分组与接入 → 全部密钥”点击“全部导出”，下载当前所有未撤销密钥的 JSON 备份，包括已暂停和已过期的密钥，不受搜索、状态筛选或分页影响。文件含完整密钥，请妥善保管。备份保留名称、原密钥、分组 ID、模型权限、启停状态、创建时间、有效期、调用方并发和强制快速模式；不包含历史统计、续聊绑定或上游账户凭据。

点击“批量导入”选择备份文件或粘贴 JSON，每批支持 1–1000 个密钥。备份保留密钥自己的白名单和黑名单。导入后还受目标分组当前名单限制。默认保留全部授权分组及其优先级。迁移时若指定一个已启用的目标分组，新导入的密钥只授权该组。原分组不存在时须选择目标分组，系统不会自动扩大密钥访问范围。暂停和过期状态会保留；新导入记录分配新的内部 ID，原密钥内容不变。

从其他平台迁移时，按下方版本 1 的 JSON 结构填写备份。每项的 `secret` 填原始密钥，不带 `Bearer `。密钥无需固定前缀，长度为 16–512 个字符（含末尾填充），允许英文字母、数字及 `-._~+/`，`=` 只能作为末尾填充。密钥区分大小写，不接受空格或换行。请使用随机生成的高强度密钥。

以完整密钥去重，已存在的密钥（含已撤销记录）和文件内重复项自动跳过，不覆盖已有配置。整个批次通过校验后才提交；格式、分组或容量校验失败时整批回滚。连接中断后可重新导入以核对结果。记录总数上限为 1000。

管理接口：`GET /api/api-keys/export` 返回 `{ "version": 1, "keys": [...] }`；`POST /api/api-keys/import` 接收 `{ "backup": <备份对象>, "groupId": <可选目标分组 UUID> }`，返回 `imported`、`skipped` 数量。备份用 `groupId` 保存首选分组，用 `fallbackGroupIds` 按顺序保存备用分组，无备用分组时省略后者。单项包含 `name`、`secret`、`groupId`、`models`、`deniedModels`（无限制时为 `[]`）、`state`（`active` / `paused`）、`createdAt`（毫秒）、`expiresAt`（毫秒或 null）、`maxConcurrency` 和必填的 `fastMode`（布尔值）；缺少必填字段时拒绝导入。接口使用管理认证，不接受客户端密钥；响应禁止缓存。

## 权限和生命周期

- 系统新建的密钥共 46 个字符，由 `cr_` 和 43 个不带填充的 Base64URL 字符组成。列表只显示首尾，使用复制按钮获取完整密钥。
- 管理台创建的 Key 长期有效，创建和编辑表单均无有效期选项。通过创建 API 指定 `expiresInDays`（1–365 天）或导入带有 `expiresAt` 的备份时，密钥可以有到期时间。在列表的“状态”列关闭开关可暂停密钥，重新打开即可恢复。已过期的密钥显示到期状态。列表中的编辑按钮打开弹窗，可一次修改名称、所属分组、模型范围、并发和强制快速模式。删除后密钥立即失效，历史请求统计保留。删除确认绑定当时的密钥版本。期间若其他管理员修改了密钥，请先核对新设置并重新确认。
- 准入时复核模型授权、分组状态、实例路由与 Key 状态。运行中的原生请求收到相关权限变更通知时立即复核，静默期间每 30 秒复核一次。密钥已设置到期时间时，复核最迟安排在到期时。
- API Key 直连从建立上游连接前开始监听调用方密钥的授权变化。即使上游还没有返回响应头，暂停、撤销或删除密钥后，中转站也会停止等待，释放本地并发额度。上游已收到的请求可能继续执行，中转站不会自动重发。
- 同一 Key 改分组后，新请求按新分组准入和结算；原账户与模型仍获授权时，存活的原生线程、工具回调和 Responses WebSocket 连接历史可以继续使用。已有在途请求按原准入分组记账，改分组后的 `response.steer` 不能向该旧轮次追加输入。持久化的响应绑定及独立搜索会话仍按各自的分组作用域校验，详见 [保存与生命周期](RESPONSES.md#保存容量与生命周期)。
- 密钥在本机 SQLite 保存明文以便管理界面复制，鉴权使用摘要。不要共享 data 目录或运行数据库。
- 只接收单一 Authorization Bearer 头，不接受 URL 参数或 Cookie 凭据。
- 管理令牌与调用方 Key 分离，客户端网络入口不挂载管理接口或文件服务。
- Host/Origin 按网络配置验证，反向代理应保留受信任的 Host 并支持 WebSocket Upgrade。

## 并发和统计

Key 并发、服务总容量和账户并发同时生效；普通 Responses 的多个独立 thread 可共享兼容的 app-server 进程，进程数量不等于请求并发。Responses HTTP/SSE 与 `/v1/responses` WebSocket 按请求准入、结算和释放额度，等待客户端工具结果期间不占请求额度。`/v1/native` 使用独占执行器，租约覆盖整个连接，包括工具等待与轮次间空闲，最长 30 分钟。达到容量进入有界等待队列，等待任务被取消或丢弃时释放等待资源。

若所有合格账户都在限流冷却且排队期限内无法恢复，HTTP 接口在执行前返回 `429 ACCOUNT_COOLDOWN`。如果受账户异常或模型隔离影响，排队期限内也无法分配，则返回 `503 ACCOUNT_ISOLATED`。这两种情况均适用于原生和 API Key 直连账户。请按 `Retry-After` 指定的秒数等待后再试。该时间是最早可尝试恢复的时间，不保证届时有空位。绑定会话仅考虑原账户。已经发送的模型请求不会自动换账户重放。

Responses 按每次请求记录用量，`/v1/native` 的累计用量在会话结束时结算。异常断开可能没有完整用量，缺失值不计为零。鉴权探测不发送模型请求。管理员可通过停止实例结束会话。原生账户可按逻辑线程或会话保持账户亲和，默认 24 小时，可在系统设置中调整；线程复用仍校验 Key、账户、完整历史和当前分组授权；同一 Key 改分组后，原账户和模型仍获授权时可以续用存活线程及工具回调，详见 [Responses 接入](RESPONSES.md#原生传输与兼容范围)。

## 管理接口

| 接口 | 用途 |
| --- | --- |
| GET /api/api-keys | 列出 Key、Base URL 和网络入口 |
| POST /api/api-keys | 创建 Key：name、groupIds；可选 models、deniedModels、maxConcurrency、expiresInDays、fastMode |
| POST /api/api-keys/{id} | revision；可选 name、groupIds、models、deniedModels、maxConcurrency、state、fastMode，编辑字段原子保存 |
| DELETE /api/api-keys/{id} | 删除 Key |
| POST /api/api-keys/{id}/group | 替换为单个授权分组 |
| POST /api/api-keys/{id}/concurrency | 调整 Key 并发 |
| POST /v1/responses | 标准 Responses JSON / SSE |
| GET /v1/responses | Responses WebSocket Upgrade，按请求占额 |
| GET /v1/responses/{id} | API Key 直连按绑定访问上游响应；原生账户不提供成功响应正文存储 |
| DELETE /v1/responses/{id} | API Key 直连删除上游响应；原生账户不提供成功响应正文存储 |
| GET /v1/models | 已鉴权模型目录 |
| GET /v1/native | 已鉴权 WebSocket Upgrade |

## 示例

```powershell
$env:BRIDGE_NATIVE_URL = "ws://127.0.0.1:4317/v1/native"
$env:BRIDGE_API_KEY = "<你的调用方密钥>"
$env:BRIDGE_MODEL = "<已启用模型>"
node examples/native_client.mjs
```

示例调用客户端本地时间函数，会产生真实模型请求。模型连接、认证与原生工具编排由 app-server 处理，中转站只在接入侧管理会话。
