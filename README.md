<p align="center">
  <img src="web/public/relay-icon.png" alt="Codex Relay 项目图标" width="128" height="128" />
</p>

<h1 align="center">Codex Relay</h1>

Codex Relay 是一个自托管的模型 API 中转站。你可以在中文管理台集中管理本机 Codex、ChatGPT 账户和上游 API Key，让多个客户端通过同一个地址调用模型。

[下载便携包](https://github.com/XMQSVIP/codex-relay/releases) · [快速开始](#快速开始) · [客户端接入](docs/CLIENT-ACCESS.md) · [从源码运行](docs/DEVELOPMENT-CHECKS.md#从源码运行)

## 主要功能

- **分组与授权**　为不同客户端创建密钥，分别设置可用分组、模型和并发上限。
- **多账户调度**　账户繁忙时分流或排队，自动避开额度不足的账户，支持备用分组。
- **请求与用量**　查看请求详情和错误原因，按账户、密钥或模型统计 Token 用量。
- **模型调用**　支持 Responses API、流式输出、WebSocket 和工具调用。搜索、图片等能力取决于模型和上游。

## 快速开始

### 1. 下载并启动

从 [GitHub Releases](https://github.com/XMQSVIP/codex-relay/releases) 或 [Actions 构建产物](docs/AUTOMATED-PACKAGES.md) 下载对应平台的便携包，完整解压到可写目录。无需安装 Rust 或 Node.js。

| 平台 | 启动方式 |
| --- | --- |
| [Windows x64](docs/PORTABLE-README.md) | 双击 `启动中转站.cmd` |
| [macOS Apple Silicon](docs/MACOS-PORTABLE.md) | 双击 `启动中转站.command`，首次打开可能需要在系统设置中允许 |
| [Linux x64 / ARM64](docs/LINUX-SERVER.md) | 在终端运行 `./start-linux.sh --require-admin-token` |

Windows 和 macOS 会自动打开[本机管理台](http://127.0.0.1:4317/)。远程访问 Linux 服务器请参考 [Linux 部署说明](docs/LINUX-SERVER.md)。

> **首次启动请先检查访问权限。** 默认配置允许外部访问，管理台免登录。请在可信网络中启动，进入“系统设置 → 访问安全”设置后台密码。仅在本机使用时，关闭外部访问。客户端调用始终需要 API Key。

### 2. 添加账户

进入 **账户管理 → 添加账户**，选择一种方式。

- **使用本机 Codex**　先在本机完成登录或提供方配置，确认检测结果和分组后，点击“连接并启用”。
- **登录其他 ChatGPT 账户**　按提示完成授权，选择分组并启用账户。
- **API Key**　填写上游 API 前缀和密钥，保存后手动启用。此方式无需安装 Codex。

本机配置和 A 方案需要官方 Codex。仅使用 [B 方案](experiments/official-transport/README.md#独立账户管理) 的独立 ChatGPT 账户可选择“仅创建，稍后登录”，先在 **系统设置 → 上游传输** 勾选账户、启用 B 并保存，再回到账户详情登录，无需在中转站安装 Codex。Windows 和 macOS 可自动检测已有安装，Linux 或尚未安装的设备可在管理台[安装 Codex](docs/CODEX-INSTALLATION.md)。

### 3. 创建密钥并连接客户端

在 **分组与接入** 中选择账户所在的已启用分组，点击 **创建 API Key**。在支持 Responses API 的客户端中填写以下三项，或直接从密钥菜单[复制 Codex 配置](docs/CLIENT-ACCESS.md#使用密钥配置-codex)。

| 配置项 | 填写内容 |
| --- | --- |
| Base URL | 本机使用 `http://127.0.0.1:4317/v1`，远程使用管理台提供的可达地址 |
| API Key | 刚在中转站创建的密钥，请勿填入上游密钥 |
| 模型 ID | 账户支持且该密钥有权使用的模型 |

## Python 调用示例

安装 `openai` 包，替换示例中的密钥和模型 ID 后运行。

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:4317/v1", api_key="<中转站 API Key>")
response = client.responses.create(model="<模型 ID>", input="你好！", store=False)
print(response.output_text)
```

## 注意事项

- [模型降智检测](docs/ACCOUNT-MANAGEMENT.md#模型降智检测)默认在账户启动就绪后及此后每 24 小时运行，每轮完整检测发送 3 个请求，消耗上游额度。可在“系统设置 → 连接与调度”关闭定时自动检测。
- 关闭浏览器后服务仍在运行。更新前请通过侧栏底部的电源按钮停止服务，备份 `data/`、`.cache/` 和 `relay.config.json`。这些文件可能包含凭据，请勿分享。开发版不保证旧数据兼容。
- 仅向可信用户开放服务。进程和会话隔离无法提供完整的[不可信租户沙箱](docs/NATIVE-DIRECT.md#工具执行边界)。

## 更多文档

- **账户与部署**　[账户管理](docs/ACCOUNT-MANAGEMENT.md) · [登录与凭据](docs/OAUTH-ACCOUNTS.md) · [Codex 安装与更新](docs/CODEX-INSTALLATION.md) · [端口与网络](docs/NETWORK-ACCESS.md)
- **接口与示例**　[Responses 接入](docs/RESPONSES.md) · [图片接口](docs/IMAGES.md) · [原生会话](docs/NATIVE-DIRECT.md) · [Python 工具调用](examples/responses_client.py) · [JavaScript 工具调用](examples/responses_client.mjs)
- **运行与开发**　[调度与统计](docs/OPERATIONS.md) · [可选上游传输](experiments/official-transport/README.md) · [开发检查](docs/DEVELOPMENT-CHECKS.md) · [后端架构](docs/ARCHITECTURE.md)
