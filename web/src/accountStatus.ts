import type { Account, AccountPolicy, Group } from './api';

export type AccountStatus = {
  label: string;
  detail: string;
  tone: 'neutral' | 'success' | 'warning' | 'blue' | 'critical' | 'temporary' | 'caution';
  category: 'available' | 'limited' | 'pending' | 'disabled' | 'paused' | 'debug';
  retryAt?: number | null;
};
export const isAccountAlert = ({ tone }: AccountStatus) =>
  tone === 'critical' || tone === 'temporary' || tone === 'caution';

function cooldownLabel(reason?: string | null) {
  switch (reason) {
    case 'UPSTREAM_RATE_LIMITED':
      return '限流冷却';
    case 'UPSTREAM_TIMEOUT':
    case 'UPSTREAM_CONNECTION_FAILED':
      return '网络异常';
    case 'UPSTREAM_UNAVAILABLE':
    case 'UPSTREAM_CAPACITY':
      return '上游异常';
    case 'RPC_CLOSED':
    case 'RPC_TIMEOUT':
    case 'RPC_PROTOCOL':
    case 'BACKEND_START':
    case 'BACKEND_SPAWN':
    case 'IO_ERROR':
    case 'STREAM_EVENTS_LOST':
      return '实例异常';
    default:
      return '冷却中';
  }
}
export const hasProcess = (account: Account) => !!account.pid || account.state === 'generating';
export const hasCredentials = (a: Account) =>
  a.source === 'api-key'
    ? !!a.upstream?.hasApiKey
    : a.source === 'native-config' || !!a.credentialSource || !!a.account;
export function accountStatus(
  account: Account,
  policy?: AccountPolicy,
  group?: Group,
): AccountStatus {
  const result = (
    label: string,
    detail: string,
    category: AccountStatus['category'],
    tone: AccountStatus['tone'] = 'neutral',
  ): AccountStatus => ({ label, detail, category, tone });
  if (account.source === 'shared-desktop')
    return result('不承接 API', '桌面连接仅用于调试', 'debug');
  if (!policy) return result('状态待同步', '请刷新账户状态', 'pending');
  if (policy.deleting) return result('正在删除', '等待账户清理完成', 'pending', 'warning');
  if (!policy.route && !hasCredentials(account))
    return result(
      '待配置',
      account.source === 'api-key' ? '请先补填上游 API 密钥' : '请先登录或导入凭据',
      'pending',
    );
  if (!policy.enabled)
    return result(
      policy.active ? '停用中' : '已停用',
      policy.active ? '不接收新请求，当前任务完成后停止实例' : '不接收新请求，配置与凭据已保留',
      'disabled',
    );
  if (!policy.route) return result('待配置', '启用后可接收客户端请求', 'pending');
  if (!group?.enabled) return result('分组已暂停', '在“分组与接入”恢复分组', 'paused');
  if (policy.proxyStatus?.state === 'failed')
    return result('代理切换失败', '请在账户代理设置中重试，配置已保留', 'limited', 'temporary');
  if (policy.proxyStatus?.state === 'switching')
    return result('代理切换中', '正在重启账户实例，新请求排队等待', 'limited', 'blue');
  const { health, quota } = policy;
  const restricted = health?.state === 'cooling' || health?.state === 'halfOpen';
  if (restricted) {
    switch (health.reason) {
      case 'UPSTREAM_ACCOUNT_DISABLED':
        return result('上游已停用', '请检查上游账户状态', 'limited', 'critical');
      case 'UPSTREAM_AUTH_FAILED':
      case 'OAUTH_TOKEN_EXPIRED':
      case 'OAUTH_NOT_SIGNED_IN':
        return result(
          '凭据失效',
          account.source === 'api-key' ? '请检查上游 API Key' : '请检查登录凭据或重新登录',
          'limited',
          'critical',
        );
    }
  }
  if (quota?.blocked)
    return {
      ...result('额度受限', '等待额度恢复确认，现有请求继续运行', 'limited', 'temporary'),
      retryAt: quota.retryAt,
    };
  if (health?.state === 'cooling')
    return {
      ...result(cooldownLabel(health.reason), healthReason(health.reason), 'limited', 'temporary'),
      retryAt: health.retryAt,
    };
  if (health?.state === 'halfOpen')
    return result('等待恢复', '下次请求将检查恢复状态', 'limited', 'temporary');
  if (account.state === 'unavailable' || account.state === 'disconnected')
    return result('状态异常', '无法读取实例状态，请刷新或检查原生连接', 'pending', 'temporary');
  // These accounts can still accept work. Keep them in both filters.
  if (health?.blockedModels.length)
    return result(
      '部分模型受限',
      `${health.blockedModels.length} 个模型受限，其他模型可用`,
      'available',
      'caution',
    );
  if (health?.recoveryConcurrency != null)
    return result(
      '并发恢复中',
      `可调度，当前并发上限 ${health.recoveryConcurrency}`,
      'available',
      'caution',
    );
  return result('可调度', '调用模型由客户端选择', 'available', 'success');
}
const reasons: Record<string, string> = {
  RPC_CLOSED: '原生连接已断开，可检查原生安装与进程状态。',
  RPC_TIMEOUT: '原生后端响应超时，等待恢复检查。',
  RPC_PROTOCOL: '原生协议异常，请检查安装版本。',
  BACKEND_START: '原生后端启动失败，请检查安装。',
  BACKEND_SPAWN: '无法启动原生进程，请检查权限与安装。',
  IO_ERROR: '本机读写异常，请检查磁盘与权限。',
  STREAM_EVENTS_LOST: '原生事件连接中断，等待恢复检查。',
  UPSTREAM_AUTH_FAILED: '上游拒绝了凭据，请检查 API Key 或重新登录。',
  UPSTREAM_ACCOUNT_DISABLED: '上游报告账户已停用，请检查账户状态。',
  UPSTREAM_TIMEOUT: '上游连续超时或连接失败，等待恢复检查。',
  UPSTREAM_CONNECTION_FAILED: '上游连接不稳定，请检查网络和代理。',
  UPSTREAM_UNAVAILABLE: '上游服务暂不可用，等待恢复检查。',
  OAUTH_NOT_SIGNED_IN: '未读取到登录凭据，请重新登录。',
  UPSTREAM_RATE_LIMITED: '上游暂时限流，请等待后重试。',
  UPSTREAM_CAPACITY: '上游容量暂时不足，请等待恢复。',
  OAUTH_TOKEN_EXPIRED: '凭据已过期，请重新登录或导入。',
};
export const safeErrorCode = (code: string | null | undefined) =>
  code && /^[A-Z0-9_]{1,96}$/.test(code) ? code : null;
export const healthReason = (code: string | null | undefined) =>
  reasons[code ?? ''] ?? '请检查账户连接；未知错误可通过请求记录排查。';
