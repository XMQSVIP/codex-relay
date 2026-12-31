# 开发检查

当前服务与管理台共用根目录的检查入口。环境准备见 [Windows 开发](WINDOWS-DEVELOPMENT.md)、[macOS 开发](MACOS-DEVELOPMENT.md) 和 [Linux 服务器](LINUX-SERVER.md)；维护边界见 [后端架构](ARCHITECTURE.md)。

## 从源码运行

需要 Rust 工具链（Windows 使用 MSVC）、Node.js 24 和 pnpm 10.30.3。所有构建均包含[可选上游传输](../experiments/official-transport/README.md)，需要 Git、CMake 和下载依赖的权限。[升级官方传输依赖](../experiments/official-transport/README.md#升级官方依赖)可运行 `pnpm upgrade:codex`，另需 curl。原生账户需要官方 Codex，可使用桌面附带版本或独立可执行文件。在项目根目录逐条执行，确认每条命令成功后再继续：

```sh
pnpm install --frozen-lockfile
pnpm build:release
# 仅 Windows/macOS 自动模式：可选执行 pnpm run prepare:desktop 提前检测安装，无需启动桌面
# Linux 可在启动后选择托管安装或独立模式。API Key 直连可跳过
pnpm start
```

`pnpm start` 使用 release 构建；调试运行可使用 `pnpm start:debug`。制作便携包可使用根目录的 `打包便携版.cmd`（Windows）、`打包便携版.command`（macOS）或 `sh ./打包便携版.sh`（Linux，也可运行 `pnpm package:linux`）。环境准备和检查命令见 [Windows 开发说明](WINDOWS-DEVELOPMENT.md)、[macOS 开发说明](MACOS-DEVELOPMENT.md) 与 [Linux 服务器部署](LINUX-SERVER.md)。

## 本地入口

需要 Node.js 24、项目指定的 pnpm、Rust 工具链及 `rustfmt`、`clippy` 组件。先运行 `pnpm install --frozen-lockfile`。浏览器测试默认使用本机 Chrome；未安装时可在安装 Chrome 后重试。默认检查不需要官方 Codex、真实登录或模型请求。

macOS 上若 Rolldown 报 `ERR_DLOPEN_FAILED`，并提示 `different Team IDs`，检查 `node -p 'process.execPath'` 是否指向桌面应用内置的 Node。这表示当前 Node 无法加载该原生模块；将可正常加载原生模块的 Node.js 24 的 `bin` 目录放到当前命令的 `PATH` 首位，再运行 pnpm，确保 Vite 等子进程也使用同一运行时。无需删除锁文件、重装全部依赖或修改系统安全设置。

| 命令 | 检查内容 |
| --- | --- |
| `pnpm check:quick:rust` | 后端日常入口：内存策略测试与 Rust 格式；不编译 Rust、不运行业务回归 |
| `pnpm check:quick:web` | 前端日常入口：浏览器并发策略测试、前端格式和源码/测试类型；不启动浏览器 |
| `pnpm check:quick` | 依次执行上述两个快速入口，适合前后端同时修改 |
| `pnpm check` | 完整检查入口，依次运行后端、真实接口契约和前端完整检查，任一步失败即退出；不作为日常收尾的默认命令 |
| `pnpm quality:review` | [八维质量审查](QUALITY-REVIEW.md)，独立收集三套完整检查与六项本地合成测量的日志，核对关键用例并生成 JSON 报告 |
| `pnpm check:rust` | 内存检查入口的 Node 测试、`cargo fmt --check`、所有 target 的严格 Clippy、默认 Rust 单元/集成/文档测试及 `pnpm check:guard` |
| `pnpm check:guard` | 单独启用 `guard-diagnostics`，运行定向 Clippy、过滤、流式传输及受控推理回归 |
| `pnpm test:contracts` | 在隔离数据目录中通过真实 Rust 管理路由生成响应，按前端契约校验 |
| `pnpm check:web` | 已纳入文件的格式、前端源码和测试的 TypeScript 检查、Vite 生产构建、完整 Playwright 测试 |
| `pnpm format:web` / `pnpm check:format:web` | 格式化或只检查[前端源码、样式、契约和指定测试](#前端格式与接口契约) |
| `pnpm typecheck` | 仅检查前端源码和测试类型 |
| `pnpm test:web account-login.spec.ts` | 仅运行指定浏览器测试文件 |

Rust 构建、Clippy 和测试通过 `node scripts/cargo-with-memory.mjs <cargo 参数>` 运行。Clippy 和 Rust 测试使用 `--locked`。`pnpm check:memory` 可单独查看可用内存和并发决策。

默认可用内存低于 3 GiB 或检测失败时使用一个构建任务，3–6 GiB 最多两个，高于 6 GiB 沿用原并发设置。限制生效时还会取 CPU 数和用户指定的更低并发值，命令行优先于 `CARGO_BUILD_JOBS`。Windows 同时检查物理内存和虚拟内存余量。`BRIDGE_BUILD_MIN_FREE_GIB` 可调整双任务起点，超过该值的两倍后不再限制。构建并发限制不改变测试二进制内部的线程数。

macOS 构建检查使用 Node.js 的 `process.availableMemory()`，包含空闲、非活跃和可清理内存（见 [libuv 的 macOS 实现](https://github.com/libuv/libuv/blob/v1.52.1/src/unix/darwin.c)），并取系统报告的进程内存上限作为约束。不再用仅包含完全空闲页的 `os.freemem()` 压低结果；检测异常仍按单任务处理。

## 日常检查与构建复用

日常开发以本次任务实际改动为范围，运行对应快速入口和相关回归；工作区其他任务遗留的修改不自动纳入。快速检查不代替业务回归：

- 纯文档：检查内容、链接及差异即可。
- 单个页面或样式：`pnpm check:quick:web`，加对应 `pnpm test:web <文件.spec.ts>`；公共样式、导航或全局交互影响无法隔离时升级为 `pnpm check:web`，不运行 Rust 全量。
- 后端局部或跨模块改动：`pnpm check:quick:rust`，加对应 Rust 集成测试及库测试筛选，参见 AGENTS.md 的模块表。多个集成目标合并为一次 Cargo 调用，避免编译无关测试二进制；不运行浏览器全量。
- 调度、鉴权、共享进程：按改动行为覆盖完成、取消、超时、权限变化、资源释放和竞争路径；跨模块本身不触发全量。后端影响确实无法隔离时升级为 `pnpm check:rust`。
- 管理 API 字段：两侧快速检查及相关回归之外必须运行 `pnpm test:contracts`，同时验证对应前端调用方；不因此自动运行全部浏览器用例。
- 检查脚本、命令或文档：验证受影响的脚本/入口、命令有效性及文档链接，不为这些改动重跑全部业务测试。依赖、工具链或构建配置变更按受影响的一侧升级；两侧均受影响且无法隔离时运行完整检查。
- 发布前、用户明确要求全量验证或无法隔离影响的全栈基础设施变更：运行 `pnpm check`。扩大范围前说明具体原因。CI 继续执行完整检查，不降低持续集成覆盖。

按改动目标运行 Clippy，例如 `node scripts/cargo-with-memory.mjs clippy --locked --lib --test queue -- -D warnings`。性能优化还需运行对应基准。

用相同的 1、16、64 MiB 输入分别测量纯直连和混合分组的请求准备耗时。两条路径都校验排队字节数，混合分组保留原生续聊预解析。单独启动测试进程便于用系统工具记录各自峰值内存。批量操作基准比较 32 个账户、66 次版本读取的耗时，排除配置写入和进程启动。

```sh
node scripts/cargo-with-memory.mjs test --locked --lib upstream::dispatch::tests::measure_direct_preview -- --ignored --exact --nocapture
node scripts/cargo-with-memory.mjs test --locked --lib upstream::dispatch::tests::measure_mixed_preview -- --ignored --exact --nocapture
node scripts/cargo-with-memory.mjs test --locked --lib operations::batch::tests::measure_batch_revision_reads -- --ignored --exact --nocapture
```

分别运行以下用例可用系统工具对比单路和四路并发各发送 10 张合成 PNG 的峰值内存。上游在全部请求同时到达后才回复，单进程同时包含测试客户端、中转、保留请求正文的模拟上游，不涉及原生解码和真实推理。

```sh
node scripts/cargo-with-memory.mjs test --locked --test api_key_upstreams delivery::measure_one_ten_image_turn -- --ignored --exact --nocapture
node scripts/cargo-with-memory.mjs test --locked --test api_key_upstreams delivery::measure_four_ten_image_turns -- --ignored --exact --nocapture
```

默认 `dev` 和继承它的 `test` 构建只生成本项目的行号调试信息，依赖不生成完整调试信息；保留调试断言与溢出检查。这样减少 Windows PDB 和链接成本，不改变 release 配置。需要完整断点与变量调试时运行：

```sh
node scripts/cargo-with-memory.mjs test --locked --profile debugging --test queue
node scripts/cargo-with-memory.mjs run --locked --profile debugging -- serve
```

保持工具链、编译参数及默认 `target/` 稳定，复用增量产物。不要为每次检查创建新构建目录或清空缓存。`debugging` 使用独立 profile 目录。评估构建性能时分别测量首次构建、无修改重跑和修改后的构建，不将首次编译时间当作稳定耗时。

同一 `target/` 上的 Cargo 构建通过文件锁串行执行。看到 `Blocking waiting for file lock on build directory` 时，先检查是否已有构建；不要为了加速再启动重复检查，也不要终止其他任务的进程。多个开发任务协调共用构建结果，避免在不同参数间反复切换。

浏览器并发按物理/进程可用内存的较小值选择：低于 3 GiB 或检测失败为 1，3–6 GiB 为 2，大于 6 GiB 最多 4，同时不超过可用 CPU 数。`BRIDGE_TEST_WORKERS=1` 可进一步降低并发，不能突破资源上限；Playwright 自身的 `--workers` 命令行参数会覆盖配置，仅用于明确的手动诊断。启动时输出实际并发。独立端口、模拟 API、失败 trace 和截图策略保持不变。

完整 Rust 回归使用 `--no-fail-fast`，一个集成测试目标失败后仍检查其余目标，最终统一以非零状态退出，便于一次查看全部失败。测试依赖特定设置时要显式配置，不依赖可变的产品默认值。

## 按模块选择回归

`crates/relay/tests/` 下的集成测试按 Cargo 目标运行。`api_key_upstreams.rs` 和 `admin_access.rs` 保留共享测试环境，同名子目录按场景组织用例。修改公共辅助方法时运行整个目标。仅改一个场景时，可用模块名或函数名筛选，使用 `--exact` 时需带上模块名。

| 修改范围 | 建议筛选 |
| --- | --- |
| API Key 直连 | `--test api_key_upstreams`，场景包括 `accounts`、`history`、`http`、`model_mapping`、`search`、`service_tier`、`streaming`、`websocket` |
| 管理入口与访问控制 | `--test admin_access`，场景包括 `network_access`、`sessions`、`user_agent` |
| 账户与分组配置 | `--lib operations::settings::`，按需加跑 `--test account_groups --test account_management --test operations` |
| 密钥主备分组 | `--test api_keys --test account_groups --test key_transfer_retention`，直连续聊绑定见 `--test api_key_upstreams ordered_key_uses_fallback`。管理台用 `pnpm test:web group-management.spec.ts key-models.spec.ts key-transfer-retention.spec.ts` |
| 模型降智检测 | `--lib model_trace`、`--test api_key_upstreams --test model_trace_worker model_trace` 和 `pnpm test:web model-trace.spec.ts` |
| Responses 事件与工具 | `--lib -- responses::events:: responses::tool_catalog::`，按传输选择 `--test responses_api --test responses_tools --test responses_websocket` |

验证 [ModelTrace 在线更新](ACCOUNT-MANAGEMENT.md#modeltrace-更新)时，`node scripts/cargo-with-memory.mjs test --locked --lib live_model_trace_check -- --ignored --nocapture` 会实际访问 GitHub。其余示例按需选用。

```sh
node scripts/cargo-with-memory.mjs test --locked --test api_key_upstreams websocket::
node scripts/cargo-with-memory.mjs test --locked --test admin_access user_agent::
node scripts/cargo-with-memory.mjs test --locked --test queue --test queue_control
node scripts/cargo-with-memory.mjs test --locked --lib profiles::
pnpm test:web account-activation.spec.ts account-login.spec.ts
```

安装了原生 app-server 时，可运行 `python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --default-model-change-only`。它使用隔离的本机配置与本地模拟上游，验证默认模型变化后的预热、显式模型及推理强度、刷新路由默认模型后的加密历史续聊、待答工具线程在启动实例及账户、接入检查时立即返回 `BUSY` 且仍能续接，以及上游地址变化时在派发前拒绝请求；不使用真实凭据或发送真实模型请求。

## 前端格式与接口契约

格式规则见 [Prettier 配置](../.prettierrc.json)。`pnpm format:web` 写入格式，`pnpm check:format:web` 只检查。两条命令都递归覆盖 `web/src/` 和 `web/contracts/`，新增页面、组件、样式和契约无需逐个登记。测试侧包含 `web/tests/` 下的 `api-contract.spec.ts`、`account-transfer.spec.ts`、`statistics-loading.spec.ts` 和 `scripts/test-admin-contracts.mjs`。扩展测试范围时同步修改 [package.json](../package.json) 中的两条命令。纯格式整理与行为变更分开进行。

前端测试启动独立 Vite 服务，默认端口为 5174，通过模拟 `/api` 响应验证界面交互，不连接现有中转站。端口占用时会直接失败，可设置 `BRIDGE_TEST_WEB_PORT` 为其他有效端口；不会自动接管或复用已有服务。失败截图和 trace 保存在 `.cache/ui-tests/`。

修改管理 API 时，同步更新前端类型与模拟响应，并运行对应 Rust 接口测试。账户、额度、请求记录和统计相关类型统一从 `web/contracts/admin.ts` 推导，`web/src/api.ts` 保留导出入口；契约验证器只用于测试，不进入管理台的运行时请求路径。

`pnpm test:contracts` 通过 `admin_contracts` Rust 集成测试调用真实管理路由，覆盖独立/本机/API Key 账户、未知/不支持/正常/阻断/读取失败额度，以及仅含分页和计数的请求记录响应、空统计、未知/零/已知用量、模型排行与趋势缓存字段、账户亲和时间设置、账户备份导出与重复账户导入结果。临时响应仅包含隔离测试数据，检查后清理。浏览器的 `api-contract.spec.ts` 用相同契约检查 `mockConsole` 的响应，并验证字段缺失、无效状态和数字字符串会被拒绝。允许额外响应字段，已声明字段仍按必填、可空和类型要求检查。

## 持续集成

`.github/workflows/checks.yml` 在 PR、推送到 `main` 和手动触发时执行：

- Windows、macOS 和 Linux x64 / ARM64 分别运行 `pnpm check:rust` 和 `pnpm test:contracts`，覆盖平台分支及真实管理响应。
- 同一四平台矩阵先运行 `python scripts/check_versions.py`，核对 Rust 清单、锁文件和发布标签，防止两份 `package.json` 重复声明项目版本。版本变更步骤见[版本管理](AUTOMATED-PACKAGES.md#版本管理)。CI 同时检查源码归档、便携包内容及平台清理规则。
- Linux 同时运行 `python3 scripts/test_linux_package.py`，检查静态 ELF、发行文件范围和校验清单。
- Ubuntu 安装与锁定 Playwright 版本配套的 Chromium 及系统依赖，再运行 `pnpm check:web`。`CI` 环境下禁止提交 `test.only`。
- 浏览器检查失败时上传 `.cache/ui-tests/`，保留截图、trace 等证据 7 天。

CI 与本地复用相同的检查命令。开发检查与便携包构建均通过内存检查入口选择 Rust 构建并发，不在工作流中固定单任务。便携包由独立的 [自动打包工作流](AUTOMATED-PACKAGES.md) 构建与验证；开发检查工作流本身不设置 GitHub 分支保护，也不阻止另一个工作流上传产物。`main` 自动创建版本标签及 Release 时，发布任务必须确认同一提交的开发检查通过，再复用该提交的四平台构建产物。

开发检查和便携包工作流缓存 pnpm 下载仓库及 Rust 依赖构建产物。Rust 缓存按平台、工具链、锁文件、Cargo 配置和编译环境隔离，检查与 release 打包使用不同 key；Windows 静态 CRT 参数在缓存恢复前已设置。仅 main 保存缓存，PR 可读取缓存。默认不缓存项目自身的可执行文件和运行数据；首次运行或工具链/依赖变化仍需构建。缓存命中不会跳过测试。

## 验证边界

HTTP 入口的编码检查同时覆盖 Responses、压缩、独立搜索及图片 JSON/multipart 路径：拒绝重复、多层和非 ASCII 的 `Content-Encoding`，图片入口继续按自身能力限制压缩正文。SSE 分帧同时覆盖直接上游观察和严格文本过滤，验证 LF、CR、CRLF、混合换行、首部 UTF-8 BOM、任意字节分片及未结束事件；严格过滤仍检查事件内容、大小限制和 EOF 后的完成交付。可按范围运行：

```sh
node scripts/cargo-with-memory.mjs test --locked --lib request_encoding
node scripts/cargo-with-memory.mjs test --locked --lib sse::
node scripts/cargo-with-memory.mjs test --locked --lib upstream::
node scripts/cargo-with-memory.mjs test --locked --lib profiles::compaction::
node scripts/cargo-with-memory.mjs test --locked --test api_key_upstreams --test client_api --test images --test responses_api --test responses_websocket --test account_test_chat
```

**Guard 诊断**

日常服务和便携版不带 Guard。默认构建下，`node scripts/cargo-with-memory.mjs test --locked --test admin` 覆盖禁用的诊断入口，`node scripts/cargo-with-memory.mjs test --locked --lib -- debug_capture:: operations::debug_content::` 验证请求原文调试。

- `pnpm check:guard` 无需安装 Codex。单独运行集成测试时使用 `node scripts/cargo-with-memory.mjs test --locked --features guard-diagnostics --test guard --test client_tools --test streaming --test inference`。
- 已检测到本机 Codex 后，`pnpm probe:guard`、`pnpm probe:provider` 和 `pnpm probe:stream` 按需编译该特性，使用本机模拟上游。管理接口 `POST /api/jobs` 的 `guard`、`provider`、`stream` 任务也需要启用该特性的服务。
- `pnpm start:shared --verify-lan` 在桌面连接后向配置的真实局域网上游发起文本和中断验证，可能消耗用量。Windows 源码目录也可用 `scripts/Start-DesktopWithRelay.ps1 -VerifyLan`。直接运行时使用 `node scripts/cargo-with-memory.mjs run --locked --features guard-diagnostics -- launch --verify-lan`。

默认 Rust 检查不会运行标为 ignored 的原生安装、登录和容量测试。改动涉及原生协议、进程生命周期或容量时，按 [Windows 开发](WINDOWS-DEVELOPMENT.md)、[macOS 验证](MACOS-DEVELOPMENT.md#验证命令)、[Linux 原生初始化](LINUX-SERVER.md#源码构建和检查) 的环境要求补充相应测试，并在交付中列明实际执行结果。

原生账户亲和、逻辑身份隔离和逐轮参数变更可按范围运行以下回归；先通过内存入口构建待验收二进制，再运行需要安装版 app-server 的脚本。脚本使用隔离账户与本地合成上游，不调用真实模型，但不属于 `pnpm check` 的默认执行范围：

```sh
node scripts/cargo-with-memory.mjs test --locked --lib operations::scheduler::
node scripts/cargo-with-memory.mjs test --locked --lib responses::
node scripts/cargo-with-memory.mjs test --locked --lib native_cache::
node scripts/cargo-with-memory.mjs test --locked --lib profiles::resources::
node scripts/cargo-with-memory.mjs test --locked --lib rpc::reclamation::
pnpm test:web native-affinity.spec.ts statistics-usage.spec.ts usage-diagnostics.spec.ts
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --affinity-only
# 约 130 秒，需要支持函数开始诊断记录的本机 Codex。验证持续生成不完整参数、正常长推理和并发释放。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --tool-stall-only
# 约 30 秒，需 Node、项目依赖和支持 WebSocket 跟踪的本机 Codex。隔离验证工具续接、分片、参数结束和静默。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --tool-ws-progress-only
# 合成 ChatGPT 登录和本机配置，需 Node 和项目依赖。两个 Key 分别通过 HTTP 和 WebSocket 请求。
# 检查共享进程及重启后安装标识稳定、会话独立、客户端设备标识和自定义标签未进入上游请求头和请求体。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --device-metadata-only
python scripts/test_native_cache_audit.py --binary target/debug/codex-relay.exe
# 官方客户端和模型侧请求体对照，包含 Astra 媒体用例
python scripts/test_native_cache_audit.py --binary target/debug/codex-relay.exe --compare-requests
# 需要原生目录提供 GPT-6.3 Astra。模拟上游报告 335128 个输入 Token，触发一次客户端自动压缩。
# 比较原生生成与 HTTP 压缩的顶层字段顺序、模型选项和历史前缀，覆盖多段回复、推理和工具参数，同时检查缓存键、会话和摘要续聊。
# 默认在下一轮开始前压缩。mid_turn 在工具回调期间压缩。模拟用量不能衡量真实命中率。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case custom --desktop-auto-compact
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case function --desktop-auto-compact
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case custom --desktop-auto-compact mid_turn
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case function --desktop-auto-compact mid_turn
# 从 high 切换到 xhigh 后连续压缩两次。live 保持首个线程，rebuild 切换本地测试密钥强制重建。
# 两种情况均比较两个窗口的生成与压缩请求，并检查第二次压缩从 xhigh 开始。也可以换用 function 工具。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case custom --desktop-auto-compact mid_turn --desktop-compact-effort live
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case custom --desktop-auto-compact mid_turn --desktop-compact-effort rebuild
# 注入长历史，回传带图工具结果后断开 SSE，续聊并触发自动压缩。比对模拟上游收到的完整前缀和缓存键。
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case custom --desktop-auto-compact mid_turn --desktop-compact-interrupt
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --compaction-only
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --compaction-only --compaction-position after
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --turn-settings-only
python scripts/probe_native_history_capabilities.py
python scripts/probe_native_live_settings.py
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --explicit-compact-only
# 十轮纯文本，检查模型侧工具目录、环境、逐轮历史、请求次数及用量
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case long_text
# 在隔离实例检查 Astra 映射到 Sol 时的能力目录、密钥授权及音频拦截，取消映射后复验原音频
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --mapped-media-only
# 需要当前安装的 GPT-6.3 Astra 声明 audio，验证本地录音、视频工具画面和音轨、回调与后续两轮历史，并检查模型侧只有一份工具目录和环境上下文
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case media
# 原生 video_read 的 HTTP、SSE 与 WebSocket 往返，验证元数据、片段、错误恢复和上游传输
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --video-read-only
# 检查临时附件归属、追加媒体、动态工具、会话内分支、队列、目标与审查
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --native-session-only
# 仅在当前安装的模型目录提供 GPT-6.3 Astra 和 persistent 时执行
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --desktop-cache-only --desktop-case persistent
python scripts/test_account_concurrency.py --binary target/debug/codex-relay.exe --thread-reclamation-only
python scripts/probe_native_memory_compaction.py
# 在临时 CODEX_HOME 中检查原生压缩事件及 Hook 能否导出加密条目
python scripts/probe_native_memory_compaction.py --hooks-only
# 原版 app-server 的压缩输出与并发隔离检查，需安装 Node 项目依赖
node scripts/probe_native_compaction_output.mjs
```

[压缩输出探测](NATIVE-CACHE-CAPABILITIES.md#仅观察压缩输出的限制)从 `BRIDGE_NATIVE_TEST_CACHE` 指定的目录读取 `launch-config.json`，默认使用仓库的 `.cache`。脚本只在临时测试进程中设置 TRACE，无需给中转站或桌面客户端开启日志。输出按传输方式列出普通回答经过 stderr 的行数 `ordinaryLines`、其中发生在压缩期间的行数 `ordinaryInWindow` 和压缩条目配对结果 `matched`。同一回答可能出现在多行。WebSocket 预热单独计数。

管理台可用 `pnpm test:web account-test-chat.spec.ts key-usage.spec.ts` 检查附件、历史和音频选型。设置 `BRIDGE_TEST_VIDEO` 为本地带音轨的短 H.264 MP4 路径可运行浏览器视频转换用例，测试使用模拟 API。

macOS/Linux 将 `--binary` 改为实际二进制路径，例如 `target/debug/codex-relay`。矩阵脚本可通过 `--cases` 筛选文本、工具、推理内容、参数恢复和逻辑身份用例；`--thread-reclamation-only` 调用 `scripts/test_native_thread_reclamation.py` 辅助模块，验证线程及增量字节预算、热点保留和目录轮换，辅助模块不单独运行。线程关闭确认与分页异常由 `rpc::reclamation::` 库测试覆盖。场景边界详见 [Responses 原生验收](RESPONSES.md#原生传输与兼容范围)。列出脚本或浏览器测试清单不代表已执行验收。

客户端新会话回归使用 `python3 scripts/test_account_concurrency.py --binary target/release/codex-relay --client-startup-only`。需要已安装的官方 app-server、安装记录、Node 和项目依赖。测试使用管理台生成的 TOML 和本地模拟服务，在空登录目录、有合成登录的目录下分别比较 HTTP 与 WebSocket 启用加速前后的署名设置查询次数，并检查没有创建或改写登录文件、没有重放模型请求。输出的耗时仅供本机比较。

工具目录重发可用矩阵脚本的 `--cases repeated_catalog repeated_tool_catalog` 单独检查。它核对多轮对话与工具续接时模型收到的目录份数、线程复用和结果顺序。

百并发验收运行 `python3 scripts/test_account_concurrency.py --binary target/release/codex-relay --capacity`。使用 10 个隔离的合成账户和本地模拟上游，全部 100 个请求同时在途后再放行响应。检查每个请求仅到达一次、逐条回答对应、每账户占用及结束后的活动数和排队数。结果中的 `total_including_barrier_ms` 包含等待全部请求就绪的时间，`delivery_after_release_ms` 从统一放行开始计时，两者都不能作为真实模型首响。

原生元数据回归检查 SDK 调用方能收到自己的 `metadata`，同时模拟上游收不到自定义身份字段。原生固定提示回归通过本机 app-server 和模拟上游捕获两轮独立的 JSON 请求，核对顶层 `instructions` 在初始 developer 上下文只出现一次、当前快照在后、原生线程独立。供应商实际缓存命中需看真实用量。安装 [SDK 测试依赖](RESPONSES-COMPATIBILITY.md) 后，可在 macOS/Linux 运行：

```sh
node scripts/cargo-with-memory.mjs build --locked --bin codex-relay
python scripts/test_responses_sdk.py --model-host 127.0.0.1 --relay-binary target/debug/codex-relay --codex-path "$(command -v codex)" --metadata-only
python scripts/test_responses_sdk.py --model-host 127.0.0.1 --relay-binary target/debug/codex-relay --codex-path "$(command -v codex)" --instructions-only
```

原生追加输入回归使用同一份 app-server 和本地模拟上游，核对显式 `response.steer` 后的输入顺序、请求次数、线程与缓存键，并检查桌面端 SSE 和 WebSocket 取消再提交时的历史隔离与占额释放。设置 `BRIDGE_NATIVE_CACHE_REUSE=0` 可对照关闭优化的行为。

```sh
python scripts/test_responses_sdk.py --model-host 127.0.0.1 --relay-binary target/debug/codex-relay --codex-path "$(command -v codex)" --steering-only
```

`legacy/` 的历史 TypeScript 回归使用 `pnpm legacy:check`，不属于当前服务的默认检查。只有修改历史实现时才需要运行。

## 请求原文调试

在管理台「系统设置 → 环境与诊断 → 请求原文调试」开启后，新请求的正文及响应内容会随请求记录保存，在「请求详情 → 请求与响应内容」查看或复制。HTTP 保留接收的正文，SSE 保留事件流；Responses WebSocket 和原生 WebSocket 以逐行 JSON 保存消息（不保证保留原 JSON 的空白排版）。不采集 HTTP 认证请求头。记录的是客户端与中转之间的内容，不是原生进程内部的上游抓包。

每个请求的请求侧、响应侧分别最多保存 32 MiB；截断及未收完整会在详情标注，二进制内容以 Base64 展示。采集不会等响应完整后再交付流式内容，原文在响应结束或中断后分块写入当前服务连接的 SQLite 临时表，数据量大时可使用系统临时目录。请求记录主表只保存调试元数据。查看详情时再读取原文，二进制按需转为 Base64。开启前已开始的请求不补录，已完成且未保存原文的请求无法恢复。

关闭开关立即清空数据库中的请求与响应内容，保留统计记录；在途的旧采集任务失效，即使重新开启也不会写回。重启服务默认关闭调试并清除之前保存的调试原文。删除请求记录时同步删除对应的临时正文。清空属于逻辑删除，无法保证安全擦除磁盘、临时文件、SQLite WAL 或外部备份。原文可能包含对话、工具参数及附件，排查完成后关闭即可。

接口为 `GET /api/settings/debug` 和 `POST /api/settings/debug`，写入参数为 `{ "enabled": true, "revision": 0 }`（revision 使用读取返回值），复用管理接口认证。不开启调试时沿用原有的失败诊断摘要。

原生 JSON-RPC 拒绝请求时，错误提示保留失败方法（如 `thread/start`）及原生数值错误码。已识别的动态工具校验和配置加载错误显示固定的安全原因摘要；其他错误按标准 RPC 错误码提示，未知详情标记为已隐藏。原生 `message` 的变量部分和 `data` 不透传、不写入诊断记录，避免泄露凭据、路径或对话正文。原生 `-32601` 仍映射为 `RPC_METHOD_UNSUPPORTED`，其他拒绝仍为 `RPC_REMOTE`；这些诊断不会触发请求重放。请求原文调试记录的是上述对外响应，不能恢复此前被隐藏的原生错误原文。

## 安装识别与诊断界面

官方 Codex 更新后，运行 `pnpm check:native`。需要源码开发环境、项目依赖和 Python 3.11 及以上版本。默认在 Windows/macOS 检测已安装的桌面应用，无需启动桌面或准备项目缓存。Linux 请指定独立程序。默认使用 Windows 的 `python` 或 macOS/Linux 的 `python3`，可用 `PYTHON` 指定解释器路径。

```sh
pnpm check:native
pnpm check:native --codex-path /opt/codex/codex
pnpm check:native --upgrade
```

命令通过内存检查入口构建调试版，在临时目录准备所选安装、导出协议、校验合成 OAuth 和工具调用，再用管理台生成的 HTTP 与 WebSocket 配置验证启动、原生多轮续聊及命名空间回调。桌面模式额外验证安装缓存更新。输出分别报告 `getAuthStatus` 是否出现在协议中，以及合成凭据能否实际调用该方法。任何阶段失败均返回非零退出码。临时目录在结束时删除，现有服务配置及账户保持不变。测试使用本地模拟模型，不验证真实登录、云端推理或桌面 GUI。

macOS/Linux 可加 `--upgrade` 验证运行中替换和丢失程序后的恢复，包含约一分钟的后台重试等待。可与 `--codex-path` 合用。此检查独立于常规 `pnpm check`。

安装解析改动运行对应后端快速检查及 `node scripts/cargo-with-memory.mjs test --locked --lib installation::`；覆盖入口目录和脚本改名、分块布局、重复声明及扫描边界。真实安装包的只读识别是单独的 ignored 用例，设置 `BRIDGE_NATIVE_ARCHIVE` 后按 [Windows 安装识别说明](WINDOWS-DEVELOPMENT.md#解压构建和运行) 执行，不会改写安装配置或启动桌面。

Windows/macOS 已安装官方应用时，可运行 `node scripts/cargo-with-memory.mjs test --locked --lib installation::discovery::tests::installed_desktop_without_process_discovery -- --ignored --nocapture`，跳过进程查询并只读校验实际安装。运行 `node scripts/cargo-with-memory.mjs test --locked --test installation -- --ignored` 可在临时目录验证首次检测、缓存复用、路径失效和版本变化后的刷新，不改写当前服务配置。

已保存安装记录时，可运行 `node scripts/cargo-with-memory.mjs test --locked --test admin native_accounts_start_and_stop_independently -- --ignored --exact --test-threads=1`。该测试在临时目录重新校验所选安装，检查两个未登录账户能否独立启停，不覆盖服务缓存。

在 macOS 或 Linux 上准备好安装记录后，可单独运行 `python3 scripts/test_account_concurrency.py --binary target/debug/codex-relay --upgrade-only`。测试在隔离目录模拟同路径、同版本号的程序替换，要求一次本机连接检测就能刷新独立安装，检查新旧实例并存、在途请求、工具回调、模型目录更新和未声明推理等级的拒绝。随后暂时移走启动器，通过本机连接检测触发故障，恢复文件后等待后台自动重试。测试只访问本地模拟模型。定时检查与回收间隔由 `node scripts/cargo-with-memory.mjs test --locked --lib admin::native_runtime::watch::` 使用模拟时钟验证。

macOS 进程识别改动同时运行 `node scripts/cargo-with-memory.mjs test --locked --lib platform::macos::`，覆盖应用包辅助进程保留及连接归属校验。

如需单独验证 macOS 的进程识别回退路径，请先启动官方桌面，再运行 `node scripts/cargo-with-memory.mjs test --locked --lib installation::tests::running_desktop_installation_is_recognized -- --ignored --nocapture`。该用例要读取真实进程树，还会校验签名、归档和后端版本。它不会保存安装配置、登录或发送模型请求。日常自动检测安装无需启动桌面。

托管安装改动在目标平台运行 `node scripts/cargo-with-memory.mjs test --locked --lib installation::managed::tests::official_download_install_activate_and_reload -- --ignored --nocapture`。需要能访问官方发布源。该用例在临时目录下载、校验、隔离启动并启用当前平台的官方稳定版，随后模拟可执行文件丢失，重新下载同版本程序并验证修复和重新载入，不读取账户凭据或调用模型。跨平台格式样本不代替各端实机启动检查。运行 `node scripts/cargo-with-memory.mjs test --locked --lib -- installation::managed:: admin::native_runtime:: operations::activation:: operations::admission:: profiles::workers:: profiles::pool:: profiles::continuations::` 检查 GitHub 优先查询、npm 回退、持续直连流量下的自动切换、强制升级和回退、自动升级等待和取消、旧进程退出顺序、停止失败与超时、工具回调中断、直连隔离、队列恢复和旧版本清理。管理台用 `pnpm test:web managed-codex.spec.ts` 验证取消等待后手动启用已下载的版本。

诊断界面改动选择前端快速检查和 `pnpm test:web diagnostics-layout.spec.ts installation-settings.spec.ts managed-codex.spec.ts request-debug.spec.ts`，核对宽窄屏、深浅主题、保存结果、失败及运行状态、键盘操作与焦点。模拟 API 不替代真实安装包识别；纯文档不执行这些业务检查。

## 协议探测与实验

下列入口用于修改对应协议或排查特定行为时选择执行。普通功能检查不要求逐项运行；除内存模拟实验外，原生探测需要目标机器的官方安装，使用隔离目录和合成上游，不代表真实服务端接受状态或付费能力已验证。

| 范围 | 入口 | 边界 |
| --- | --- | --- |
| 内存 RPC 模拟 | `node scripts/cargo-with-memory.mjs run --locked --example desktop_protocol_lab -- --report .cache/desktop-protocol-lab.json`；自身测试使用 `test --locked --example desktop_protocol_lab` | 初始化、时间与工具回调、用量、完成及合成证明；不读取个人凭据或调用模型 |
| 原生协议与证明 | `python scripts/verify_native_protocol.py`、`python scripts/probe_native_attestation.py` | 检查工具回复的 contentItems 分支和证明回调；仅当原生 ServerRequest 声明 currentTime/read 时校验时间回调。不会生成真实设备证明 |
| HTTP/WS 抓包 | `node scripts/cargo-with-memory.mjs test --locked --lib wire_capture::captures_real_http_ws_and_native_initialization -- --ignored --nocapture --test-threads=1` | 设置 `BRIDGE_NATIVE_INSTALLATION`；本地合成 TCP 流量、初始化、请求头及工具往返，不等同于 TLS 或官方桌面 GUI 验收 |
| 原始工具执行 | `python scripts/probe_native_original_tools.py` | 仅注入声明与动态回调的执行权差异；见 [工具协议](TOOL-PROTOCOL.md#原始工具声明与执行权) |
| 内置图片与搜索 | `python scripts/test_native_standalone_tools.py` | 隔离验证原生工具、图片保存、引用续查与取消；实际客户端用法见 [本机工具实验](IMAGES.md#本机工具实验) |

原生 API 准入与释放选择 `native_api`、`responses_api` 等相关集成目标；安装版回调和多轮选择 `native_direct`、`native_responses` 的 ignored 用例。SDK 场景和所需 Python 依赖见 [接口验证](RESPONSES-COMPATIBILITY.md#容量诊断和验证)。
