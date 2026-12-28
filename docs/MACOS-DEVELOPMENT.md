# macOS 开发与启动

项目使用 Rust + React + SQLite，原生账户通过官方 app-server 执行。macOS 开发面向 Apple Silicon，验证入口与边界见下方[验证命令](#验证命令)。便携包构建见[生成便携包](#生成便携包)，接收者使用说明见 [macOS 便携版](MACOS-PORTABLE.md)。

## 环境

需要 Xcode Command Line Tools、Git、CMake、Rust stable（含 rustfmt / Clippy）、Node.js 24 和 pnpm 10.30.3。原生账户使用官方 Codex：自动模式检测已安装的官方应用包，无需启动桌面。独立模式只需指定支持 `app-server` 的 Codex 可执行文件。仅使用 [B 方案](../experiments/official-transport/README.md)或 API Key 直连时无需准备原生安装。

自动模式优先复用已校验的安装缓存。首次使用或升级后先检查 `/Applications` 和 `~/Applications`，再通过 Spotlight 查找标识为 `com.openai.codex` 的应用包。根据 Info.plist 定位主程序，校验应用包和内置后端的签名。

若常规路径未命中，或显式指定 `--desktop-pid`，则根据运行中桌面的真实可执行路径和进程父子关系定位后端。支持桌面通过应用包内辅助进程启动 app-server；同一路径的多个后端合并识别，排除 app-server 自身任务启动的后端。应用包路径可包含空格，应用名称可不同于 `Codex.app`。

macOS 通过文件大小、修改时间和 inode 识别程序或归档被替换的情况。安装更新、重试和实例回收规则见 [Codex 安装与更新](CODEX-INSTALLATION.md)。安装校验与推理复用的分工见[原生安装与身份检测](ARCHITECTURE.md#原生安装与身份检测)。

## 首次启动

在项目根目录执行：

```sh
pnpm install --frozen-lockfile
pnpm build:release
pnpm start
```

自动模式在首次使用本机配置时检测安装。若要提前检测，可在启动服务前运行 `pnpm run prepare:desktop`。托管安装和独立模式在服务启动后通过管理台设置，见 [Codex 安装与更新](CODEX-INSTALLATION.md)。

管理界面为 `http://127.0.0.1:4317/`。已有构建可在 Finder 中双击项目根目录的 `启动中转站.command`：服务在后台启动，就绪后自动打开管理页面，重复双击会复用本项目的现有服务。可以关闭启动器的终端窗口和浏览器；停止服务请在管理页面点击“停止中转站”。日志位于 `.cache/launcher-4317.stdout.log` 和 `.cache/launcher-4317.stderr.log`。文件大小和保留时间见[服务日志](MACOS-PORTABLE.md#服务日志)。若端口被其他服务或另一份项目占用，启动器会提示错误。

启动器优先使用便携包根目录的 `codex-relay`，源码目录中则优先使用已构建的 `target/release/codex-relay`，不存在时尝试 `target/debug/codex-relay`，不需要 Rust、Node 或 pnpm 在 PATH 中。`pnpm build:release` 构建 release，`pnpm start` 使用 release；开发调试可运行 `pnpm start:debug`。切换构建版本前，先在管理页面停止已有服务，再启动。若存在 `data/network.json`，双击启动器会自动加载；源码项目首次使用启动器前需完成构建。使用模型前须启用账户接入。

终端中也可执行 `./启动中转站.command --port 4327 --no-browser`，指定端口或跳过打开浏览器。若文件复制后丢失执行权限，在项目目录运行 `chmod +x 启动中转站.command`。

也可通过脚本操作。按需选择一条命令。

```sh
# 可选，检测并保存自动模式的安装记录
./scripts/Prepare-Relay.sh
# 前台启动
./scripts/Start-Relay.sh
# 或在前台启动时要求管理令牌
./scripts/Start-Relay.sh --require-admin-token
```

终端 Ctrl+C、SIGTERM 和页面“停止服务”均进入清理路径；关闭浏览器不会停止服务。开发前端可另开终端运行 `pnpm dev:web`。

## OAuth 与网络

1. 在“账户管理”点击“添加账户”，选择“使用本机 Codex”；检测成功后确认名称和分组，点击“连接并启用”。独立模式先在“系统设置 → 环境与诊断 → 原生运行环境”校验并保存 Codex 路径。
2. 在账户列表或详情检查“启用账户”状态；首次启用只读取认证与配置并预热实例，不发送模型推理请求。
3. 给账户所在分组创建客户端 API Key，使用 `http://127.0.0.1:4317/v1` 或 `ws://127.0.0.1:4317/v1/native`。

桥仅调用官方 `getAuthStatus(includeToken=true, refreshToken=false)` 读取桌面 AT，再通过 `account/login/start(chatgptAuthTokens)` 注入独立推理进程。绑定文件只保存身份、模式与代次，不保存桌面 AT/RT；刷新仍由原生后端负责。没有退出、改写或删除个人桌面登录。

若原生接口确认登录但没有返回 AT，显示 `DESKTOP_OAUTH_TOKEN_UNAVAILABLE`。浏览器/设备码独立登录、完整凭据导入及 AT-only 导入入口仍保留。账户根目录、实例和 home/workspace 为 `0700`，桥写入的凭据文件为 `0600`，拒绝符号链接账户目录。

可在“账户详情 → 接入与调度”配置账户的 app-server 代理。保存后立即重启原本运行的实例，会中断该账户当前请求和登录；停止的账户保持停止。选择“直连”清除子进程代理；选择“指定代理”使用填写的 HTTP/HTTPS 地址，详见 [账户代理](OPERATIONS.md#账户代理)。

默认“自动”模式下，独立 app-server 不自动读取 macOS 系统代理。桥会在没有显式 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` 环境变量时，将系统全局手动 HTTP/HTTPS 代理传给新原生进程；显式环境变量优先，本机回环始终绕过代理。PAC、自动发现和仅 SOCKS 的设置不会转换为 HTTP 代理；此时可显式提供官方后端支持的代理环境变量。

经 app-server 执行的 Responses 请求，其模型 HTTP/TLS、上游 WebSocket、认证续期和后端重试由 app-server 处理。macOS 通过 libproc 真实程序路径和 lsof TCP 四元组校验连接归属，合成测试保留此检查。

## 生成便携包

在已安装前端依赖的源码目录双击 `打包便携版.command`，或运行：

```sh
python3 scripts/package_macos.py
```

打包机需要 Python 3.9+ 和上述开发工具。脚本重新构建前后端、检查本机 Mach-O 架构、系统动态库依赖及签名，按临时打包目录逐文件核对 ZIP 的 SHA-256 和权限，并在含空格的隔离目录解压启动验证。通过后仅在 `dist/` 下输出 ZIP，保留已解压的便携目录。验证不登录或发送模型请求。默认打包后在 Finder 显示 ZIP；命令行可加 `--no-reveal`。只有已经完成当前源码构建时才使用 `--skip-build`。

打包器按本机架构生成 `arm64` 或 `x64` 包；GitHub 自动构建只提供 `arm64`，见 [自动构建便携包](AUTOMATED-PACKAGES.md)。接收者无需安装开发工具，按包内 `使用说明.md` 启动。

## 验证命令

日常回归与完整检查的选择见[开发检查](DEVELOPMENT-CHECKS.md#日常检查与构建复用)。应用包识别、缓存刷新和进程识别见[安装识别与诊断界面](DEVELOPMENT-CHECKS.md#安装识别与诊断界面)。

原生安装、认证或生命周期改动可按影响选择以下 ignored 目标；这些测试需要本机已准备的官方安装，不属于日常默认检查：

```sh
export BRIDGE_NATIVE_INSTALLATION="$PWD/.cache/launch-config.json"
node scripts/cargo-with-memory.mjs test --locked -j1 \
  --test oauth_accounts --test native_direct --test native_responses \
  --test native_lifecycle --test native_cancellation \
  -- --ignored --test-threads=1
```

以上原生集成测试使用本机合成上游、合成凭据和临时账户目录，不消耗真实账号用量。生命周期测试还通过 `command/exec` 启动受控 sleep 后代，检查停止、Drop、父进程崩溃、Responses 取消及原生 turn/interrupt。

真实验收脚本须显式选择已登录账户；临时客户端 Key 只在脚本内存中使用，结束时撤销。脚本不启动浏览器登录，不打印或写出 OAuth 令牌：

```sh
node scripts/test_real_oauth.mjs --allow-real-requests \
  --account <桥内账户UUID> --verify-route
# 单独复验工具和多轮，避免重做已通过的文本请求：
node scripts/test_real_oauth.mjs --allow-real-requests \
  --account <桥内账户UUID> --skip-text
```

以下脚本只打开原生线程，不启动模型轮次；它会停止本机桥服务，用于验收断开、实例停止、服务退出和个人桌面进程保留。两次之间须重新启动桥：

```sh
node scripts/test_macos_lifecycle.mjs --account <桥内账户UUID> --shutdown api
./scripts/Start-Relay.sh
# 在另一个终端：
node scripts/test_macos_lifecycle.mjs --account <桥内账户UUID> --shutdown sigterm
```

安装缓存、原生协议与验收报告应在本机生成，不跨平台复制安装缓存或凭据。

## 边界

- 双真实账号隔离、过期续期、撤权和桌面切换账号需要对应真实环境验收；合成账号测试不能替代。
- 图片、音频、搜索、生图和 namespace 扩展默认自动接入。账户可明确关闭图片、音频、搜索或生图，无需先运行能力诊断。
- “桌面连接调试”仅支持 Windows；macOS 日常 OAuth/Responses/原生 WS 不依赖它，也不会重启个人桌面。
- macOS 使用新会话、持续跟踪后代的 PID/启动时间和退出时枚举回收，覆盖原生独立子会话；它不是面向恶意逃逸进程的操作系统容器。SIGKILL 直接杀死桥或系统崩溃无法运行正常退出清理。
