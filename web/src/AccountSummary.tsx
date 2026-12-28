import { ArrowRight, CircleAlert, Info, TriangleAlert } from 'lucide-react';
import type { Account, AccountPolicy, AccountOverview, Group } from './api';
import { accountStatus, type AccountStatus } from './accountStatus';
import { nativeAuthLabel } from './nativeAuth';
import { proxyModeLabel } from './ProxySettings';

export type Status = Pick<AccountStatus, 'label' | 'detail' | 'tone'>;
export function accountProxyLabel(
  policy: AccountPolicy,
  automatic: AccountOverview['automaticProxy'],
) {
  const mode = policy.proxy?.mode ?? 'auto';
  if (mode === 'direct') return proxyModeLabel.direct;
  if (mode === 'custom') return `${proxyModeLabel.custom} · ${policy.proxy?.url ?? ''}`;
  if (automatic.state === 'error') return '自动 · 代理解析失败';
  if (automatic.state === 'direct') return '自动 · 直连';
  if (automatic.http && automatic.http === automatic.https) return `自动 · ${automatic.http}`;
  return `自动 · ${[automatic.http ? `HTTP ${automatic.http}` : '', automatic.https ? `HTTPS ${automatic.https}` : ''].filter(Boolean).join(' · ')}`;
}

const credentialNames = {
  siwc: 'SIWC · 使用 ChatGPT 套餐',
  'api-key': 'API Key · 直接连接上游',
  managed: '托管凭据 · 自动续期',
  external: 'Access Token · 手动续期',
  desktop: '已绑定本机 Codex 登录',
  'native-login': '独立原生登录',
};
export const accountSettingsUrl = (account: Account, section?: string) => {
  const params = new URLSearchParams(
    (new URLSearchParams(location.search).get('view') ?? 'accounts') === 'accounts'
      ? location.search
      : 'view=accounts',
  );
  params.set('view', 'accounts');
  params.set('account', account.id);
  if (section) params.set('section', section);
  else params.delete('section');
  return `?${params}`;
};

export function loginStatus(
  account: Account,
  policy?: AccountPolicy,
  access?: AccountStatus,
): Status {
  if (account.source === 'siwc')
    return {
      label: 'SIWC 实验',
      detail: account.credentialSource ? '使用 ChatGPT 套餐' : '等待授权',
      tone: account.credentialSource ? 'success' : 'neutral',
    };
  if (account.source === 'api-key')
    return {
      label: account.upstream?.hasApiKey ? 'API Key' : '待补填 API 密钥',
      detail: account.upstream?.baseUrl ?? '直接连接上游',
      tone: !account.upstream?.hasApiKey || access?.tone === 'critical' ? 'neutral' : 'success',
    };
  if (account.source === 'native-config')
    return {
      label: '本机 Codex 配置',
      detail: policy?.route ? nativeAuthLabel(policy.route.auth) : '自动识别本机提供方与凭证',
      tone: 'neutral',
    };
  if (account.source === 'shared-desktop')
    return { label: '桌面登录', detail: '仅用于本机调试', tone: 'neutral' };
  if (access?.tone === 'critical')
    return { label: '登录待确认', detail: access.detail, tone: 'neutral' };
  if (account.account)
    return { label: '已登录', detail: account.account.email ?? '独立账户已登录', tone: 'success' };
  if (account.credentialSource)
    return {
      label: '已配置凭据',
      detail: credentialNames[account.credentialSource],
      tone: 'success',
    };
  return { label: '未登录', detail: '登录或导入凭据后，可启用接入', tone: 'neutral' };
}

function runtimeStatus(account: Account, policy?: AccountPolicy): Status {
  if (account.source === 'api-key')
    return {
      label: policy?.active ? '请求执行中' : account.upstream?.hasApiKey ? '直连就绪' : '待配置',
      detail: account.upstream?.transport === 'ws-first' ? 'WS 优先' : 'HTTP / SSE',
      tone: 'neutral',
    };
  if (account.state === 'generating')
    return {
      label: '请求执行中',
      detail:
        policy?.enabled === false
          ? '当前任务完成后停止实例'
          : `${policy?.active || 1} 个任务正在运行`,
      tone: 'blue',
    };
  if (account.state === 'starting')
    return { label: '操作中', detail: '等待实例完成操作', tone: 'blue' };
  if (account.state === 'unavailable' || account.state === 'disconnected')
    return {
      label: '状态异常',
      detail: account.state === 'unavailable' ? '无法读取实例状态，请刷新重试' : '原生进程已断开',
      tone: 'warning',
    };
  if (account.pid) return { label: '运行中', detail: `PID ${account.pid}`, tone: 'success' };
  return policy?.route && policy.enabled
    ? { label: '待命', detail: '收到请求时自动启动', tone: 'neutral' }
    : { label: '未启动', detail: '启用账户后自动启动一个实例', tone: 'neutral' };
}

export function StatusBadge({ status, ariaLabel }: { status: Status; ariaLabel?: string }) {
  const Icon =
    status.tone === 'critical'
      ? CircleAlert
      : status.tone === 'temporary'
        ? TriangleAlert
        : status.tone === 'caution'
          ? Info
          : null;
  return (
    <span className={`badge ${status.tone}`} aria-label={ariaLabel} title={status.detail}>
      {Icon ? (
        <Icon size={14} aria-hidden="true" />
      ) : (
        <span className="status-dot" aria-hidden="true" />
      )}
      {status.label}
    </span>
  );
}

export function AccountSummary({
  account,
  policy,
  group,
}: {
  account: Account;
  policy?: AccountPolicy;
  group?: Group;
}) {
  const access = accountStatus(account, policy, group);
  const login = loginStatus(account, policy, access);
  const runtime = runtimeStatus(account, policy);
  if (account.source === 'native-config')
    return (
      <div className="native-status-strip" aria-label="账户状态">
        {(
          [
            ['账户状态', access],
            ['实例运行', runtime],
          ] as const
        ).map(([label, status]) => (
          <div key={label} className="native-status-item">
            <div>
              <span>{label}</span>
              <StatusBadge status={status} />
            </div>
            <small>{status.detail}</small>
          </div>
        ))}
      </div>
    );
  const statuses = [
    ['登录与凭据', login],
    [account.source === 'api-key' ? '上游连接' : '实例运行', runtime],
    ['账户状态', access],
  ] as const;
  const nextStep =
    login.label === '未登录'
      ? { message: '先完成登录或导入凭据，再启用账户。', label: '去登录', section: 'login' }
      : ['未启用', '已停用'].includes(access.label)
        ? { message: '凭据已就绪，下一步启用账户。', label: '去启用账户', section: 'access' }
        : null;
  return (
    <div className="account-detail-summary">
      <div className="account-summary-grid">
        {statuses.map(([label, status]) => {
          const action =
            label === '登录与凭据' && status.label === '未登录'
              ? { label: '去登录', section: 'login' }
              : label === '账户状态' && ['未启用', '已停用'].includes(status.label)
                ? { label: '去启用', section: 'access' }
                : null;
          return (
            <div key={label} className="account-summary-item">
              <span>{label}</span>
              <StatusBadge status={status} />
              <small>{status.detail}</small>
              {action ? (
                <a
                  className="account-summary-action"
                  href={accountSettingsUrl(account, action.section)}
                >
                  {action.label}
                  <ArrowRight size={13} aria-hidden="true" />
                </a>
              ) : null}
            </div>
          );
        })}
      </div>
      {nextStep ? (
        <div className="account-next-step">
          <span className="account-next-step-label">下一步</span>
          <span>{nextStep.message}</span>
          <a
            className="account-summary-action"
            href={accountSettingsUrl(account, nextStep.section)}
          >
            {nextStep.label}
            <ArrowRight size={13} aria-hidden="true" />
          </a>
        </div>
      ) : null}
    </div>
  );
}
