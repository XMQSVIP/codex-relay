import { useEffect, useId, useRef } from 'react';
import { ArrowDown, ArrowUp, Bot, CornerDownRight, Eye, X, Zap } from 'lucide-react';
import type { RequestRecord } from './api';
import { TokenCount } from './TokenCount';
import { exactTokens } from './tokenFormat';
import { RequestFailureContent } from './RequestFailureContent';
import { requestActionLabel } from './requestActions';
import { requestErrorReason } from './requestErrorReasons';

export const requestKinds: Record<string, string> = {
  management: '账户操作',
  diagnostic: '诊断',
  native_check: '原生调度检查',
  inference: '模型推理',
  response_access: '响应管理',
};
export const requestStatuses: Record<string, string> = {
  queued: '排队中',
  timed_out: '等待超时',
  running: '进行中',
  succeeded: '成功',
  failed: '失败',
  rejected: '已拒绝',
  cancelled: '已取消',
  interrupted: '服务中断',
};
export const modelFirstResponseHint =
  '从提交模型请求到首次观察到模型输出活动，不含本地排队和提交前准备。原生请求可在推理或回复开始时记录，早于首个可见输出。';
export const formatDuration = (ms: number | null | undefined) =>
  ms == null
    ? '—'
    : ms < 1000
      ? `${Math.round(ms)} ms`
      : `${(ms / 1000).toLocaleString('zh-CN', { minimumFractionDigits: 0, maximumFractionDigits: 2 })} s`;
const cacheRate = (r: RequestRecord) =>
  r.cachedInputTokens == null || !r.inputTokens
    ? '未知'
    : `${((r.cachedInputTokens / r.inputTokens) * 100).toLocaleString('zh-CN', { maximumFractionDigits: 1 })}%`;
const date = (ms: number) =>
  new Date(ms).toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });
const mapped = (r: RequestRecord) =>
  r.kind === 'inference' && r.originalModel && r.model && r.originalModel !== r.model;
const modelLabel = (r: RequestRecord) =>
  mapped(r) ? `${r.originalModel} → ${r.model}` : (r.model ?? requestActionLabel(r.action));
const effort = (r: RequestRecord) => {
  const actual = r.reasoningEffort;
  if (r.originalReasoningEffort && actual && r.originalReasoningEffort !== actual) {
    return [r.originalReasoningEffort, actual].join(' → ');
  }
  return actual === 'default' ? '默认' : (actual ?? '—');
};
const serviceModes: Record<string, string> = {
  priority: '快速模式',
  fast: '快速模式',
  ultrafast: '超快速模式',
  default: '普速',
  auto: '自动',
  flex: 'Flex',
  scale: 'Scale',
};
const isFastTier = (tier: string | null | undefined) =>
  tier === 'priority' || tier === 'fast' || tier === 'ultrafast';
const confirmedStandardTier = (tier: string | null | undefined) =>
  tier === 'default' || tier === 'flex' || tier === 'scale';
const serviceMode = (tier: string | null | undefined) =>
  tier ? (serviceModes[tier] ?? tier) : '自动';
function RequestFastMode({ record: r }: { record: RequestRecord }) {
  if (r.kind !== 'inference' || (!isFastTier(r.serviceTier) && !isFastTier(r.responseServiceTier)))
    return null;
  const confirmed = isFastTier(r.responseServiceTier);
  const downgraded = !confirmed && confirmedStandardTier(r.responseServiceTier);
  const state = confirmed ? 'confirmed' : downgraded ? 'downgraded' : 'unconfirmed';
  const label = confirmed
    ? `${serviceMode(r.responseServiceTier)}（上游已确认）`
    : downgraded
      ? `已请求快速模式，上游降级为${serviceMode(r.responseServiceTier)}`
      : '已请求快速模式';
  return (
    <span className={`record-fast-mode ${state}`} role="img" aria-label={label} title={label}>
      <Zap size={14} fill={confirmed ? 'currentColor' : 'none'} aria-hidden="true" />
    </span>
  );
}
function ModelChange({ kind, model }: { kind: 'mapped' | 'response'; model: string }) {
  const label = kind === 'mapped' ? '映射后模型' : '实际响应模型';
  return (
    <small className={`record-model-change record-${kind}-model`} title={`${label}：${model}`}>
      <CornerDownRight size={13} aria-hidden="true" />
      <span>
        <span className="visually-hidden">{label}：</span>
        {model}
      </span>
    </small>
  );
}

const transportLabel = (value: string | null) =>
  ({ ws: 'WS', sse: 'SSE', http: 'HTTP', native: '原生' })[value ?? ''] ?? '未知';
function TransportBadge({
  value,
  directReason,
}: {
  value: string | null;
  directReason?: string | null;
}) {
  const title =
    value === 'native'
      ? '通过原生 app-server 执行，内部上游协议不可观测'
      : directReason
        ? `直连原因：${directReason}`
        : undefined;
  return (
    <span className={`transport-badge transport-${value ?? 'unknown'}`} title={title}>
      {transportLabel(value)}
    </span>
  );
}
const hasTransport = (r: RequestRecord) => r.kind === 'inference' || r.kind === 'response_access';
function compaction(r: RequestRecord) {
  if (r.action === 'responses.compact' || r.endpoint === '/v1/responses/compact') {
    if (r.compactionTrigger === 'auto') return '自动压缩';
    if (r.compactionTrigger === 'manual') return '手动压缩';
    return '上下文压缩';
  }
  if (r.nativeExecution?.compactionUnfinished) {
    return r.errorCode === 'UPSTREAM_CONTEXT_LENGTH_EXCEEDED' ? '压缩超限' : '压缩未完成';
  }
  return r.nativeExecution?.autoCompaction ? '自动压缩' : null;
}
const threadLabels = { new: '线程新建', reused: '线程复用', rebuilt: '线程重建' };
const rebuildReasons: Record<string, string> = {
  cache_disabled: '已关闭原生缓存优化',
  identity_not_reusable: '当前会话身份不满足复用条件',
  no_candidate: '未找到可复用的原线程',
  settings_changed: '同一会话的请求设置与原线程不兼容',
  interrupted_thread_closed: '上次中断后，原生线程已关闭',
  timeout_thread_closed: '上次请求超时，原生线程已关闭',
  tool_wait_expired: '等待客户端工具结果超时，原回调已过期',
  tool_wait_evicted: '资源不足，原工具回调已回收',
  tool_wait_disconnected: '等待工具结果时原生连接已断开',
  history_not_extended: '历史没有在原线程基础上追加',
  client_compaction: '客户端历史中出现了新的压缩摘要',
  client_audio_trimmed: '客户端历史中原有的音频片段减少',
  history_shortened_after_compaction: '客户端历史比已压缩线程的原始记录更短',
  not_user_append: '追加内容不符合续聊条件',
  tool_results_mismatch: '工具结果与待答调用不匹配',
  history_changed: '历史内容与原线程不一致',
  matched_not_acquired: '找到匹配线程，但未能取得使用权',
};
function ExecutionBadges({ record }: { record: RequestRecord }) {
  const label = compaction(record);
  const native = record.nativeExecution;
  return (
    <>
      {label ? <span className="transport-badge record-compaction">{label}</span> : null}
      {native?.thread === 'rebuilt' ? (
        <span className="transport-badge record-thread" title={rebuildReasons[native.reason]}>
          {threadLabels[native.thread]}
        </span>
      ) : null}
    </>
  );
}
const responseMode = (r: RequestRecord) =>
  !hasTransport(r)
    ? '—'
    : r.streaming === true
      ? '流式'
      : r.streaming === false
        ? '非流式'
        : '未知';
const schedulingModes: Record<string, string> = {
  hardBinding: '强绑定',
  softAffinity: '软粘性',
  balanced: '综合选择',
  exploration: '探索',
};
const affinityReasons: Record<string, string> = {
  hardBinding: '沿用响应链账户',
  notRequested: '无可匹配的纯文本续聊',
  notFound: '未找到成功对话',
  expired: '已超过两分钟',
  routeChanged: '账户路由已变化',
  ambiguous: '匹配存在歧义',
  unavailable: '原账户不可用或不在最佳能力等级',
  scoreGap: '评分差距超过 0.08',
  hit: '命中成功对话',
};
const failureStages: Record<string, string> = {
  response_storage: '保存响应',
  upstream_stream: '上游终态后续数据',
  statistics_storage: '保存统计',
  downstream: '向客户端发送响应',
  cancellation: '取消请求',
  native_execution: '原生执行',
  cleanup: '清理资源',
  image_http: '调用上游图片接口',
};

export function RequestRows({
  records,
  onOpen,
}: {
  records: RequestRecord[];
  onOpen: (record: RequestRecord, trigger: HTMLButtonElement) => void;
}) {
  return (
    <tbody>
      {records.map((r) => (
        <tr key={r.id}>
          <td className="record-key">
            <strong title={r.keyName ?? r.keyId ?? undefined}>
              {r.keyName ?? (r.keyId ? `${r.keyId.slice(0, 8)}…` : '后台操作')}
            </strong>
            <small>{requestKinds[r.kind] ?? r.kind}</small>
          </td>
          <td className="record-account">
            <strong title={r.accountName ?? undefined}>
              {r.accountName ?? (hasTransport(r) ? '未分配账户' : '全局操作')}
            </strong>
            <small title={r.groupName ?? undefined}>{r.groupName ?? '—'}</small>
          </td>
          <td className="record-model">
            <strong
              title={
                mapped(r)
                  ? `模型映射：${modelLabel(r)}`
                  : r.kind === 'inference'
                    ? '请求模型'
                    : undefined
              }
            >
              {mapped(r) ? r.originalModel : (r.model ?? requestActionLabel(r.action))}
              <RequestFastMode record={r} />
            </strong>
            {mapped(r) && r.model ? <ModelChange kind="mapped" model={r.model} /> : null}
            {r.kind === 'inference' && r.responseModel && r.responseModel !== r.model ? (
              <ModelChange kind="response" model={r.responseModel} />
            ) : null}
          </td>
          <td
            className="record-effort"
            data-label="推理强度"
            title={
              r.reasoningEffort === 'default'
                ? '请求未指定推理强度，使用原生配置或模型默认值'
                : undefined
            }
          >
            <span className="record-effort-value">
              {r.kind === 'inference' && r.subagentKind ? (
                <span
                  className="record-subagent"
                  role="img"
                  title={`子代理请求：${r.subagentKind}`}
                  aria-label={`子代理请求：${r.subagentKind}`}
                >
                  <Bot size={14} aria-hidden="true" />
                </span>
              ) : null}
              {r.kind === 'inference' ? effort(r) : '—'}
            </span>
          </td>
          <td className="record-connection">
            <div className="record-endpoint" data-label="端点">
              <code>{r.endpoint ?? (r.kind === 'inference' ? '未知' : '—')}</code>
              <ExecutionBadges record={r} />
            </div>
            <div className="record-transports">
              <span>
                上游{' '}
                <span className="record-upstream">
                  {hasTransport(r) ? (
                    <TransportBadge value={r.upstreamTransport} directReason={r.directReason} />
                  ) : (
                    '—'
                  )}
                </span>
              </span>
              <span>
                接入{' '}
                <span className="record-client">
                  {hasTransport(r) ? <TransportBadge value={r.clientTransport} /> : '—'}
                </span>
              </span>
            </div>
            <div className="record-agent" title={r.userAgent ?? undefined}>
              {r.userAgent ?? (r.kind === 'inference' ? '未知 UA' : '—')}
            </div>
          </td>
          <td className="record-tokens">
            {r.kind === 'inference' ? (
              <div className="token-flow">
                <span className="token-input" title="输入 Token">
                  <ArrowDown size={12} aria-hidden="true" />
                  <span className="visually-hidden">输入 </span>
                  <TokenCount value={r.inputTokens} unknown="—" />
                </span>
                <span className="token-output" title="输出 Token">
                  <ArrowUp size={12} aria-hidden="true" />
                  <span className="visually-hidden">输出 </span>
                  <TokenCount value={r.outputTokens} unknown="—" />
                </span>
                <span className="token-cache" title={`缓存输入 Token · 命中率 ${cacheRate(r)}`}>
                  缓存 <TokenCount value={r.cachedInputTokens} unknown="—" />
                </span>
                <span className="token-reasoning" title="推理 Token 已包含在输出中">
                  推理 <TokenCount value={r.reasoningOutputTokens} unknown="—" />
                </span>
                <span className="token-cache-rate">命中 {cacheRate(r)}</span>
              </div>
            ) : (
              <span className="record-muted">—</span>
            )}
          </td>
          <td className="record-latency">
            <div title="从进入调度统计到记录首个有效输出（文本、推理摘要或工具调用），包含排队时间">
              <span>首响</span>
              <strong>{formatDuration(r.firstResponseMs)}</strong>
            </div>
            <div title={modelFirstResponseHint}>
              <span>模型首响</span>
              <strong>{formatDuration(r.firstDeltaMs)}</strong>
            </div>
            <div title="从收到请求到服务端执行结算，包含排队与清理时间">
              <span>总耗时</span>
              <strong>
                {r.totalMs == null && ['running', 'queued'].includes(r.status)
                  ? requestStatuses[r.status]
                  : formatDuration(r.totalMs)}
              </strong>
            </div>
          </td>
          <td className="record-result">
            <span className={`record-status ${r.status}`}>
              {requestStatuses[r.status] ?? r.status}
            </span>
            {r.errorCode ? <small>{requestErrorReason(r.errorCode) ?? '原因未识别'}</small> : null}
          </td>
          <td className="record-time">
            <time dateTime={new Date(r.startedAt).toISOString()} title={date(r.startedAt)}>
              <strong>
                {new Date(r.startedAt).toLocaleTimeString('zh-CN', { hour12: false })}
              </strong>
              <small>
                {new Date(r.startedAt).toLocaleDateString('zh-CN', {
                  month: '2-digit',
                  day: '2-digit',
                })}
              </small>
            </time>
          </td>
          <td className="record-open">
            <button
              type="button"
              className="icon-action"
              aria-label={`查看请求详情 ${r.id.slice(0, 8)}`}
              title="查看请求详情"
              onClick={(event) => onOpen(r, event.currentTarget)}
            >
              <Eye size={16} aria-hidden="true" />
            </button>
          </td>
        </tr>
      ))}
    </tbody>
  );
}

export function RequestDetailsDialog({
  token,
  record: r,
  close,
}: {
  token: string;
  record: RequestRecord;
  close: () => void;
}) {
  const id = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const element = dialog.current;
    const previous = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    element?.showModal();
    closeButton.current?.focus();
    return () => {
      element?.close();
      document.body.style.overflow = previous;
    };
  }, []);
  const dismiss = () => {
    dialog.current?.close();
    close();
  };
  const delivery: Record<string, string> = {
    handed_off: '已交给响应通道',
    disconnected: '客户端已断开',
    failed: '交付失败',
    terminal_pending: '等待交付记录',
  };
  const outcome: Record<string, string> = {
    completed: '已完成',
    queued: '上游排队中',
    in_progress: '上游处理中',
    failed: '失败',
    cancelled: '已取消',
  };
  const warning = r.status === 'succeeded' && !!r.errorCode;
  const errorReason =
    r.errorCode === 'INFERENCE_DISABLED' && r.kind === 'inference'
      ? '此密钥所属分组没有可用的模型路由。请在「账户管理 → 接入与调度」检查同组账户是否已启用接入。'
      : r.errorCode
        ? (requestErrorReason(r.errorCode) ??
          '此错误码暂无中文说明。可查看下方响应内容，或用请求 ID 排查。')
        : null;
  const metrics = [
    ['首响', formatDuration(r.firstResponseMs)],
    ['模型首响', formatDuration(r.firstDeltaMs)],
    ['总耗时', formatDuration(r.totalMs)],
    ['排队耗时', formatDuration(r.waitMs)],
    ['执行耗时', formatDuration(r.durationMs)],
  ];
  const fields = [
    ['密钥名称', r.keyName],
    ['Key ID', r.keyId],
    ['账户', r.accountName],
    ['分组', r.groupName],
    ...(mapped(r)
      ? [
          ['原始请求模型', r.originalModel],
          ['映射后模型', r.model],
        ]
      : [['请求模型', r.model]]),
    ['实际响应模型', r.responseModel ?? (r.kind === 'inference' ? '未记录' : null)],
    ['推理强度', effort(r)],
    ['请求服务模式', r.kind === 'inference' ? serviceMode(r.serviceTier) : '—'],
    [
      '实际服务模式',
      r.kind !== 'inference'
        ? '—'
        : r.responseServiceTier && r.responseServiceTier !== 'auto'
          ? serviceMode(r.responseServiceTier)
          : '未确认（上游未返回实际等级）',
    ],
    ['User-Agent', r.userAgent],
    ['操作', requestActionLabel(r.action)],
    ['请求时间', date(r.startedAt)],
    ['请求 ID', r.id],
    ['端点', r.endpoint],
    ['上游', transportLabel(r.upstreamTransport)],
    ...(r.directReason ? [['直连原因', r.directReason]] : []),
    ['接入', transportLabel(r.clientTransport)],
    ['响应类型', responseMode(r)],
    ['账户调度', r.scheduling ? (schedulingModes[r.scheduling.mode] ?? r.scheduling.mode) : '未知'],
    ['输入 Token', exactTokens(r.inputTokens)],
    ['输出 Token', exactTokens(r.outputTokens)],
    ['推理 Token（含在输出中）', exactTokens(r.reasoningOutputTokens)],
    ['缓存 Token', exactTokens(r.cachedInputTokens)],
    ['缓存命中率', cacheRate(r)],
    ...(r.kind === 'inference'
      ? [['上下文压缩', compaction(r) ?? (r.nativeExecution ? '本次未检测到' : '未记录')]]
      : []),
    ...(r.nativeExecution
      ? [
          [
            '线程处理',
            r.nativeExecution.reason === 'reused_tool'
              ? '线程复用（工具回调）'
              : threadLabels[r.nativeExecution.thread],
          ],
        ]
      : []),
    ...(r.nativeExecution?.thread === 'rebuilt'
      ? [['重建原因', rebuildReasons[r.nativeExecution.reason] ?? '未确认']]
      : []),
    ...(r.nativeExecution?.rebuild
      ? [
          [
            '重建历史',
            `客户端 ${r.nativeExecution.rebuild.historyItems} 项，原生注入 ${r.nativeExecution.rebuild.injectedItems} 项`,
          ],
          [
            '历史媒体',
            [
              r.nativeExecution.rebuild.hasAudio && '音频',
              r.nativeExecution.rebuild.hasImages && '图片',
            ]
              .filter(Boolean)
              .join('、') || '未检测到',
          ],
        ]
      : []),
    ...(r.nativeExecution?.compactionUnfinished &&
    r.errorCode === 'UPSTREAM_CONTEXT_LENGTH_EXCEEDED'
      ? [['处理建议', '原生自动压缩时上下文已超限。请缩短历史或新建对话，并在客户端提前压缩。']]
      : []),
    ['原生线程', r.nativeThreadId],
    ['原生轮次', r.nativeTurnId],
    ['模型结果', r.modelOutcome ? (outcome[r.modelOutcome] ?? r.modelOutcome) : null],
    [warning ? '告警码' : '错误码', r.errorCode],
    [
      warning ? '告警阶段' : '失败阶段',
      r.failureStage ? (failureStages[r.failureStage] ?? r.failureStage) : null,
    ],
    [
      '清理错误',
      r.cleanupErrorCode
        ? `${requestErrorReason(r.cleanupErrorCode) ?? '原因未识别'}（${r.cleanupErrorCode}）`
        : null,
    ],
    ['交付记录', r.deliveryStatus ? (delivery[r.deliveryStatus] ?? r.deliveryStatus) : null],
  ];
  return (
    <dialog
      ref={dialog}
      className="request-detail-dialog"
      aria-labelledby={`${id}-heading`}
      aria-describedby={`${id}-timing`}
      onCancel={(event) => {
        event.preventDefault();
        dismiss();
      }}
    >
      <div className="request-detail-heading">
        <div>
          <h2 id={`${id}-heading`}>请求详情</h2>
          <p>
            {modelLabel(r)}{' '}
            <span className={`record-status ${r.status}`}>
              {requestStatuses[r.status] ?? r.status}
            </span>
          </p>
        </div>
        <button
          ref={closeButton}
          className="icon-action"
          type="button"
          aria-label="关闭请求详情"
          onClick={dismiss}
        >
          <X size={18} aria-hidden="true" />
        </button>
      </div>
      <div className="request-detail-body dialog-body">
        <dl className="request-timing">
          {metrics.map(([label, value]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{value}</dd>
            </div>
          ))}
        </dl>
        <p id={`${id}-timing`} className="request-timing-note">
          首响从进入调度到首个可交付输出（文本、推理摘要或工具调用），包含排队。模型首响
          {modelFirstResponseHint}
          纯工具调用若没有更早的信号，以首个有效调用为准。总耗时从进入调度到服务端结算，包含排队、执行和清理。尚未记录的用量与耗时显示“—”或“未知”。
        </p>
        <dl className="request-fields">
          {errorReason ? (
            <div className="request-error-reason">
              <dt>{warning ? '告警原因' : '失败原因'}</dt>
              <dd>{errorReason}</dd>
            </div>
          ) : null}
          {fields.map(([label, value]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{value ?? '—'}</dd>
            </div>
          ))}
        </dl>
        {
          <RequestFailureContent
            key={`${r.id}-${r.status}-${r.deliveryStatus ?? ''}`}
            token={token}
            requestId={r.id}
          />
        }
        {r.scheduling ? (
          <details>
            <summary>调度说明</summary>
            <dl className="request-fields">
              <div>
                <dt>算法版本</dt>
                <dd>{r.scheduling.version}</dd>
              </div>
              <div>
                <dt>候选账户数</dt>
                <dd>{r.scheduling.candidateCount}</dd>
              </div>
              <div>
                <dt>综合评分</dt>
                <dd>{r.scheduling.score?.toFixed(3) ?? '—'}</dd>
              </div>
              <div>
                <dt>粘性判断</dt>
                <dd>{affinityReasons[r.scheduling.affinity] ?? r.scheduling.affinity}</dd>
              </div>
              {r.scheduling.components
                ? (['load', 'quota', 'health', 'latency'] as const).map((key) => (
                    <div key={key}>
                      <dt>
                        {
                          {
                            load: '负载（45%）',
                            quota: '额度（25%）',
                            health: '稳定性（20%）',
                            latency: '首字速度（10%）',
                          }[key]
                        }
                      </dt>
                      <dd>{r.scheduling!.components![key].toFixed(3)}</dd>
                    </div>
                  ))
                : null}
            </dl>
            <p className="request-timing-note">
              分项评分越高越优。软粘性无可用容量或评分差距过大时立即重新选择；强绑定遵循原响应链。
            </p>
          </details>
        ) : null}
        {r.parameterHandling?.length ? (
          <details>
            <summary>参数兼容说明（{r.parameterHandling.length} 项）</summary>
            <dl className="request-fields">
              {r.parameterHandling.map((note, index) => (
                <div key={`${note.path}-${index}`}>
                  <dt>{note.path}</dt>
                  <dd>
                    {(
                      { native: '原生支持', adapted: '适配', ignored: '已忽略' } as Record<
                        string,
                        string
                      >
                    )[note.action] ?? note.action}
                    ：{note.reason}
                  </dd>
                </div>
              ))}
            </dl>
          </details>
        ) : null}
        <p className="request-timing-note">
          实际响应模型按上游响应或原生模型变更通知记录，未报告时显示“未记录”。交付记录表示服务端交给响应通道，不代表客户端已完整收到。调试模式保存请求和响应原文；未开启时，仅失败记录保存省略原文后的参数与错误响应。
        </p>
      </div>
    </dialog>
  );
}
