# 从官方源码构建隔离的 Codex 后端

此实验后端使用 [openai/codex 0.180.0-alpha.5.1](https://github.com/openai/codex/tree/60f833706f78dd3b923817d27484e6c6b1d79684/codex-rs)。默认安装、API Key 直连和便携包不变。

中转站仍通过 stdio 管理每个工作进程。进程内由 [适配层](../crates/core-worker/worker.rs) 调用官方 in_process 运行时，使用 codex-core 的配置、线程管理和模型传输。工作进程本身就是后端，无需另行启动 Codex CLI。保留进程边界可以继续使用独立的 CODEX_HOME、代理、PID、租约和进程树清理。模型目录查询复用同一版本 CLI 的 debug models 和 debug models --bundled 逻辑。显式的本地 WebSocket 探测走官方带认证的监听器。

## 构建和切换

在仓库根目录执行。需要 Node.js 22 或更新版本、rustup、curl、tar 和本机编译工具链。首次构建会下载官方工具链及 Git 依赖，需预留较多磁盘空间。需要代理时，在当前终端设置 HTTP_PROXY、HTTPS_PROXY 和 CARGO_NET_GIT_FETCH_WITH_CLI=true。

    node scripts/build-core-worker.mjs

构建脚本校验源码包和修正工作区版本后的锁文件，用项目内存入口构建。产物为 target/core/relay-core-0.180.0-alpha.5.1，Windows 文件名追加 .exe。产物为开发构建，版本输出带 +relay.core。运行时应使用稳定的绝对路径，清理 target 前请先将产物复制到独立目录。

在管理台的「系统设置 → 环境与诊断」选择独立模式，指定该文件并保存。回退时恢复原独立路径或重新选择自动检测。构建和测试均不会切换正在使用的安装。

## 验证

    node scripts/test-core-worker.mjs
    node scripts/compare-core-tls.mjs

第一条命令在临时目录执行安装探测，并运行 native_direct、native_responses 和 native_cancellation 的本地模拟上游测试。第二条命令默认对比 PATH 中的 codex 和构建产物，也可依次传入两个可执行文件路径。它在本地回环地址读取首条 TLS ClientHello，比较版本字段、密码套件顺序、扩展类型集合、支持的组、签名算法和存在时的 ALPN 等字段。它忽略随机值、临时密钥和扩展顺序，不完成 TLS 握手。结果仅适用于当前平台和模拟提供方，无法据此推断真实服务的认证、协商协议或完整指纹。

## 源码维护

[构建脚本](../scripts/build-core-worker.mjs) 只修改 target 下的源码副本。它从官方 CLI 提取模型目录函数、替换工作进程入口，在官方 in_process 模块内加入适配层，以便保留原始 initialize 回包，并在事件队列满时让普通流式通知等待空位。官方针对 MCP 进度的丢弃策略不变。升级时需核对内部启动接口、配置加载、消息分发和队列行为，重新校验源码和锁文件。分发自编译产物时应保留上游 LICENSE、NOTICE 及相关第三方许可。
