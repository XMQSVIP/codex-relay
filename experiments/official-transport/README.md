# 可选的 Codex 官方 HTTP 传输

这是中转站的实验构建，不是另一个需要常驻的服务。它只替换部分 Responses 请求的上游传输。客户端仍连接原来的 `/v1/responses`；桌面软件、SDK 和脚本都不需要了解后端选择。普通构建不读取本目录，也不解析实验开关。

## 试用

在仓库根目录执行。需要项目的 Rust、Node.js 环境及 Git、curl、tar。首次下载使用当前 shell 的代理，例如：

```sh
HTTPS_PROXY=http://127.0.0.1:7897 HTTP_PROXY=http://127.0.0.1:7897 node experiments/official-transport/run.mjs build
node experiments/official-transport/run.mjs test
```

构建不会启动中转站，也不会更改账户。试用时先停止使用同一份 `data/` 的旧进程，保留原启动参数和工作目录。建议用独立测试账户和仅绑定该账户分组的测试 Key。下面的 UUID 换成**中转站中的账户 UUID**，不是 API Key、令牌或 ChatGPT 账户 ID。可从管理界面的账户请求或记录中的 `accountId` 确认。

```sh
BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS='账户UUID' ./target/official-transport/build/debug/codex-relay serve
```

- 多个 UUID 用逗号分隔。不设置、留空、填 `*` 或其中任一项格式无效时，整个实验关闭。配置在进程内只读一次，修改需重启。
- 开关只检查调度**已选中**的账户，不会指定账户或改变 Key 权限、排队顺序和分组。对独立 OAuth 账户发送简单文本请求，查看请求记录的 `upstreamTransport`：实验路径为 `sse`，原生路径为 `native`。API Key 上游原本也可能是 SSE，不能单靠该字段判断。
- 切回原版：停止实验进程，用原命令启动原二进制。也可不设变量重启实验二进制来关闭路由。不要让两套服务共用同一份运行数据同时运行。
- 彻底移除：切回原版后删除 `experiments/official-transport/`。可单独删除 `target/official-transport/` 和 `.cache/official-transport-ua.json`。无须回滚主项目源码、锁文件或数据库，不要删除整个 `data/` 或 `.cache/`。

## 上游 User-Agent：自动或手动

仅影响实验账户的 Responses 上游请求。只需设置 `BRIDGE_OFFICIAL_UA`，修改后重启，不需要重新编译。旧的分字段变量不再生效。不会透传下游 UA、设置额外的 `originator` 或改变 TLS 配置。

### 自动（默认）

不设置变量或设为 `auto`，无需安装桌面客户端。

```sh
BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS='账户UUID' BRIDGE_OFFICIAL_UA=auto ./target/official-transport/build/debug/codex-relay serve
```

配置实验账户后，服务启动时读取持久缓存。后台任务使用白名单中第一个仍在账户列表里的账户的代理查询 [OpenAI 桌面版公开更新源](https://persistent.oaistatic.com/codex-app-prod/appcast.xml)。只读取发布信息，不下载安装包，不携带账户令牌、Cookie、用户输入或下游 UA。选择稳定版 ARM64 的最高三段数字版本 `sparkle:shortVersionString`，填入末尾的客户端版本。开头核心版本跟随构建时锁定的官方源码；系统、架构、终端使用固定模板，在 Linux、Windows 和 macOS 上相同。例如：

```text
Codex Desktop/0.180.0-alpha.5.1 (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 26.1218.51550)
```

- `.cache/official-transport-ua.json` 仅保存客户端版本和上次检查时间，缓存没有过期时间。重启后直接复用，升级核心后按新核心版本重新拼接 UA。
- 首次启动或距上次检查已满 24 小时，立即在后台检查一次；否则只等待剩余时间。此后每 24 小时检查一次，不依赖模型请求。停服期间错过多次检查，启动时只补一次。
- 查询最多等待 3 秒。有缓存时请求不等待刷新。检查失败继续使用上次版本，首次失败使用内置版本 `26.1218.51550`，下一次检查仍在 24 小时后。缓存写入失败时保留内存结果并输出告警。

### 手动：直接填写完整 UA

```sh
BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS='账户UUID' BRIDGE_OFFICIAL_UA='MyClient/1.2 (Linux; x86_64)' ./target/official-transport/build/debug/codex-relay serve
```

只填写值，不加 `User-Agent:` 前缀。手动模式完全跳过版本查询，去掉首尾空格后直接发送，不再拼接任何字段。限 1–1024 个可打印 ASCII 字符；空白、换行或非法值会在发送前报错。删除变量或设为 `auto` 后重启即可恢复自动模式。

### 单独验证在线检测

默认测试使用本地模拟更新源。下列可选检查只访问公开更新源，不发起模型请求；成功时输出实际生成的完整 UA，失败时直接报告错误，不使用备用版本。

```sh
node experiments/official-transport/run.mjs test --lib profiles::oauth::official::user_agent::tests::live_desktop_feed -- --ignored --nocapture
```

## 生效范围

- 下游支持 HTTP JSON、SSE 和 WebSocket 的普通 `response.create`。上游固定单次 HTTPS POST 至 `https://chatgpt.com/backend-api/codex/responses`，以 SSE 接收，禁用重定向和自动重试。没有上游 WebSocket、原生线程或实时追加输入。请求发出后出错不会转给 app-server 重发。
- 仅适用于官方默认地址的独立 OAuth 账户（`managed` / `external`）和文本、客户端执行的 function/custom 工具及其历史。复用原有鉴权、账户代理、请求登记、取消与结算。客户端仍负责执行工具，传入工具结果和后续所需上下文。不要把原生进程的缓存和现场视为可跨后端共享。
- 未选中的账户、桌面凭据复用、本机配置、API Key、MCP、特殊请求头、托管工具、图片/音频、压缩请求和已匹配的原生回调仍走原路径。桌面软件作为**下游客户端**不等于使用桌面凭据。
- 账户接入、预热和原生路径仍需现有 Codex 安装。实验传输只读取已绑定的有效凭据；重新导入造成的绑定变化会被拒绝。令牌过期、无有效期或剩余不超过 60 秒时返回错误，不自动刷新、切号或重放。需按原账户流程刷新或重新导入。
- 复用官方 HTTP 传输和 CA 处理，不运行完整 Codex agent。UA 由本模块按官方格式拼接；TLS 握手受操作系统、CA 和代理影响，不能据此推断真实服务必然接受请求。

## 维护

`run.mjs` 验证固定版本的 [OpenAI Codex 源码](https://github.com/openai/codex/tree/rust-v0.180.0-alpha.5.1/codex-rs/codex-client) 压缩包 SHA-256，将当前中转站源码复制到 `target/official-transport/project/`，只在副本里应用 `hook.patch` 和 `codex-client` 路径依赖。构建经项目的内存检查入口，使用本目录的独立锁文件。不要并行运行多个实验构建命令，也不要手改生成副本。

- `hook.patch`：在服务启动时注册 UA 检查任务，在 OAuth 模块下挂载实验模块，在普通 Responses 的执行入口选择传输。主项目重构后补丁不再适用会直接报错。
- `src/mod.rs`：路由、凭据校验、请求编码、事件处理。调整准入时同步检查主项目 `profiles/oauth.rs` 中的 `read_route_with_config` 及其认证标识格式。
- `src/tests.rs`：临时账户、合成凭据与回环模拟上游，不需要真实模型请求。默认 `test` 只运行实验测试。可用以下命令回归未启用实验的入口：

```sh
node experiments/official-transport/run.mjs test --test client_api --test responses_api --test responses_tools --test responses_websocket
```

升级官方版本时同时更新 `run.mjs` 的版本、校验值和本页链接，移走旧的 `target/official-transport/codex.tar.gz`。主项目版本或依赖变化导致锁文件失配时，执行 `node experiments/official-transport/run.mjs refresh-lock`；它基于主项目锁文件在副本中执行库检查，成功后只更新实验锁文件。检查差异后重新测试、构建。
