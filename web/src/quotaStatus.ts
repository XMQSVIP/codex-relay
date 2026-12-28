import type { AccountQuota as Quota } from './api';

export function quotaDuration(minutes?: number | null): string | undefined {
  if (minutes == null) return undefined;
  if (minutes === 10080) return '周';
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `${minutes / 60} 小时`;
  return `${minutes} 分钟`;
}

export type QuotaWindow = Quota['windows'][number];
export function quotaTone(window?: QuotaWindow, now = Date.now()) {
  if (window?.usedPercent == null || window.resetsAt == null || window.resetsAt <= now)
    return 'neutral';
  if (window.usedPercent >= 100) return 'error';
  return window.usedPercent > 90 ? 'warning' : 'success';
}
export function quotaLabel(quota?: Quota) {
  if (!quota || quota.status === 'unknown') return '额度未知';
  if (quota.status === 'unsupported') return '额度不支持';
  if (quota.blocked) return '额度受限';
  if (quota.status === 'error') return '额度读取失败';
  const window = quota.windows.find((w) => w.bucket === 'codex' && w.usedPercent != null);
  return window
    ? `剩余 ${Math.max(0, 100 - window.usedPercent!).toFixed(1)}%${quota.stale ? ' · 已过期' : ''}`
    : '额度未知';
}
export function quotaFailure(quota?: Quota): string | null {
  if (quota?.status !== 'error' && quota?.status !== 'unsupported') return null;
  const reasons: Record<string, string> = {
    QUOTA_TIMEOUT: '额度读取超时，请检查账户代理和上游网络连接。',
    RPC_TIMEOUT: '原生后端响应超时，请检查账户代理、上游网络连接和服务端进程状态。',
    RPC_QUEUE_FULL: '原生程序接收队列已满，请稍后重新读取额度。',
    QUOTA_UNSUPPORTED: '当前提供方或原生版本未提供可识别的额度数据。',
    OAUTH_NOT_SIGNED_IN: '账户尚未登录，请重新登录或导入凭据。',
    OAUTH_TOKEN_EXPIRED: '账户令牌已过期，请重新登录或导入有效凭据。',
    ROUTE_CHANGED: '账户身份或配置已变化，请重新启用账户后读取额度。',
    RPC_REMOTE: '原生后端拒绝了额度读取流程中的请求，请检查账户登录状态和服务端诊断。',
    RPC_CLOSED: '原生后端连接已断开，请检查服务端进程状态。',
  };
  const code = quota.errorCode;
  const message =
    (code && reasons[code]) ||
    (quota.status === 'unsupported'
      ? '当前账户不支持读取额度。'
      : '额度读取失败，请检查服务端诊断。');
  return code ? `${message}（${code}）` : message;
}
export function creditBalance(quota?: Quota) {
  const credits = quota?.credits;
  return credits?.unlimited
    ? '无限'
    : credits?.balance != null
      ? `${credits.balance} 点`
      : credits?.hasCredits === false
        ? '暂无可用点数'
        : credits?.hasCredits
          ? '有点数，余额未知'
          : '未知';
}
