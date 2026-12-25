# B 方案 · 复用 Codex 官方 HTTP 与 WebSocket 网络库

标准便携包、`pnpm build:release` 和 `pnpm start` 都包含 B 方案，默认关闭。普通 Cargo 工作区及 `pnpm start:debug` 不编译官方网络库，管理台会提示当前构建不支持。Codex 软件、SDK 和脚本照常连接 `/v1/responses`。

## 同一中转站混用两种传输

1. 在 **系统设置 → 上游传输** 查看内置核心版本。打开 **启用 B 方案（实验）**，勾选部分独立 OAuth 账户。按需设置上游协议和 UA，这两项在 B 账户之间共用。
2. 保存后无需重启。中转站按原有权限和分组调度账户，再按选中账户决定传输。未勾选的账户继续走原路径。在途请求沿用分发时的选择。取消单个勾选可切回该账户，关闭总开关并保存会全部切回并保留名单。
3. 用测试 Key 的分组限定账户，向每个账户发送简单文本请求，核对请求记录的 `upstreamTransport`。独立 OAuth 账户的实验路径为 `ws` 或 `sse`，原生路径为 `native`。API Key 直连也可能记录前两种值。

设置按中转站账户 UUID 保存在 `data/accounts/official-transport.json`。升级便携包时先停服并备份，保留 `data/`、`.cache/` 和本地配置，成套替换程序与管理台。B 核心随便携包更新，托管安装升级和在线 UA 检测均不会更新 B 核心。

首次没有配置文件时可通过环境变量初始化。`BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS` 为逗号分隔的中转站账户 UUID，空值、通配符或不可解析的 UUID 列表不启用 B。`BRIDGE_OFFICIAL_TRANSPORT_MODE` 可取 `auto`、`ws` 或 `sse`。`BRIDGE_OFFICIAL_UA` 为 `auto` 或完整单行值。管理台保存后文件优先，包括关闭状态。

## 独立开发与测试

需要项目的 Rust、Node.js 24 环境及 Git、curl、tar。在仓库根目录执行以下命令，使用子 shell 中的代理下载官方源码及 Git 依赖。

```sh
(
  export HTTPS_PROXY=http://127.0.0.1:7897 HTTP_PROXY=http://127.0.0.1:7897
  export CARGO_NET_GIT_FETCH_WITH_CLI=true
  node experiments/official-transport/run.mjs build && node experiments/official-transport/run.mjs test
)
```

`build` 生成 `target/official-transport/build/debug/codex-relay`。`portable` 生成标准便携包使用的 `target/release/codex-relay`，打包器会核对内置版本并拒绝误用普通二进制。可用 `codex-relay transport-version` 查看核心版本。不要同时启动两个服务使用同一份运行数据。

要停用网络适配器，关闭管理台总开关即可。要从构建中隔离它，可用 `node scripts/cargo-with-memory.mjs build --release --locked` 构建纯原版后端；该构建忽略 B 配置并保留文件。依赖、补丁和网络实现只在实验目录及构建副本中。永久移除时还需将发行脚本和工作流切回普通构建，去掉相应版本检查及管理入口。

## 上游传输

三种下游入口使用同一套选择规则，在管理台选择上游协议。

| 值 | 上游行为 |
| --- | --- |
| `auto`（默认） | 优先 WebSocket。仅当升级握手返回 404、405、426 或 501，且尚未提交模型请求时，改发一次 HTTP POST。 |
| `ws` | 仅 WebSocket，握手失败直接报错。 |
| `sse` | 仅 HTTP POST，通过 SSE 接收上游事件。 |

上游固定为 `chatgpt.com/backend-api/codex/responses`，使用 WSS 或 HTTPS。鉴权错误、限流、TLS 错误和超时均不会触发协议切换。提交后断线、取消、反压或终态缺失都不会自动重放。代理按账户解析，不修改中转站进程的环境变量。

- 客户端负责组织历史、决定压缩时机、执行客户端工具和回传结果。普通 HTTP 客户端要提交所需的完整历史。WebSocket 下游可在同一连接上用 `previous_response_id` 引用已缓存的上一轮响应。
- 已完成的上游 WebSocket 仅在下游连接、密钥、账户及绑定、凭据、代理、UA、会话标识、请求参数、响应 ID 和完整输入输出前缀均匹配时复用。重新检查当前分组授权后发送增量输入。若复用条件不满足，使用已验证的完整历史创建新请求。若下游 ID 本身无效，沿用中转站的续聊错误处理。
- 上游 HTTP 客户端按账户、密钥、凭据、代理和 UA 隔离复用。两类池分别最多保留 32 个空闲条目，60 秒后不可复用，每 5 秒清理一次。账户停止时移除该账户的空闲条目。聊天正文沿用中转站原有连接内缓存。
- HTTP POST 由官方库使用 Zstd 压缩请求体。WebSocket 只接受上游握手或 `response.metadata` 中首个有效的 `x-codex-turn-state`。该值留在当前连接，只有同一轮、通过续聊校验的工具结果可以沿用。新轮次不会沿用旧值，路由状态不会转发给下游。

## 上游 User-Agent 的自动与手动模式

仅影响走 B 方案的 Responses 请求。桌面端、SDK 和脚本共用管理台配置的上游 UA。B 从 UA 开头的 `名称/版本` 提取名称，写入 HTTP 请求头和 WebSocket 握手头的 `originator`，请求体与每个 WebSocket 请求帧的 `client_metadata.originator` 使用同一个名称。下游传入的 UA、来源字段和本机预热进程都不参与取值。完整 UA 变化后新请求不会复用旧连接。

### 自动（默认）

选择「自动检测桌面版」无需安装桌面客户端。启用后读取持久缓存。后台任务使用白名单中第一个仍在账户列表里的账户的代理查询 [OpenAI 桌面版公开更新源](https://persistent.oaistatic.com/codex-app-prod/appcast.xml)。只读取发布信息，不下载安装包，不携带账户令牌、Cookie、用户输入或下游 UA。选择稳定版 ARM64 的最高三段数字版本 `sparkle:shortVersionString`，填入末尾的客户端版本。开头核心版本跟随构建时锁定的官方源码；系统、架构、终端使用固定模板，在 Linux、Windows 和 macOS 上相同。以下示例的来源名称为 `Codex Desktop`，后端版本为 `0.180.0-alpha.5.1`，客户端版本为 `26.1218.51550`。两个版本都保留在 UA 里。

```text
Codex Desktop/0.180.0-alpha.5.1 (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 26.1218.51550)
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

- 下游支持 HTTP JSON、SSE 和 WebSocket 的普通 `response.create`。实验路径不启动原生线程，不支持对正在生成的请求实时追加输入。
- 仅适用于官方默认地址的独立 OAuth 账户（`managed` / `external`）和文本、客户端执行的 function/custom 工具及其历史。复用原有鉴权、账户代理、请求登记、取消与结算。客户端仍负责执行工具，传入工具结果和后续所需上下文。不要把原生进程的缓存和现场视为可跨后端共享。
- 未选中的账户、桌面凭据复用、本机配置、API Key、MCP、特殊请求头、托管工具、图片/音频、上下文压缩、需要过滤跨账户推理记录的历史、Ultrafast、扩展推理强度和已匹配的原生回调仍走原路径。桌面软件作为**下游客户端**不等于使用桌面凭据。
- 账户接入、预热和原生路径仍需现有 Codex 安装。实验传输只读取已绑定的有效凭据；重新导入造成的绑定变化会被拒绝。令牌过期、无有效期或剩余不超过 60 秒时返回错误，不自动刷新、切号或重放。需按原账户流程刷新或重新导入。
- 复用官方端点、会话头构造、WebSocket 配置、连接器、HTTP 传输和 CA 处理。中转站负责序列化请求和转发 Responses 事件，不运行完整 Codex agent。

## 桌面请求兼容与隐私边界

- 接受客户端放在 `input` 中的 `additional_tools` 声明，以及 `namespace` 下的 `function` 和 `custom`。沿用原有解析和权限检查，按历史顺序合并声明、应用 `tool_choice`，只在上游 `tools` 中发送一次生效的工具目录。不会在中转站执行这些工具。托管工具及不支持的内容仍走原路。
- 保留显式的 `reasoning.context=all_turns`、文本详细度和 JSON 格式。按原有规则将历史中的 `configuration_update` 解析为当前推理强度，只发送生效值。空指令、默认纯文本格式和 `summary=none` 不会额外写入。
- 仅在构造 B 的 HTTP 请求和 WebSocket 帧时筛选字段。下游会话、安装、窗口和设备标识、`client_metadata`、`metadata`、`prompt_cache_key`、条目 `id`、来源标记和消息注释不复制给上游。上游使用所选账户的认证和中转站生成的会话头。原始历史仍用于本地续聊校验，不能因为移除了标识就放宽连接复用条件。
- **不是正文匿名化。** 保留消息、开发者指令、工具说明与参数定义、`call_id`、调用参数、执行结果、推理内容和续聊所需的不透明数据。客户端写在正文中的路径、用户名、工作区说明或密钥仍可能发送。请在客户端检查需要共享的上下文。以上策略不适用于回退到 app-server 或 API Key 直连的请求。

### B 方案的标识生命周期

B 使用锁定版本的官方协议类型，但不运行完整的会话管理器。下面的安装边界、映射有效期和清理规则是中转站自己的策略，不是桌面端的全部行为。

- **安装**：官方[按 Codex 主目录保存 UUIDv4](https://github.com/openai/codex/blob/rust-v0.180.0-alpha.5.1/codex-rs/runtime-agent-instance/src/installation_id.rs)。B 把每个独立账户目录视为一个安装，首次使用时原子创建 `data/accounts/<账户 UUID>/official-transport-installation-id`。保留账户目录即可跨重启、升级复用；文件损坏会报错，不会悄悄换号。不会读取用户桌面端的标识，也不额外生成 `device_id`。同一账户的不同下游 Key 共享该安装标识，但不共享线程映射。
- **会话与线程**：下游显式会话和线程标识只以摘要参与本地查找。根线程的 `thread_id` 与 `session_id` 相同；同一会话里显式指定的其他线程共享会话、各有线程 ID。B 用自己的会话 ID 生成 `prompt_cache_key`。裸缓存键不能指定线程，无法确认身份的独立请求不合并。匿名 WebSocket 续聊只能在连接、权限、响应 ID 和完整历史等校验通过后沿用上轮标识。
- **窗口与轮次**：`x-codex-window-id` 表示上下文窗口，格式为「线程 ID:本地序号」，不是桌面窗口或设备号。序号从 0 开始，显式窗口提示发生变化时递增，并更新 `context_window_id`。同线程连续请求的明确轮次提示相同时沿用轮次；未提供时通常开启新轮次，已验证的 WebSocket 纯工具回调除外。握手的轮次不会传给后续各帧。参见官方[会话实现](https://github.com/openai/codex/blob/rust-v0.180.0-alpha.5.1/codex-rs/core/src/session/mod.rs)和[请求元数据](https://github.com/openai/codex/blob/rust-v0.180.0-alpha.5.1/codex-rs/core/src/responses_metadata.rs)。
- **隔离与清理**：线程映射按账户、Key、认证绑定与凭据、代理、UA 和安装标识隔离。只在内存中保留最多 1024 条，空闲 30 分钟过期；账户停止或中转站重启后重新建立。映射不授予权限、不恢复聊天记录，也不会替客户端管理上下文。

### 兼容性回归

在项目根目录运行 `node experiments/official-transport/run.mjs test`。默认使用合成输入和本地模拟上游，检查工具目录合并、指定或禁用工具、隐私字段、流式事件和续聊。可选环境变量 `BRIDGE_TEST_DESKTOP_FIXTURES` 指向由隔离的桌面内置后端生成的合成 `http.json`、`ws.json` 目录，覆盖同一回环测试的输入。当前样本约定为 `test-input-24688`，3 个命名空间、11 个工具，测试中只替换模型名及流式选项。不要使用真实会话或登录数据。官方工具目录变化时先检查新目录，再调整 `src/tests_desktop.rs` 的断言。

## 本机 TLS 对比

本机有 Codex CLI 时，可在项目根目录执行以下命令。末尾可传入 Codex 可执行文件路径，默认从 PATH 查找。

```sh
node experiments/official-transport/compare-tls.mjs
```

脚本使用回环地址、临时证书、隔离的 Codex 主目录和合成凭据。通过请求路径、HTTP 方法和升级头区分官方进程启动时的其他连接。只比较 ClientHello 版本、密码套件列表、扩展编号集合和选定扩展值，不比较随机数、临时密钥或扩展顺序。两端均使用测试 CA，macOS 下自定义 CA 会影响 HTTP 的 TLS 后端。结果只适用于该测试环境，无法证明线上 TLS、请求头、身份或桌面端行为完全相同。

## 维护

`run.mjs` 验证固定版本的 [OpenAI Codex 源码](https://github.com/openai/codex/tree/rust-v0.180.0-alpha.5.1/codex-rs) 压缩包 SHA-256，将当前中转站源码复制到 `target/official-transport/project/`，只在副本里接入官方网络库和两个锁定的 WebSocket Git 依赖。构建经项目的内存检查入口，使用本目录的独立锁文件。不要并行运行多个实验构建命令，也不要手改生成副本。

- `hook.patch` 接入启动、账户停止、下游连接归属、账户代理和请求分发。`connector.patch` 仅在解包副本中公开官方 WebSocket 配置和显式代理路由入口。补丁失配会停止构建。
- `src/mod.rs` 负责路由、凭据校验和事件处理，`src/identity.rs` 负责账户安装标识和线程映射，`src/protocol.rs` 负责请求编码，`src/wire.rs` 负责出站字段和历史投影，`src/websocket.rs` 负责握手和收发，`src/pool.rs` 负责复用与清理。调整准入时同步检查主项目 `profiles/oauth.rs` 中的 `read_route_with_config` 及其认证标识格式。
- `src/tests.rs` 使用临时账户、合成凭据与回环模拟上游，无需真实模型请求。默认 `test` 只运行实验测试。可用以下命令回归未启用实验的入口。

```sh
node experiments/official-transport/run.mjs test --test client_api --test responses_api --test responses_tools --test responses_websocket
```

升级官方源码时在 `upstream.json` 中更新版本和经核实的源码包 SHA-256，更新本页链接并核对两个补丁。构建时按版本缓存源码，拒绝校验不符的文件。运行 `node experiments/official-transport/run.mjs refresh-lock` 刷新独立依赖锁，在副本中检查通过后再写回。主项目仅更新自身版本号不需重锁。检查差异并执行实验测试和定向回归，重新打包、验证后再分发。便携版使用者不需要自己执行这些步骤。
