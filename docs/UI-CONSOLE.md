# 管理界面与验证

管理台按账户接入流程组织，默认进入账户管理。页面使用 React + Vite，调用 Rust 管理接口。用量统计、账户订阅与额度、账户亲和设置的行为分别见 [运行管理](OPERATIONS.md)、[账户管理](ACCOUNT-MANAGEMENT.md) 和 [Responses 接入](RESPONSES.md)。

## 页面入口

| 页面 | URL | 功能 |
| --- | --- | --- |
| 账户管理 | `?view=accounts`，或直接打开根路径 | 搜索、状态筛选、自定义排序、所属分组、接入开关、实例操作 |
| 账户详情 | `?view=accounts&account=<id>&section=login` | 登录与凭据；`section=access` 为接入与调度；`section=advanced` 为高级能力 |
| 分组与接入 | `?view=keys` | 默认查看全部密钥。`group=<id>` 查看指定分组的关联密钥，追加 `panel=members` 管理组内账户。右上角“接入指南”（`tab=guide`）提供地址、接入示例和 WebSocket 说明。 |
| 请求监控 | `?view=requests` | 筛选请求记录和查看详情；`tab=queue` 为等待队列和取消等待 |
| 用量统计 | `?view=statistics` | 模型请求与 Token 概览、缓存命中率、趋势、账户／密钥／模型排行、实时调度容量、带筛选跳转请求记录 |
| 系统设置 | `?view=settings` | 连接与调度，包括账户亲和时间和等待时间；`tab=security` 为访问安全；`tab=diagnostics` 为环境与诊断 |

## 前端模块导航

下表的文件位于 `web/src/`。新增组件、样式和工具函数自动纳入[前端格式检查](DEVELOPMENT-CHECKS.md#前端格式与接口契约)。

| 维护内容 | 页面与组件 | 状态与操作 |
| --- | --- | --- |
| 账户列表 | `Accounts.tsx` 组合页面，`AccountSummary.tsx` 展示状态，`AccountPolicyCells.tsx` 展示分组与启停控件 | `accountStatus.ts` 判断凭据和进程状态。列表共用一个 `useAccountActions.ts` 实例，轮询替换列表数据时仍防止重复提交。 |
| 额度与重置卡 | `AccountQuota.tsx` 展示额度，`QuotaResetControls.tsx` 展示重置操作 | `quotaStatus.ts` 计算展示值，`useQuotaPanel.ts` 管理刷新、确认、自动重置和幂等键。重试必须复用同一请求的幂等键。 |
| 分组与接入 | `Operations.tsx` 组织分组导航和详情，`ApiKeys.tsx` 展示全部或当前分组的密钥，`ApiKeyRow.tsx` 展示单行，`CreateKeyDialog.tsx` 和 `KeyEditor.tsx` 共用 `KeyGroups.tsx` 编辑首选和备用分组 | `useApiKeyList.ts` 负责轮询、筛选、排序和分页。按任一授权分组匹配密钥，列表刷新时保留编辑草稿及弹窗焦点。 |

## 实现约定

- `App` 组合页面，`ConsoleShell` 管理侧栏和移动抽屉，`useConsoleSession` 管理共享登录会话和概览轮询。
- `Statistics.tsx` 组合统计与请求记录页面并维护 URL 状态；`statistics/useStatisticsData.ts` 管理查询、轮询和过期请求取消，`StatisticsFilters.tsx` 管理统计筛选表单，`RequestPagination.tsx` 展示分页。清空记录时先使旧查询失效，再重新加载，避免迟到响应恢复已删除的数据。
- 侧栏版本来自 `/api/overview` 的 `version`，对应正在运行的中转站程序。收到版本前隐藏版本号。官方 Codex 桌面与原生后端的版本分别在“环境与诊断”查看，详见[版本管理](AUTOMATED-PACKAGES.md#版本管理)。
- 停止服务入口位于侧栏底部版本信息旁，使用带提示及无障碍名称“停止中转站”的电源图标，所有页面均可访问；手机端先展开导航菜单。确认弹窗挂载到页面根部，默认聚焦“继续运行”；取消或 Escape 返回触发按钮，只有确认后才调用 `/api/service/stop`。退出期间禁止重复提交。“停止桌面调试”只断开调试连接并回收所属后端，保留桌面窗口；侧栏电源图标停止整个中转站。
- “连接与调度”页顶固定显示已修改的设置项数量、“撤销更改”和“保存更改”。同一项中的多个字段合计为一项。点击标题旁的问号查看说明。刷新时保留草稿，冲突项需先载入最新值或撤销修改。离开页面时会提醒未保存的更改。ModelTrace 检查、更新和恢复版本仍单独执行。窄屏时设置卡片逐行排列，规则说明默认折叠。侧栏与连接设置的样式分别位于 `console-shell.css`、`connection-settings.css`。
- `navigation` 使用查询参数记录筛选、分页和标签。搜索替换当前历史项；分页和页面导航添加历史项。从列表进入账户详情后，使用浏览器后退可恢复列表的筛选条件和展开状态。侧栏“账户管理”打开默认列表。
- 轮询保留现有数据和编辑组件。调度、代理和访问安全表单不使用远端配置值作为 React key；只有用户明确还原表单才重建对应编辑器。
- 颜色统一使用语义变量；正文和代码分别使用本机界面字体和等宽字体，不加载外部字体。桌面侧栏宽度 216px；760px 以下使用带 Escape 关闭、焦点约束的抽屉。
- 弹窗标题与右上角关闭按钮位于内容滚动区外，短视口滚动时仍可关闭；长标题最多显示两行，不挤出关闭按钮。`Modal` 的内容放在 `.dialog-body`，支持指定初始焦点，关闭后返回触发按钮。删除账户、清空记录和停止服务默认聚焦取消操作；请求提交期间禁用关闭、取消与 Escape。
- 窄屏密钥和请求表格采用纵向布局，复制、编辑和请求详情直接可达。横向滚动区域建立定位上下文，防止隐藏的辅助标签逃逸到页面外。
- 请求表的[连接信息](OPERATIONS.md#请求连接信息)在详情中分项展示。仅单独压缩请求标记“压缩”。失败详情保留原始错误码和已采集的内容。
- 统计和请求记录每 30 秒刷新。URL 的 `startDate`、`endDate` 使用浏览器本地日期，转换为闭区间毫秒时要兼容夏令时。`pageSize` 保存每页条数。[用量排行和统计口径](OPERATIONS.md#统计口径与持久化)由服务端提供。
- 密钥单行显示，保留末尾 8 字符和完整复制功能。切换账户详情标签时保留未提交的表单和检测结果。
- 账户详情标题旁的“编辑备注”打开独立弹窗，初始聚焦备注输入框；支持还原、取消和保存，失败保留输入，保存中禁止关闭。名称按备注、邮箱前缀和账户来源确定，登录状态独立展示，见 [账户名称与备注](OPERATIONS.md#账户名称与备注)。
- [测试对话](ACCOUNT-MANAGEMENT.md#临时测试对话)支持图片（PNG、JPEG、WebP，最多 4 MiB）、录音和短视频（最多 16 MiB，视频最长 60 秒）。成功轮次的附件随历史重发，整段对话最多 32 个媒体项，解码后合计不超过 16 MiB。浏览器最多抽取 6 帧并尝试提取单声道音轨，发送前显示帧数与音轨状态。画面解码失败时可改用 H.264 MP4，音轨无法读取时只发送画面。
- 账户列表与详情共用启停状态，提交时禁用开关，失败保留原值。手动启停位于“高级能力 → 实例维护”。更改[账户代理](OPERATIONS.md#账户代理)会中断该账户的请求和登录。
- 首次设置后台密码时必填新密码，已有密码时留空表示保留。新密码明文可见，当前密码和登录密码遮蔽显示。详见[网络接入](NETWORK-ACCESS.md)。
- “环境与诊断”的布局由 `diagnostics-settings.css` 控制。新检查运行时保留上次结果，失败时展开明细。运行模式分开显示待启用和实际生效值。手动切换托管版本会中断原生请求、工具回调和登录，详见 [Codex 安装与更新](CODEX-INSTALLATION.md)。
- 更新源落后时，升级按钮显示“当前版本高于更新源版本”，需要回退时请使用版本列表的“启用”。程序文件缺失或已确认摘要不符时，列表显示“需要修复”。停止使用该版本的实例，等原生账户空闲后点击“修复”，可重新下载同版本程序，保留当前选择。
- “环境与诊断 → 服务日志”可调整等级和文件轮转。DEBUG 开启 30 分钟后恢复原等级，写入队列已满时丢弃详细调试日志。文件模式可确认清空当前管理端口的日志和备份，保留请求记录和统计。详见[服务日志](MACOS-PORTABLE.md#服务日志)。
- 独立模式禁用不适用的桌面诊断及桌面调试。请求原文调试默认关闭，开关支持键盘操作，保存后保留焦点；关闭或重启会清空原文并保留统计。采集范围及清理规则见 [请求原文调试](DEVELOPMENT-CHECKS.md#请求原文调试)。

## 操作提示

主动操作通过 `useToast()` 反馈，样式见 `toast.css`。成功和信息提示显示 5 秒，错误显示 8 秒。最多保留 4 条，同类同文案合并。悬停或聚焦暂停计时。错误使用 `role="alert"`，其他提示用 `role="status"`。

提示不抢焦点，在当前模态框内可见、可关闭，关闭弹窗后仍保留。字段校验、登录步骤、检测结果、批量明细和需持续处理的错误留在原位置。操作失败保留草稿。

## 自动化验证

前端日常修改运行快速检查，再按涉及的页面选择 Playwright 文件，例如：

```powershell
pnpm check:quick:web
pnpm test:web service-controls.spec.ts request-transports.spec.ts
```

浏览器测试使用模拟 API，未匹配接口直接报错。端口、并发、失败产物和真实管理响应校验见[开发检查](DEVELOPMENT-CHECKS.md#前端格式与接口契约)。用 `pnpm --filter @codex-relay/console exec playwright test --list` 查看当前清单。

按页面选用 `web/tests/` 中的用例。连接设置见 `connection-save.spec.ts` 和 `settings-conflicts.spec.ts`，弹窗和提示见 `dialog-layout.spec.ts` 和 `notifications.spec.ts`。管理接口字段变更还需运行 `pnpm test:contracts`，并同步部署后端与 `web/dist`。


读取已经运行的真实管理服务：

```powershell
pnpm --filter @codex-relay/console test:readonly http://127.0.0.1:4317
```

脚本检查 1440px 和 375px 布局，拦截非 GET 管理请求，只保存账户和统计截图。它需要可读取的管理台，不验证真实上游推理。
