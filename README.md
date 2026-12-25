<p align="center">
  <img src="web/public/relay-icon.png" alt="Codex Relay 项目图标" width="128" height="128" />
</p>

<h1 align="center">Codex Relay</h1>

**Codex 中转站 · 统一管理账户，为客户端提供模型 API**

Codex Relay 将本机 Codex 配置和独立 OAuth 账户接入统一的 API 入口。通过中文管理界面管理账户、分组和密钥，让客户端使用 Responses API 或 WebSocket 调用模型，查看请求状态与用量。

支持 Windows x64、macOS Apple Silicon（M 系列）和 Linux x64 / ARM64 服务器。Linux 使用独立 Codex 或 API Key 直连，无需图形桌面。本机配置和 ChatGPT 账户的 Responses 请求通过官方 Codex 的 `app-server` 转发。也支持导入 API Key 账户，直接连接自定义上游，提供 Responses HTTP/SSE、WS 优先及图片接口，无需 app-server。原生账户的兼容图片、搜索请求优先由官方工具执行；蒙版、指定尺寸等不兼容参数，或准备阶段确认原生工具不可用时，在发出原生 turn 前选择 HTTP 直连，见 [图片接口](docs/IMAGES.md)。

[下载便携包](https://github.com/XMQSVIP/codex-relay/actions/workflows/portable.yml) · [接入文档](docs/RESPONSES.md) · [Windows 使用说明](docs/PORTABLE-README.md) · [macOS 使用说明](docs/MACOS-PORTABLE.md) · [Linux 服务器部署](docs/LINUX-SERVER.md)

修改访问端口：编辑根目录 `relay.config.json` 的 `port` 并重启，Windows / macOS / Linux 共用。详见 [端口配置](docs/NETWORK-ACCESS.md#修改服务端口)。

可选实验包括[从官方源码构建隔离的 Codex 后端](docs/CORE-WORKER.md)和 [B 方案 · 在中转站内复用官方 HTTP 与 WebSocket 网络库](experiments/official-transport/README.md)。本版便携包内置 B 方案，默认关闭。进入 **系统设置 → 上游传输**，启用并勾选要试用的独立 OAuth 账户。其他账户继续走原路径，客户端地址、分组和 Key 权限不变。

## 主要功能

- **账户管理**：使用本机 Codex 配置、独立 OAuth 登录、凭据导入或 API Key 直连，查看账户状态、订阅到期日期、周期用量与剩余额度。
- **分组与密钥**：每个 API Key 可按优先级授权多个分组，独立设置模型范围和跨组共享的并发上限。
- **并发调度**：同一账户可同时处理多个对话，支持排队、故障冷却、额度不足时自动避让和可配置的原生账户亲和时间。
- **客户端接入**：提供 Responses HTTP/SSE、Responses WebSocket 和原生 WebSocket，支持文本多轮与客户端工具调用。
- **请求与用量**：查看请求详情，按 Key、模型和错误码筛选，统计 Token、缓存命中率及账户／密钥／模型排行。
- **网络配置**：默认允许外部访问，可配置访问权限、独立 API 端口、HTTPS 和反向代理。
- **Linux 原生环境**：每天检查官方 Codex 稳定版，支持手动或自动升级，通过可用代理或直连下载并校验；支持复制下载链接、指定已有二进制路径、回退到上一版和手动删除旧版。

图片输入、[音频与视频工具输入](docs/RESPONSES.md#音频与视频工具输入)、搜索和生图默认自动接入，可在账户的“高级能力”中关闭；实际可用范围取决于原生程序、模型和提供方。客户端 function/custom/namespace/MCP 工具默认可用，业务工具由客户端执行。具体支持范围见 [Responses 接入说明](docs/RESPONSES.md)。

## 快速开始

### 1. 下载并启动

在 [GitHub Actions 构建页面](https://github.com/XMQSVIP/codex-relay/actions/workflows/portable.yml) 选择一次成功完成的运行，从 **Artifacts** 下载对应平台的便携包：

| 平台 | 下载名称 | 启动文件 |
| --- | --- | --- |
| Windows x64 | `CodexRelay-windows-x64-…` | `启动中转站.cmd` |
| macOS Apple Silicon | `CodexRelay-macos-arm64-…` | `启动中转站.command` |
| Linux x64 / ARM64 | `CodexRelay-linux-x64-…` / `CodexRelay-linux-arm64-…` | `./start-linux.sh --require-admin-token` |

若下载得到外层归档，先解压外层，再将里面的便携 ZIP 完整解压到可写文件夹。Windows / macOS 双击启动文件后，浏览器会自动打开管理页面：`http://127.0.0.1:4317/`。Linux 在终端前台启动，远程访问和 systemd 后台运行见 [Linux 部署](docs/LINUX-SERVER.md)。

便携包仅包含运行必需文件和根目录使用说明；完整文档与示例保留在本源码仓库。Windows 的 `scripts/` 只保留必要启动脚本。

便携版无需安装 Rust、Node.js 或 pnpm。本机配置和 ChatGPT 账户需要官方 Codex 可执行文件，可在管理台托管安装、指定独立程序或使用桌面客户端附带的版本；仅使用 API Key 直连账户时无需安装。包内不包含官方客户端和登录凭据。macOS 包未使用 Apple Developer ID 签名或公证，首次打开可能需要按系统提示允许。

项目尚未正式发布，接口、配置和存储格式按当前实现调整，不保留旧开发版本的兼容层或迁移路径。需要重新初始化开发数据时，先停止服务并备份；程序不会自动清空数据。详见 [开发阶段约定](docs/ARCHITECTURE.md#开发阶段约定)。

下载可选择 Actions 构建产物或 [GitHub Release](https://github.com/XMQSVIP/codex-relay/releases)。推送新版本到 `main` 后，打包和开发检查通过才会自动发布。下载和校验步骤见[便携包下载说明](docs/AUTOMATED-PACKAGES.md)。

### 2. 添加账户

1. 使用本机配置时，请先完成登录或提供方配置。Windows/macOS 自动模式会查找已安装的官方 Codex，无需启动桌面。使用独立 Codex 或托管安装时，请先[配置原生运行环境](#codex-安装与更新)。
2. 在管理页面进入“账户管理”，点击“添加账户”，选择“使用本机 Codex”。
3. 自动检测后确认账户名称和所属分组，点击“连接并启用”。
4. 需要多个账户时，可继续独立登录其他 OAuth 账户或导入自己的凭据，启用接入并分配分组。

也可在“添加账户”选择“API Key”，填写上游 API 前缀和密钥，保存后手动启用，无需检测原生安装。

本机配置支持 ChatGPT 登录、第三方 Responses 提供方和官方 API Key。多个本机配置实例读取同一份提供方配置，上游账户与额度可能共享。详细步骤见 [账户管理](docs/ACCOUNT-MANAGEMENT.md) 和 [OAuth 账户](docs/OAUTH-ACCOUNTS.md)。

### 3. 创建密钥并接入客户端

在“分组与接入”选择账户所属且已启用的分组，点击“创建 API Key”。需要主备切换时，点击“添加备用分组”，用上下箭头调整优先级。在客户端填写以下信息。

| 配置项 | 填写内容 |
| --- | --- |
| Base URL | 本机默认 `http://127.0.0.1:4317/v1`；远程调用使用管理页面提供的可达地址 |
| API Key | 在中转站创建的密钥 |
| 模型 ID | 账户支持且密钥允许的模型，或在“系统设置 → 连接与调度”配置的[映射名称](docs/CLIENT-ACCESS.md#模型映射) |

客户端需支持 Responses API。SDK 调用方无需安装 Codex，只需能访问中转站。

安装 Python 的 `openai` 包后，可用以下示例发起请求：

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:4317/v1",
    api_key="<中转站 API Key>",
)

response = client.responses.create(
    model="<模型 ID>",
    input="你好，请介绍一下你自己。",
    store=False,
)
print(response.output_text)
```

默认返回完整 JSON；需要流式输出时，使用 `client.responses.stream(...)` 或显式传入 `stream=True`。工具调用由客户端执行，再提交工具结果。完整示例见 [Python 工具调用](examples/responses_client.py) 和 [JavaScript 工具调用](examples/responses_client.mjs)。原生长连接客户端可使用 `/v1/native`，详见 [原生会话协议](docs/NATIVE-DIRECT.md)。

Codex 的 Responses WebSocket 使用同一 `/v1/responses` 路径，按每次请求占用并发额度；`/v1/native` 使用单独的原生会话协议，连接期间持续占用额度。可在密钥菜单中复制 Codex 配置，步骤见 [调用方接入](docs/CLIENT-ACCESS.md#使用密钥配置-codex)。

## 日常使用

- **调整并发**：在账户详情“接入与调度”中设置账户并发上限，新账户默认 5；服务总并发默认自动汇总账户容量，也可切换手动设置。同时检查 API Key 并发；请求受这三项上限共同约束，超出可用容量时排队。
- **账户亲和**：在“系统设置 → 连接与调度”设置原生账户亲和时间，默认 24 小时，可设为 1–720 个整数小时；原账户繁忙时立即分流，恢复可用后优先回到原账户。此时间控制本地选路，不保证原生线程或上游 Token 缓存保留；详见 [账户亲和](docs/OPERATIONS.md#多账户智能调度)。
- **查看版本**：管理台侧栏底部显示正在运行的中转站版本。本机可运行 `codex-relay --version` 核对程序文件的版本。源码版本及发布流程见[版本管理](docs/AUTOMATED-PACKAGES.md#版本管理)。
- **停止服务**：关闭浏览器不会退出服务。点击管理台侧栏底部版本信息旁的电源图标，确认“停止整个中转站”；手机端先展开导航菜单。再次使用时双击启动文件，重复双击会打开现有服务页面。
- **更新程序**：停止服务并备份 `data/` 和 `.cache/`，替换程序、启动脚本和前端文件，保留自己的 `relay.config.json`。开发阶段存储结构调整后，测试数据可能需要重新初始化，程序不会自动清空已有数据。
- **保存数据**：账户、密钥、配置和统计位于 `data/`，安装记录与日志位于 `.cache/`。这些目录包含本机运行信息和凭据，不要随便携包分享。
- **请求原文调试**：在“系统设置 → 环境与诊断”开启后，新请求的正文和响应会限长保存，供管理员在请求详情查看。关闭或重启服务会清空已保存原文；默认关闭，详见 [采集范围与清理规则](docs/DEVELOPMENT-CHECKS.md#请求原文调试)。

首次启动默认后台免登录且允许外部访问，客户端 API 始终需要 API Key；已有访问设置保持不变。在“系统设置 → 访问安全”可配置后台密码、关闭外部访问，或设置[模型请求 UA 白名单](docs/NETWORK-ACCESS.md#模型请求-ua-白名单)。其他电脑使用服务电脑的实际 IP 或域名连接。主端口同时提供后台和 API；需要仅开放 API 或配置 HTTPS 时，可使用独立客户端端口。详见 [网络配置](docs/NETWORK-ACCESS.md)。

### Codex 安装与更新

Windows 和 macOS 的自动模式无需启动官方桌面。首次选择“使用本机 Codex”或启用带凭据的原生导入账户时，中转站会自动检测安装。只使用 API Key 直连账户时可跳过安装。

在“系统设置 → 环境与诊断 → 原生运行环境”查看当前模式、安装路径、上次校验时间和运行中的后端版本。更改下拉选项后，“待启用”表示尚未切换。完成下表中的操作后，以“当前生效”和“Codex 路径”为准。点击“取消切换”可恢复原选择。

| 运行模式 | 如何处理升级 | 立即检查或切换 |
| --- | --- | --- |
| 自动模式（Windows、macOS） | 优先复用已校验的安装记录。没有记录、路径失效或检测到版本变化时，查找 Windows 已注册的官方应用包或 macOS 应用包。 | 首次点击“检测安装”，已有记录时点击“重新检测安装”。从托管安装或独立模式切回时，选择“自动模式”并点击“检测并启用”。 |
| 独立模式（Windows、macOS、Linux） | 程序在原路径更新后，后台会重新校验并更新版本记录。路径失效时需重新指定。此模式不支持桌面调试。 | 填写支持 `app-server` 的可执行文件绝对路径（Windows 为 `codex.exe`，macOS/Linux 为 `codex`），点击“校验并保存路径”。 |
| 托管安装（Windows、macOS、Linux） | 中转站单独保存官方 Codex 后端。默认手动升级，可开启“自动升级”。 | 首次点击“安装并启用 Codex”，升级时点击“下载并启用新版”，也可选择已安装的版本。详见 [Linux 部署](docs/LINUX-SERVER.md)。 |

**使用托管安装**时，先选择“托管安装”，点击“检查更新”查看稳定版，也可直接点击“安装并启用 Codex”。Windows/macOS 首次发起托管版本检查或安装后开始每天查新版，Linux 从服务启动时开始检查。检查失败一小时后重试。

**自动升级**默认关闭。开启后，从下一次后台检查起，只有当前使用托管版且官方发布了更高的稳定版时，中转站才会自动下载、校验并等到空闲后启用。开关重启后仍有效。首次安装仍需手动确认，点击“检查更新”只查询版本。此设置不会切换运行模式或修改官方桌面。

优先从 GitHub Releases 查询最新稳定版。GitHub 接口不可用时改查官方 npm。下载只针对中转站主机的系统和架构（x64 或 ARM64）。优先使用官方 GitHub Releases 的单文件压缩包，下载源不可用时改用同版本的官方 npm 平台包，校验失败时停止。每个新版本只保存后端可执行文件和版本记录，位于账户目录同级的 `native-codex/versions/`，无需全局安装。下载与校验期间仍可使用原版本。独立模式和托管安装均不支持桌面调试。

**手动启用、升级或回退**时，如果所选托管版本、程序路径和文件摘要与当前配置一致，中转站会保留正在运行的进程和请求。需要切换时，校验通过后会立即中断原生请求、待处理的工具回调和进行中的登录。自动升级只等原生账户的请求、登录、维护和工具回调结束。API Key 直连请求不会被中断，也不会阻止自动升级。两种方式都要等旧版账户进程全部退出后才启用所选版本。停止失败或等待超过 60 秒时保留原版本，已中断的请求不会自动重放。如果自动升级正在等待空闲，可点击“取消操作”，再点击“启用最新版本”，无需重新下载。

**托管版本回退**：切换成功后只保留当前版和上一次实际启用的托管版本。点击上一版的“启用”即可回退。自动升级会跳过刚退掉的版本，直到有更高的稳定版。仍可手动切回。更早的版本自动清理，仍被进程使用的版本等到空闲后再清理。升级失败或取消时不会清理原有版本。

请勿在 `native-codex/staging/` 存放其他文件。这里存放下载包、解压文件和待删除的旧版本。删除旧版本时，服务先将它移出版本列表，再清理文件。删除中断或失败后，服务会在启动时及之后每分钟重试。只有确认没有安装任务、配置引用或进程占用时才会清空临时区。清理不会扫描同级目录或修改回退记录。

如果更新源版本低于当前版，管理台会禁用升级按钮。自动升级等待账户空闲后会再次核对新版文件摘要，文件丢失或变化时保留原版本和旧账户进程。

**修复托管程序** 版本记录有效但程序缺失或摘要不匹配时，在“已安装版本”找到标为“需要修复”的版本。先停止使用它的账户实例，等原生账户空闲，再点击“修复”。服务重新下载并校验同版本程序，文件摘要与原记录一致才替换。修复保留当前版本选择和回退记录。

服务启动时先校验已保存的安装，再预热账户。运行期间每 30 分钟检查安装文件是否变化，Windows 自动模式还会核对应用包位置。本机连接检测或账户接入检查发现更新时，自动模式会重新检测安装，独立模式会立即请求后台重新校验原路径，无需重新保存路径。托管程序摘要不匹配时仍需修复。新安装通过校验后才会替换 `.cache/launch-config.json`。安装检测不发送模型请求。使用原生账户仍需有效的登录凭据或提供方配置。

[模型降智检测](docs/ACCOUNT-MANAGEMENT.md#模型降智检测)默认开启。原生和 API Key 账户每次启动就绪后（包括服务重启恢复时）检测一次，此后默认每 24 小时检测一次。每轮完整检测发送 3 个请求，消耗上游额度。可在“设置 → 连接与调度 → 模型降智检测”中关闭“定时自动检测”，同时停用启动和定时检测，也可按需开启默认关闭的“自动跳过降智账户”。

**版本怎么看？** 自动模式分别显示官方桌面版本和内置后端的 `codex-cli` 版本，独立模式和托管安装只显示后端版本。自动检测或独立模式刷新安装时，已有请求和匹配的工具回调可在旧进程完成。页面显示旧实例等待退出时，无需手动停止。已启用的原生账户会在预热时重新读取模型及工具能力。

**校验失败怎么办？** 在“原生运行环境”查看原因。首次自动检测找不到安装时，确认中转站所在机器已安装官方应用，或切换到独立模式指定程序路径。已有安装记录的后台校验失败后，服务约 60 秒后自动重试。文件暂时缺失、安装暂时无法定位或查询超时时，本次服务运行期间已通过校验的健康实例最多可继续处理兼容请求 30 分钟，重试不会延长时限。需要新进程的请求会失败，API Key 直连仍可用。

签名、身份、完整性校验失败，出现未知错误或临时故障超时后，受影响的实例停止接收新请求。后台每 10 秒尝试回收空闲实例，保留正在登录、处理请求或等待工具回调的实例直到空闲。

## 接口与使用范围

本机配置和 ChatGPT 账户通过官方 `app-server` 建立模型连接，提供 Responses 接口的适配能力；API Key 直连账户的参数与能力由上游处理。支持的参数、内容类型和工具范围见 [接口兼容说明](docs/RESPONSES-COMPATIBILITY.md)；部分可选参数会被忽略，请以 [Responses 接入说明](docs/RESPONSES.md) 为准。

客户端业务工具在调用方执行，原生后端仍可能运行内部代码编排。进程与会话隔离不等于完整的不可信租户沙箱，部署范围应与此边界相符。详见 [工具执行边界](docs/NATIVE-DIRECT.md#工具执行边界)。

## 从源码运行

需要 Rust 工具链（Windows 使用 MSVC）、Node.js 24 和 pnpm 10.30.3。构建含 B 方案的 release 还需要 Git、curl、tar、CMake 和官方源码及 Git 依赖的下载权限。原生账户需要支持 `app-server` 的官方 Codex，可使用桌面附带版本或独立可执行文件。在项目根目录逐条执行，确认每条命令成功后再继续：

```sh
pnpm install --frozen-lockfile
pnpm build:release
# 仅 Windows/macOS 自动模式：可选执行 pnpm run prepare:desktop 提前检测安装，无需启动桌面
# Linux 可在启动后选择托管安装或独立模式。API Key 直连可跳过
pnpm start
```

`pnpm start` 使用 release 构建；调试运行可使用 `pnpm start:debug`（普通调试版不含 B 方案）。制作便携包可使用根目录的 `打包便携版.cmd`（Windows）、`打包便携版.command`（macOS）或 `sh ./打包便携版.sh`（Linux，也可运行 `pnpm package:linux`）。环境准备和检查命令见 [Windows 开发说明](docs/WINDOWS-DEVELOPMENT.md)、[macOS 开发说明](docs/MACOS-DEVELOPMENT.md) 与 [Linux 服务器部署](docs/LINUX-SERVER.md)。

构建前自动检查可用内存。手动运行 Cargo 构建或测试时使用 `node scripts/cargo-with-memory.mjs <cargo 参数>`，可用 `pnpm check:memory` 查看当前并发限制。

日常改动先运行对应的快速检查，后端用 `pnpm check:quick:rust`，前端用 `pnpm check:quick:web`，两侧同时修改用 `pnpm check:quick`。再[按模块选择回归](docs/DEVELOPMENT-CHECKS.md#按模块选择回归)。完整检查、调试配置和资源限制见[开发检查](docs/DEVELOPMENT-CHECKS.md)。

官方 Codex 更新后，可运行 `pnpm check:native`，以临时安装记录、合成凭据和本地模拟上游验证兼容性。独立程序路径和升级测试用法见[安装识别与诊断界面](docs/DEVELOPMENT-CHECKS.md#安装识别与诊断界面)。

## 更多文档

| 主题 | 文档 |
| --- | --- |
| 账户、登录与额度 | [账户管理](docs/ACCOUNT-MANAGEMENT.md) · [OAuth 账户](docs/OAUTH-ACCOUNTS.md) |
| API、密钥与工具调用 | [Responses 接入](docs/RESPONSES.md) · [密钥与权限](docs/CLIENT-ACCESS.md) · [原生会话](docs/NATIVE-DIRECT.md) |
| 分组、并发与统计 | [运行管理](docs/OPERATIONS.md) |
| 网络与部署 | [网络配置](docs/NETWORK-ACCESS.md) · [Windows 便携版](docs/PORTABLE-README.md) · [macOS 便携版](docs/MACOS-PORTABLE.md) · [Linux 服务器](docs/LINUX-SERVER.md) |
| 开发与维护 | [开发检查](docs/DEVELOPMENT-CHECKS.md) · [后端架构](docs/ARCHITECTURE.md) · [管理界面](docs/UI-CONSOLE.md) · [会话生命周期](docs/NATIVE-DIRECT.md#原生会话生命周期) |
