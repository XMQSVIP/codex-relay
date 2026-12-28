# B 方案的云端媒体接口（实验）

这些接口是**显式调用**，不会把已有 `input_video`、`video_read`、`/v1/files` 或音频消息自动上传、转换为 Sound 任务或开启 Live 通话。桌面应用是否使用这些独立接口，取决于客户端版本和它的路由设置。仅配置 Responses 的 Base URL 不保证会调用它们。

启用 B 并选中独立 OAuth 账户后，有对应分组和模型权限的中转 Key 可使用这些接口。请求带 `Authorization: Bearer <中转 Key>`，POST 默认 `Content-Type: application/json`。请先确认使用者的访问范围和上游费用。上游决定实际可用性和计费；中转站记录控制请求，不根据媒体时长推算消耗。未接入任意 MCP 主机、通用网盘或自动工具执行循环。

## 上传原视频或声音状态

1. `POST /v1/openai/backend-api/files`：`{"file_name":"clip.mp4","file_size":12345,"use_case":"codex"}`。向上游申请上传地址时使用通用文件名 `media`，保留已识别的音视频扩展名，例如 `media.mp4`。填实际字节数，可加 `codex_model`；未指定时按账户默认模型分配。Sound 续写状态文件改用相应文件名，并加 `"codex_connector_id":"connector_openai_audiogen","codex_action_name":"extend_audio"`。
2. 客户端按上游返回的 `upload_url` 和存储服务要求上传文件字节。**不要向签名 URL 发送中转 Key 或 OAuth 凭据**，也不要记录这个地址。此段数据不经过中转站。
3. `POST /v1/openai/backend-api/files/{file_id}/uploaded`，正文 `{}`。`status=retry` 时稍后再确认，`success` 后用返回的 `download_url` 和同一 `file_id` 调用工具。服务只保存确认地址的摘要。不要使用其他来源的 URL。

## 视频和 Sound 工具

`POST /v1/openai/backend-api/ps/mcp`，使用 JSON-RPC 2.0，单条请求。支持 `initialize`、`notifications/initialized`、`ping`、`tools/list` 和 `tools/call`。中转站按操作独立建立上游会话，不要求下游保存上游会话标识。示例：

```json
{
  "jsonrpc": "2.0", "id": 1, "method": "tools/call",
  "params": {
    "name": "video_understanding.get_metadata",
    "arguments": {"path": {"file_id": "file_example", "download_url": "<确认返回的 HTTPS 地址>"}}
  }
}
```

- `video_understanding.video_view`：`{"source_ref":"sediment://file_example","start":0,"end":2,"fps":1}`，必须是本 Key 已确认的视频。
- `sound.generate_audio`：例如 `{"caption":"雨滴落在木屋顶的声音","seconds":5}`。用返回的任务 ID 调用 `sound.get_audio_result`：`{"task_id":"<task_id>"}`。中转站不自动轮询，也不会因结果未知重发生成请求。
- `sound.extend_audio` 使用已确认的 `source_state`（结构与上面的 `path` 相同）或 `voice_id`，二选一。`sound.list_voices` 仅支持 `{"source":"voicecaster"}`；`sound.get_voice` 按 `voice_id` 查询。仅对能识别付费套餐的账户尝试 Sound，最终以实际授权和工具列表为准。

## Live

- `POST /v1/realtime/calls`（也可 `POST /v1/live` 或 `POST /v1/realtime`），发送 `{"sdp":"<完整 SDP offer>","session":{"model":"gpt-live-1-codex"}}`；也可用 `application/sdp` 或 `text/plain` 发送原始 offer。未指定模型或使用 `gpt-realtime` 系列别名时按 `gpt-live-1-codex` 校验权限。返回 SDP answer 与相对地址 `Location: /v1/realtime/calls/{id}`。
- 创建通话的 HTTP 请求会移除 `session.id`、`session.metadata`、`session.client_metadata` 和其他已知调用方身份字段。此过滤不处理 SDP、会话指令、后续 WebSocket 控制消息或 WebRTC 媒体。
- 使用同一 Key 对 Location 发起 WebSocket 升级，可选 `/v1/live/{id}` 或 `/v1/realtime?call_id={id}`。每通电话只允许一条控制连接，下行客户端发送 JSON 文本消息。WebRTC 媒体由客户端与上游协商，中转站不处理麦克风、音频编码或媒体流。
- 用完后 `POST /v1/realtime/calls/{id}/hangup`，正文 `{}`。不要把关闭控制连接当作已挂断。

## 边界

文件、任务、通话绑定创建时的 Key、账户、路由和模型，后续调用仍校验授权。绑定仅在内存中保存一小时，每 Key 最多 256 条，服务总计 4096 条。账户停止或服务重启会失去绑定，**不表示云端资源已删除、任务已取消或计费已停止**。请在停服前取回结果和挂断通话。控制请求体上限 1 MiB。上游协议或账户权限变化会导致请求失败；独立媒体请求不会改走 A。
