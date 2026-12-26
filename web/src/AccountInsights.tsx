import { pollWhileVisible } from './pollWhileVisible';
import { useToast } from './Toast';
import { useEffect, useRef, useState } from 'react';
import { api } from './api';
import type { Account, AccountMetrics, AccountPolicy, AccountQuota } from './api';
import { dateBounds, localDate, timestamp } from './dateRange';
import { type AccountStatus, healthReason, safeErrorCode } from './accountStatus';
import { copyText } from './clipboard';
import { AccountQuotaPanel } from './AccountQuota';
import { TokenCount } from './TokenCount';
import { RecoveryCountdown } from './RecoveryCountdown';

export { timestamp } from './dateRange';
export function useAccountMetrics(token: string, accountId: string, revision: number) {
  const [data, setData] = useState<AccountMetrics | null>(null);
  const [error, setError] = useState('');
  const [day, setDay] = useState(localDate);
  const previousKey = useRef('');
  const refreshMetrics = useRef<() => Promise<boolean>>(async () => false);
  useEffect(() => {
    const lifetime = new AbortController();
    let controller: AbortController | undefined;
    const load = async (): Promise<boolean> => {
      const day = localDate();
      setDay(day);
      const key = `${token}:${accountId}:${day}`;
      if (previousKey.current !== key) {
        setData(null);
        previousKey.current = key;
      }
      controller?.abort();
      const request = new AbortController();
      controller = request;
      setError('');
      const bounds = dateBounds(day, day)!;
      try {
        const value = await api<AccountMetrics>(
          token,
          `/accounts/metrics?from=${bounds.from}&to=${bounds.to}${accountId ? `&accountId=${encodeURIComponent(accountId)}` : ''}`,
          undefined,
          request.signal,
        );
        if (request.signal.aborted) return false;
        setData(value);
        setError('');
        return true;
      } catch {
        if (!request.signal.aborted) setError('用量读取失败，显示最近成功读取的数据。');
        return false;
      }
    };
    refreshMetrics.current = pollWhileVisible(load, 30_000, lifetime.signal);
    return () => {
      lifetime.abort();
      controller?.abort();
      refreshMetrics.current = async () => false;
    };
  }, [token, accountId, revision]);
  return { data, error, day, reload: () => refreshMetrics.current() };
}

export function AccountInsights({
  status,
  account,
  policy,
  token,
  refresh,
  retentionDays,
  onQuotaChange,
}: {
  status: AccountStatus;
  account: Account;
  policy?: AccountPolicy;
  token: string;
  refresh: number;
  retentionDays: number;
  onQuotaChange: (quota: AccountQuota) => void;
}) {
  const { data, error, day } = useAccountMetrics(token, account.id, refresh);
  const metric = data?.accounts.find((row) => row.id === account.id);
  const notify = useToast();
  const health = policy?.health;
  const recent = data?.recent24h;
  const limit = health?.recoveryConcurrency ?? policy?.maxConcurrency;
  const capacityFull = policy && limit != null && policy.active >= limit;
  const retryAt = health?.state === 'cooling' ? health.retryAt : null;
  const code = safeErrorCode(health?.reason);
  const link = `accountId=${account.id}&kind=inference&startDate=${day}&endDate=${day}`;
  return (
    <section className="account-insights" aria-label={`${account.name}的详情`}>
      {account.source !== 'api-key' ? (
        <AccountQuotaPanel
          siwc={account.source === 'siwc'}
          id={account.id}
          token={token}
          quota={policy?.quota}
          configured={!!policy?.route}
          onQuotaChange={onQuotaChange}
        />
      ) : null}
      <div className="account-insight-status">
        <h4>状态详情</h4>
        <p>
          {health?.state === 'cooling' ? (
            retryAt != null ? (
              <RecoveryCountdown retryAt={retryAt} />
            ) : (
              '等待恢复检查'
            )
          ) : health?.state === 'halfOpen' ? (
            '等待下一次请求检查恢复'
          ) : health?.recoveryConcurrency != null ? (
            `限流后逐步恢复并发，当前上限 ${health.recoveryConcurrency}，配置上限 ${policy?.maxConcurrency}`
          ) : status.category !== 'available' || status.tone === 'caution' ? (
            status.detail
          ) : capacityFull ? (
            '账户并发已满，等待空位'
          ) : (
            '当前没有已知调度故障'
          )}
        </p>
        {health?.reason ? <p>{healthReason(health.reason)}</p> : null}
        {code ? (
          <button
            className="text-button"
            onClick={() =>
              void copyText(code).then(
                () => notify('错误码已复制'),
                () => notify('复制失败，请手动选择错误码', 'error'),
              )
            }
          >
            {code} · 复制
          </button>
        ) : null}
        {health && health.rateLimitFailures > 0 ? (
          <p>连续限流：{health.rateLimitFailures} 次</p>
        ) : null}
        <p>连续连接失败：{health?.consecutiveFailures ?? 0}</p>
        <p>最近验证：{timestamp(health?.lastVerifiedAt)}</p>
        {health?.blockedModels.map(({ model, retryAt }) => (
          <p key={model}>
            模型 {model} 暂不可用，{timestamp(retryAt)} 后重试。其他模型不受此限制。
          </p>
        ))}
        {health?.referenceScore != null ? (
          <p>
            调度参考分 <strong>{(health.referenceScore * 100).toFixed(1)} / 100</strong>
            （速度按中性值计算）
          </p>
        ) : null}
        {health?.sharedUpstream ? <p>此限制影响共享上游连接。</p> : null}
        <h4>近 24 小时</h4>
        <dl className="account-recent-metrics" aria-label="近 24 小时调度指标">
          <div>
            <dt>上游限流</dt>
            <dd>{recent ? `${recent.rateLimited} 次` : '—'}</dd>
          </div>
          <div>
            <dt>完成成功率</dt>
            <dd>
              {recent?.successRate == null ? '—' : `${(recent.successRate * 100).toFixed(1)}%`}
            </dd>
          </div>
          <div>
            <dt>模型平均首字耗时</dt>
            <dd>
              {recent?.averageModelFirstResponseMs == null
                ? '—'
                : `${Math.round(recent.averageModelFirstResponseMs)} ms`}
            </dd>
          </div>
        </dl>
      </div>
      <div className="account-insight-usage">
        <h4>今日中转站用量</h4>
        {error ? (
          <p role="alert" className="field-error">
            {error}
          </p>
        ) : null}
        <dl className="account-token-grid">
          {(
            [
              ['输入 Token', <TokenCount value={metric?.inputTokens} />],
              ['输出 Token', <TokenCount value={metric?.outputTokens} />],
              ['缓存 Token', <TokenCount value={metric?.cachedInputTokens} />],
              ['推理 Token', <TokenCount value={metric?.reasoningOutputTokens} />],
              ['推理请求', data ? String(metric?.requestCount ?? 0) : '—'],
              [
                '完成成功率',
                metric?.successRate == null ? '—' : `${(metric.successRate * 100).toFixed(1)}%`,
              ],
            ] as const
          ).map(([label, value]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{value}</dd>
            </div>
          ))}
        </dl>
        <p className="helper">
          {metric?.usageKnownRequests ?? 0} 次用量已知，{metric?.reasoningKnownRequests ?? 0}{' '}
          次报告推理用量。输入含缓存，输出含推理。记录保留 {retentionDays} 天。
        </p>
        <p className="helper">更新于 {timestamp(data?.updatedAt)}</p>
        <div className="account-insight-links">
          <a href={`?view=requests&${link}`}>查看请求记录</a>
          <a href={`?view=statistics&${link}`}>更多统计</a>
        </div>
      </div>
      <div className="account-model-metrics">
        <h4>按模型统计</h4>
        <table>
          <thead>
            <tr>
              <th>模型</th>
              <th>请求</th>
              <th>成功率</th>
              <th>总 Token</th>
            </tr>
          </thead>
          <tbody>
            {data?.models.map((row) => (
              <tr key={row.id ?? 'unknown'}>
                <th>{row.id ?? '未知模型'}</th>
                <td>{row.requestCount}</td>
                <td>{row.successRate == null ? '—' : `${(row.successRate * 100).toFixed(1)}%`}</td>
                <td>
                  <TokenCount value={row.totalTokens} />
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        {!data?.models.length ? (
          <p className="helper">
            {data ? '今天暂无模型记录' : error ? '暂时无法读取' : '正在读取…'}
          </p>
        ) : null}
      </div>
    </section>
  );
}
