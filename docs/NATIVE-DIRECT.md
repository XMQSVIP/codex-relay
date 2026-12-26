# 原生直连会话

此入口仅适用于使用 app-server 的账户。选中 B 账户时返回 `ENDPOINT_NOT_SUPPORTED`，不会转给 A；请使用 [Responses](RESPONSES.md)。

原生会话入口是 `/v1/native` WebSocket。标准 SDK 可使用 [Responses HTTP/SSE 入口](RESPONSES.md)。连接使用 `Authorization: Bearer <API Key>`，网络入口的 Host/Origin 校验、Key 分组/模型授权、队列及并发设置继续生效。可选择本机配置实例或已配置接入的 OAuth 账户；桌面登录复用也在独立推理进程中运行。

```text
客户端 ↔ 中转站 WebSocket/RPC ↔ 官方 app-server ↔ 模型服务
```

上游 HTTP/TLS/模型 WebSocket、代理、认证、压缩与重试由官方 app-server 自己处理。中转站不会为这些会话创建过滤路由，不覆盖提供方 base_url，不使用 reqwest 请求模型。客户端与中转站之间的 WS/HTTP 连接属于接入侧，不是模型传输侧。

## 接入

本机地址 `ws://127.0.0.1:4317/v1/native`。其他网络入口将已配置 Base URL 的 http/https 替换成 ws/wss，再追加 `/native`。反向代理需支持 WebSocket Upgrade。

连接后 15 秒内发送：

```json
{"id":1,"method":"thread/start","params":{"model":"<模型>","dynamicTools":[{"type":"function","name":"client_time","description":"Read caller time","inputSchema":{"type":"object","properties":{}}}]}}
```

返回 result 中包含原生 thread ID。默认支持 function 和 namespace 动态工具，无需能力验证；此原生入口不接受 custom 或任意服务器配置。可选 developerInstructions 由原生线程接口传入。

开始一轮（以下为文本输入；图片和音频需在起始 `thread/start` 中分别声明 `imageInput` 和 `audioInput`）：

```json
{"id":2,"method":"turn/start","params":{"input":[{"type":"text","text":"调用 client_time","text_elements":[]}]}}
```

接收原生通知以及带 id 的 `item/tool/call`。工具参数位于 params.arguments；在客户端按已注册工具名单执行，然后用**该回调的 JSON-RPC id**回复，不使用 callId 替代：

```json
{"id":0,"result":{"success":true,"contentItems":[{"type":"inputText","text":"2026-10-23T12:00:00Z"}]}}
```

原生后端接收结果后自行继续模型推理。`turn/completed` 表示本轮结束，后续可继续发送 turn/start，历史由同一原生线程维护。不要将整个历史重复放入每次文本输入。

- `turn/interrupt`：中断当前轮次。
- `session/close`：结束整个会话，回收独立进程并结算统计。
- 断开连接、管理员停止实例、服务关闭会结束会话。会话最长 30 分钟；连接期间占用一个 Key/实例并发额度，包括等待客户端工具结果和轮次间空闲时间。
- 会话期间定期复核授权与路由。账户改组不会打断当前轮次或工具回调。每次 `turn/start` 都会检查最新分组成员，原分组不再包含该账户时拒绝新轮次。密钥暂停或撤销仍可结束会话。
- 参数错误、未知方法、跨会话工具回复或重复回复会关闭会话。不能调用 account/config/fs/command 等任意原生管理接口。
- 原生通知保持原结构，不模拟 Responses SSE 或完整 Response JSON；真实原生 ID、工具回调和模型事件均由原生后端生成。

## 工具执行边界

客户端注册的业务函数通过 `item/tool/call` 回调到客户端执行。已关闭 shell、浏览器、应用、插件等主要宿主能力，并使用只读沙箱、untrusted 审批策略；未开放的回调自动拒绝。

当前安装版本仍保留代码编排和资源枚举等原生内置能力，部分功能开关无法完全移除。因此不能宣称服务器完全不执行任何原生工具代码；动态业务函数由客户端执行与原生内部编排是两个不同边界。不支持将这个入口当作对任意不可信调用方的完备隔离沙箱。

“原生传输”表示模型连接由原生可执行文件持有，不代表与个人桌面任务的提示词、工具集合、网络指纹或会话完全相同。除本机配置路由外，独立 OAuth 账户配置接入后也可使用该协议；凭据导入与桌面复用见 [OAuth 账户](OAUTH-ACCOUNTS.md)。

## 示例和验收

```powershell
$env:BRIDGE_NATIVE_URL = "ws://127.0.0.1:4317/v1/native"
$env:BRIDGE_API_KEY = "<调用方密钥>"
$env:BRIDGE_MODEL = "<已启用模型>"
node examples/native_client.mjs
```

示例依赖项目已有的 ws 包，会产生真实模型请求。

`native_direct` 集成测试使用独立目录、合成凭据与本地合成模型，核验每条上游连接的 Windows PID 为官方 app-server，并验证客户端工具回传与同一线程第二轮：

```powershell
$env:BRIDGE_NATIVE_INSTALLATION = (Resolve-Path '.cache/launch-config.json').Path
node scripts/cargo-with-memory.mjs test --locked --test native_direct -- --ignored --test-threads=1
```

协议参考：[官方 App Server 文档](https://learn.chatgpt.com/docs/app-server)。以本机版本导出 schema 为准。

## 可选输入与工具扩展

连接开始的 `thread/start` 可以声明 `capabilities:["imageInput","audioInput","namespacedTools"]`。只声明需要的能力。账户明确关闭对应能力时排除该路由。声明 `audioInput` 时，当前原生模型目录必须为目标模型列出 `audio`。

- `turn/start` 支持 `{"type":"image","url":"data:image/png;base64,..."}` 和 `{"type":"audio","url":"data:audio/wav;base64,..."}`。
- 工具回复的 `contentItems` 可混合 `inputText`、`{"type":"inputImage","imageUrl":"data:image/png;base64,..."}` 和 `{"type":"inputAudio","audioUrl":"data:audio/wav;base64,..."}`，适用于客户端视频工具的画面与音轨。
- 除内嵌数据外，图片和音频输入可用 `fileId` 引用[当前 Key 与分组上传的附件](RESPONSES.md#临时媒体文件)。不接受 `localImage`、`localAudio`、服务器文件路径、远程 URL 或外部文件 ID。每条消息最多 32 MiB，每次输入或工具结果最多 32 张图片，单张最多 4 MiB，图片和音频合计最多 16 MiB。媒体格式见[音频与视频工具输入](RESPONSES.md#音频与视频工具输入)。

`dynamicTools` 支持原生 namespace：`{"type":"namespace","name":"client","description":"...","tools":[{"type":"function","name":"echo","description":"...","inputSchema":{"type":"object"}}]}`。工具回调保留 namespace，按原生 JSON-RPC id 回复。函数可声明 `outputSchema`。回复可使用 `{"success":true,"structuredContent":{"value":1}}` 或 `{"success":false,"errorMessage":"读取失败"}`。启动时可按需声明 `webSearch`、`imageGeneration`，实际工具由原生提供方决定。显式设置 `requestUserInput:true` 可接收 `item/tool/requestUserInput`，回复必须使用当前回调 ID 及对应问题的 ID。命令、文件、权限审批和宿主 MCP 追问不向远程 Key 开放。

## 连接内的轮次与线程

所有操作均限定在建立连接时选定的账户、独立进程和 Key 内。不会从账户目录加载其他线程，不接受路径和外部历史。断开即释放，不能用新连接恢复。原生临时线程没有持久历史，中转使用当前连接内已确认的事件实现以下子集。

- `turn/start` 可带 `model`、`effort`、`summary`、`serviceTier`、`serviceTierForTurn` 或 `outputSchema`。独立工具产出可以提交 `{"input":[],"toolOutput":{"name":"clock","output":"12:00","retain":true}}`。在途 `turn/steer` 接受用户输入和 `expectedTurnId`，`turn/settings/update` 接受 `turnId`、模型、强度、摘要和服务等级。切换目标需通过原 Key、分组、当前账户及进程模型目录校验。更新只影响后续推理步骤。
- `thread/list`、`thread/read`、`thread/turns/list`、`thread/items/list` 查询本连接的线程和事件。分页使用 `limit` 和返回的 `nextCursor`。归档和取消归档使用 `thread/archive` 和 `thread/unarchive`。归档只改变当前连接的可见状态。在历史容量范围内，已中断或失败的轮次按实际状态列出，后续完成的轮次和条目仍可查询。
- `thread/fork` 可指定 `lastTurnId` 或 `beforeTurnId`。`thread/revert` 通过 `beforeTurnId` 回退，返回新线程 ID。`thread/resume` 只切换至本连接内仍存活的未归档线程。切换前须结束本轮并清空待发队列。连接最多创建 8 个临时线程，共保留 32 MiB 历史，压缩、不完整或跨模型的历史不能创建新分支。
- `thread/queue/add` 接受 `clientUserMessageId` 和 `input`。支持 `list`、`update`、`delete`、`reorder` 和显式 `start`，最多 64 条、32 MiB。仅 `start` 启动轮次。
- `thread/goal/set`、`thread/goal/get`、`thread/goal/clear` 管理当前线程目标。活跃目标随下一条用户输入提交，按实际通知累计用量并在轮次结束时更新预算状态，不后台自动运行。`review/start` 限当前模型的 `inline` 自定义指令审查，不能指定宿主仓库或分支。
- 实时双向语音 `thread/realtime/*` 未开放。录音可用 `audio` 或 `turn/steer` 提交。

## 原生会话生命周期

连接先校验 Key、Host/Origin、模型权限和起始消息，再取得当前分组、Key 与账户的准入额度。每个连接拥有独立原生进程和临时线程；提供方配置复核后才发送 turn，客户端只能回答本连接正在等待的工具回调。真实 thread、turn、item 和回调 ID 保留原值，用量来自原生通知。

准入租约覆盖整个连接，包括工具等待与轮次间空闲。传输使用有界队列、消息大小限制及发送超时；事件丢失、未知方法、跨会话或重复工具回复会结束会话。关闭、取消、超时或权限失效时中断轮次，回收所属进程树，结算后释放额度。HTTP/SSE 的请求级生命周期见 [Responses 接入](RESPONSES.md)。

## 客户端身份与证明

安装检测保留启动配置中的 `codex_desktop`。中转站启动原生 app-server 时，将 `CODEX_INTERNAL_ORIGINATOR_OVERRIDE` 和会话初始化的 `clientInfo.name` 设为 `Codex Desktop`，移除子进程继承的终端标识。原生程序据此生成 User-Agent 和 Originator。桌面安装使用检测到的应用版本，独立安装使用实际 CLI 版本。原生账户的图片、搜索、显式压缩和订阅查询走独立 HTTP 时复用各自实例的身份。API Key 直连沿用原有透传逻辑，不注入原生客户端身份。

这四类原生账户请求和[单独导入 Refresh Token](OAUTH-ACCOUNTS.md#独立账户的登录与凭据)时的一次性交换共用[原生 HTTP 传输设置](../crates/relay/src/codex_http.rs)。按账户配置解析代理，使用相同的 [TLS 和自定义 CA 规则](RESPONSES-COMPATIBILITY.md)，不强制 HTTP/1.1。支持 gzip、zstd 响应，解码后仍受各接口的大小限制。不跟随重定向，不自动重放请求。令牌交换时尚未启动原生实例，不添加实例身份或会话头。

图片、搜索和显式压缩使用内置 `openai` 提供方时，`version` 默认取当前实例的 Codex CLI 版本。自定义提供方的 `query_params` 按键值编码后追加到原有 URL 查询参数中。图片和搜索按本次中转请求生成轮次元数据，显式压缩沿用[独立的会话隔离规则](RESPONSES-COMPATIBILITY.md)。订阅查询不发送轮次元数据。

可在账户详情查看运行实例的 User-Agent。协议适配和本地抓包不能证明中转站与桌面 GUI 的提示词、工具、网络指纹或设备身份完全相同。

`Rpc::set_attestation_provider` 可在初始化前注册私有证明回调；普通后端未注册真实提供方，声明 `requestAttestation: false`。已注册时，`attestation/generate` 只接受空参数，同一连接最多一个待处理请求，8 秒超时，返回值须为非空、最多 64 KiB 且可作为 HTTP 头的令牌。令牌仅回到原生 RPC，不进入客户端事件流；回调不验证签名或服务端接受状态。协议探测入口见 [开发检查](DEVELOPMENT-CHECKS.md#协议探测与实验)，协议依据为 [官方 app-server 文档](https://learn.chatgpt.com/docs/app-server)。
