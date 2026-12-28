# Linux 服务器部署

Linux 无需图形桌面。本机配置和 A 方案使用独立 Codex 的 `app-server`。B 方案和 API Key 直连无需安装 Codex。Linux 不支持桌面自动检测、桌面调试和共享桌面连接。

## 运行要求

- x86_64（下载 `linux-x64`）或 aarch64（下载 `linux-arm64`），用 `uname -m` 确认。
- 发行程序使用 musl 静态链接，不要求主机安装特定版本的 glibc、Rust、Node.js 或 pnpm。适用于 Alibaba Cloud Linux 4 等 Linux 服务器；独立 Codex 自身的系统要求需另行满足。
- 原生账户需要支持 pidfd 的 Linux 内核（5.3 或以上）、可读的 `/proc` 和 `/bin/ps`（`procps` / `procps-ng`）；用进程句柄和创建时间跟踪跨会话的工具子进程。联网账户需可访问对应上游。
- 安装目录必须可写。`data/` 保存账户、访问设置与数据库，`.cache/` 保存独立 Codex 安装配置等状态；这两个目录属于同一套运行实例，一次只运行一个服务。

Alibaba Cloud Linux 4 可检查环境；缺少工具时由管理员安装：

```sh
uname -m
getconf GNU_LIBC_VERSION
command -v ps unzip
sudo dnf install -y procps-ng unzip ca-certificates
```

## 下载和首次启动

从 [GitHub Actions](https://github.com/XMQSVIP/codex-relay/actions/workflows/portable.yml) 下载对应 Linux 架构的构建产物，或从 [Releases](https://github.com/XMQSVIP/codex-relay/releases) 下载对应架构的 ZIP。Actions 下载若包含外层归档，先解开外层。

```sh
unzip CodexRelay-版本-linux-x64-时间.zip
cd CodexRelay-版本-linux-x64-时间
chmod +x codex-relay start-linux.sh
./start-linux.sh --require-admin-token
```

启动器保持前台运行，不打开浏览器，Ctrl+C 或 SIGTERM 会触发正常退出。根目录 `relay.config.json` 默认端口为 4317；可用 `./start-linux.sh --port 8080 --require-admin-token` 临时覆盖。发行包无需使用 `pnpm start`，包内没有开发工具或源码。

服务器首次启动建议保留 `--require-admin-token`，终端会打印带 `#token=...` 的管理链接。主端口监听所有 IPv4 网卡，项目默认开启外部访问；客户端 `/v1` 始终还需单独创建的 API Key。先通过 SSH 隧道进入管理台设置后台密码，再按需配置公网和 HTTPS：

```sh
# 在自己的电脑运行，替换实际 SSH 用户和地址。
ssh -N -L 4317:127.0.0.1:4317 用户@服务器地址
```

在本机浏览器打开服务打印的 `http://127.0.0.1:4317/#token=...`。阿里云安全组和服务器防火墙按实际访问方式放行；使用上述隧道时无需开放公网 4317。反向代理和独立 API 端口见仓库的 [网络接入文档](https://github.com/XMQSVIP/codex-relay/blob/main/docs/NETWORK-ACCESS.md)。

## 配置原生账户

仅使用 API Key 直连或 B 方案时可跳过本节。本机配置和 A 方案可在「系统设置 → 环境与诊断 → 原生运行环境」选择「托管安装」：

- 启动后检查官方稳定版，此后每天检查一次；检查失败一小时后重试。首次安装需点击「安装并启用 Codex」。默认手动升级，点击「下载并启用新版」即可。开启「自动升级」后，后台检查发现更高的稳定版时会自动下载、校验并在空闲时启用。仅在使用托管版时生效，手动检查只查询版本。
- 优先从 GitHub Releases 查询最新稳定版。GitHub 接口不可用时改查官方 npm。优先下载官方 GitHub Releases 中当前架构的单文件压缩包并校验 SHA-256。下载源不可用时改用同版本的官方 npm 平台包并校验 SHA-512，校验失败立即停止。页面按系统和架构显示 GitHub 单文件压缩包或备用 npm 平台包的下载链接。安装只提取后端可执行文件，并校验架构、实际版本和隔离启动协议。
- 更新检查和下载沿用服务进程的自动代理配置：Linux 使用 `HTTPS_PROXY`、`HTTP_PROXY`、`ALL_PROXY` 和 `NO_PROXY` 环境变量；没有代理时直连，代理失败不回退直连。账户自定义代理只属于该账户，不影响下载。
- 托管版本保存在账户数据目录的同级 `native-codex/versions/` 中，当前选择仍保存在 `.cache/launch-config.json`。更新失败不会覆盖当前版本；下载过程可取消。
- 更新源版本较低时升级按钮停用。托管程序缺失或摘要不符时，在已安装版本中点击「修复」可重新下载同一版本。请先停止使用该版本的账户实例，并等原生账户空闲。需要有效的版本记录，修复不会修改当前选择和回退记录。
- 点击上一版的“启用”即可重新校验并回退。自动升级会跳过刚退掉的版本，仍可手动切回。手动启用、升级或回退会在校验通过后中断原生请求、待处理的工具回调和进行中的登录。旧实例全部退出后才启用所选版本。自动升级只等原生账户的请求、登录、维护和工具回调结束，再停止旧实例并切换。API Key 直连请求不影响升级。等待期间可点击“取消操作”，再手动启用已下载的版本。
- 切换成功后只保留当前版和上一次实际启用的托管版本，更早的版本自动清理。仍被进程使用的版本等到空闲后再清理。升级失败或取消时不清理原有版本。仍可手动删除未启用且未被进程使用的版本。

已有二进制时选择「独立模式」，填写服务器上的 Codex 绝对路径即可校验并直接使用，不会触发下载安装。也可手动下载。GitHub 的 `.zst` 文件解压后就是可执行文件，需授予执行权限。npm 的 `.tgz` 包解压后使用 `vendor/<架构>/bin/codex`（部分版本为 `codex/codex`）。命令行配置在运行目录中、以服务运行用户执行：

```sh
./codex-relay prepare --codex-path /绝对路径/codex
./start-linux.sh --require-admin-token
```

校验只运行版本查询和隔离初始化，不登录或调用模型。独立模式下手动更新 Codex 文件后重新校验路径。

添加独立账户后优先使用设备码登录，在自己的电脑打开验证网址完成授权；也可导入自己的有效凭据。浏览器 OAuth 回调在服务器的 `127.0.0.1:1455`，远程浏览器登录需另外转发本机 1455 到服务器 1455，或使用管理台已有的回调提交功能。本机配置账户读取服务运行用户的 Codex 配置；systemd 模板的 HOME 为 `/opt/codex-relay`。

## 按账户启用 B 方案

独立 OAuth 账户无需安装 Codex 即可使用 B 方案。新建时在 **账户管理 → 添加账户 → 登录其他 ChatGPT 账户** 选择 **仅创建，稍后登录**。在 **系统设置 → 上游传输** 打开 **启用 B 方案（实验）**，勾选账户并点击 **保存更改**。回到账户详情登录或导入凭据，再启用账户。仅有 Access Token 的凭据需手动更新。

已有独立账户切换前请先完成或取消登录，结束待答的原生工具调用。保存后对新请求生效，无需重启或重新登录。客户端地址、分组和调度规则不变。B 支持客户端工具、按需回传视频片段、搜索、生图、图片编辑和远程压缩。遇到自定义 MCP 服务器、原生工具回调或其他不支持的请求时，B 直接报错，不会转交 A。

B 还提供实验性的原视频上传、Sound 和 Live 接口，需客户端显式调用，普通视频输入不会自动上传原文件。使用前请核对 Key 的分组、模型权限与上游费用。临时文件、任务和通话的云端绑定保存在内存中一小时，停服前请取回结果并挂断通话。详见源码中的 `experiments/official-transport/MEDIA.md`。

便携版的 `/v1/files` 可上传 PDF、DOCX 和 XLSX，用 `input_file` 引用提取的文字。转换在账户选路前完成，A 和 B 均可使用。单文件最多 16 MiB，提取文本最多 2 MiB，扫描件请先转图片。

B 方案的上游协议和 UA 设置仅适用于独立 Codex OAuth 账户。自动 UA 每 24 小时检查一次桌面版本，失败保留缓存，也可直接填写完整 UA。B 从配置的 UA 开头提取客户端名称，用于 HTTP 和 WebSocket 的 `originator` 请求头与正文元数据。管理台会预览识别结果。无法识别时会显示警告，仍可保存。B 会按原值发送 UA，省略该字段。保存只影响后续请求。取消勾选可单独切回，关闭总开关并保存可全部切回并保留选择。

B 方案支持桌面客户端随消息声明的命名空间工具。它不会直接转发下游的设备、窗口和会话标识字段。B 为每个独立账户保存自己的安装标识，升级时保留 `data/` 即可沿用。线程和上下文窗口映射仅保存在内存中，重启后重新建立。

**消息正文不会自动脱敏**，包括客户端加入的工作目录、开发者指令、工具参数和结果。涉及敏感项目时，请先在客户端检查共享的上下文。

SIWC 套餐账户仅限个人自托管，需关闭公网访问和额外监听器。完成授权后可在上游传输中勾选该账户。SIWC 固定通过公共 API 使用 HTTP/SSE，不使用桌面 UA，也不支持独立搜索、生图和云端媒体。

B 核心随便携包更新，自动 UA 和原生 Codex 更新都不会更换它。升级前停止服务，备份并保留 `data/`、`.cache/` 和本地配置，同时更新程序与 `web/`。账户选择和 UA 缓存在 `data/accounts/` 中。无需另外编译或下载插件。

## systemd 后台服务

发行包包含 `codex-relay.service`。以下命令用于首次安装到空的 `/opt/codex-relay`，需管理员权限；先结束前台验证实例。已有部署升级时先备份 `data/`、`.cache/` 和配置文件，停止服务后仅替换程序与前端文件，不覆盖运行数据。

```sh
# 在解压后的发行包目录中执行。
sudo useradd --system --user-group --home-dir /opt/codex-relay --shell /sbin/nologin codex-relay
sudo install -d -o codex-relay -g codex-relay /opt/codex-relay
sudo cp -a codex-relay start-linux.sh relay.config.json web codex-relay.service /opt/codex-relay/
sudo chown -R codex-relay:codex-relay /opt/codex-relay
sudo install -m 644 codex-relay.service /etc/systemd/system/codex-relay.service
sudo systemctl daemon-reload
sudo systemctl enable --now codex-relay
sudo journalctl -u codex-relay -n 30 --no-pager
```

用户已存在时跳过 `useradd`。模板自动重启异常退出的服务，手动停止不会重启。模板设置 `BRIDGE_SYSTEMD_RESTART=1`，管理台确认重启后由 systemd 在主进程清理成功并以状态码 75 退出后按 `ExecStart` 重新启动。清理失败或清理耗时超过 60 秒时返回 76，模板禁止自动重启。已有部署请同步更新服务文件并执行 `sudo systemctl daemon-reload` 和 `sudo systemctl restart codex-relay`。服务日志在 journal，管理令牌每次启动重新生成，从 journal 找到本次启动的“管理登录链接文件”路径，再用 sudo cat 读取该文件。文件位于 data 目录，权限为 0600，正常退出时删除。请勿分享文件内容。`systemctl stop codex-relay` 先向主进程发送 SIGTERM，等待请求和原生进程清理；超过 90 秒由 systemd 回收剩余进程。

原生账户仍可从浏览器配置；命令行配置需在 `/opt/codex-relay` 执行 `sudo -u codex-relay env HOME=/opt/codex-relay ./codex-relay prepare --codex-path /绝对路径/codex`。程序及父目录应允许该用户读取和执行。

如需 HTTP 代理，可由管理员创建权限为 0600 的 `/etc/codex-relay.env`，填写 `HTTPS_PROXY`、`HTTP_PROXY` 和 `NO_PROXY=127.0.0.1,localhost` 后重启服务，也可使用管理台账户代理设置。独立 API 监听可通过 systemd override 清空原 `ExecStart=` 后重新指定启动命令，加入 `--network-config /opt/codex-relay/data/network.json`。

## 源码构建和检查

需要 Node.js 24、项目指定的 pnpm、稳定 Rust、Git、CMake 和 C/C++ 编译工具链。构建 release 还需要 curl、tar、Perl 和 Make。Alibaba Cloud Linux 4 可用 `sudo dnf install -y gcc gcc-c++ make` 准备 C 工具链，再安装 Node.js 24、Rust 和 pnpm。普通源码构建使用本机 GNU target，无需 musl：

```sh
pnpm install --frozen-lockfile
pnpm build:release
sh scripts/Start-Relay.sh --require-admin-token
```

构建必须经过内存检查入口，小内存机器限制为单任务。也可在其他机器构建静态发行包后上传，无需在业务服务器编译。

发行包在原生 Linux x64 / ARM64 构建机生成，另需 Python 3.12 或以上版本。Windows 上可使用同架构的 Linux 虚拟机或 WSL，也可直接下载 GitHub Actions 的对应 Linux 包；Windows 的 `.cmd` 打包入口生成 Windows 包。

Ubuntu 构建机安装 `musl-tools`，准备 Node.js 24、pnpm 和稳定 Rust，然后在仓库根目录运行：

```sh
# x64 示例；ARM64 将 target 改为 aarch64-unknown-linux-musl。
sudo apt-get install -y musl-tools
rustup target add x86_64-unknown-linux-musl
pnpm install --frozen-lockfile
export CC=musl-gcc
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc
sh ./打包便携版.sh
```

ARM64 设置 `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc`。入口按本机架构打包，不能在 x64 上直接生成 ARM64 包。还可运行 `pnpm package:linux`，两者均转发参数至 `scripts/package_linux.py`；例如 `sh ./打包便携版.sh --skip-build` 复用已完成的前端及对应 musl release 构建，`--help` 查看参数。

打包器依次构建前端、通过内存检查入口构建 Rust release、检查静态 ELF 并执行解压启动验证；仅验证通过后才在 `dist/` 生成 `CodexRelay-版本-linux-x64或arm64-时间.zip`。包中包含程序、前端、`start-linux.sh`、systemd 模板、默认配置和使用说明，不包含运行数据或登录凭据。解压验证覆盖含空格路径、无 Node 环境启动、管理鉴权、页面资源、重复实例拒绝、SIGTERM 和同目录重启。

定向检查：

```sh
pnpm check:quick:rust
python3 scripts/test_linux_package.py
node scripts/cargo-with-memory.mjs test --locked --test linux_platform --test admin --test network --test api_key_upstreams
node scripts/cargo-with-memory.mjs test --locked --lib installation::
node scripts/cargo-with-memory.mjs test --locked --lib process_tree::
```

原生初始化可单独验证：设置 `BRIDGE_NATIVE_BINARY=/绝对路径/codex` 后运行 `node scripts/cargo-with-memory.mjs test --locked --lib standalone_binary_initializes_without_desktop -- --ignored`。默认回归和发行包冒烟不等于真实 OAuth 登录、模型请求或容量验证。
