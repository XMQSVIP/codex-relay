import { LoaderCircle } from 'lucide-react';
import type { Account, AccountPolicy, AccountOverview } from './api';
import { accountGroupIds, availableAccountGroup } from './accountMembership';
import { accountStatus, hasCredentials, hasProcess } from './accountStatus';
import { AccountGroupControl } from './AccountGroups';
import { AccountActivationHelp, AccountActivationSwitch } from './AccountActivationSwitch';
import { StatusBadge, accountSettingsUrl, accountProxyLabel, type Status } from './AccountSummary';
import type { AccountAction, useAccountActions } from './useAccountActions';
import { proxyStatusLabel } from './ProxySettings';

export function AccountPolicyCells({
  account,
  policy,
  data,
  prefix,
  unavailable,
  ownPending,
  run,
}: {
  account: Account;
  policy?: AccountPolicy;
  data: Pick<AccountOverview, 'operations' | 'automaticProxy' | 'installationReady'>;
  prefix: string;
  unavailable: boolean;
  ownPending: AccountAction | null;
  run: ReturnType<typeof useAccountActions>['run'];
}) {
  const group = availableAccountGroup(policy, data.operations.groups);
  const desktop = account.source === 'shared-desktop';
  const live = hasProcess(account);
  const working = !!policy?.active || !!policy?.queued || account.state === 'starting';
  const canStart = !working && data.operations.storageHealthy;
  const accountEnabled = !!policy?.route && policy.enabled;
  const canEnable =
    account.source === 'api-key'
      ? !!account.upstream?.hasApiKey
      : !!policy?.route || (canStart && hasCredentials(account));
  const accessPending = ownPending === 'enable' || ownPending === 'disable' ? ownPending : null;
  const access: Status =
    accessPending === 'enable'
      ? { label: '启用中', detail: '正在启用账户，请稍候', tone: 'blue' }
      : accessPending === 'disable'
        ? { label: '停用中', detail: '正在停用账户，请稍候', tone: 'blue' }
        : accountStatus(account, policy, group);
  const hintId =
    access.label === '可调度' || access.label === '已停用'
      ? undefined
      : `${prefix}-${account.id}-activation-hint`;
  return (
    <>
      <div className="account-group-cell">
        <span className="account-column-label">所属分组</span>
        {!desktop && policy ? (
          <div className="account-group-control">
            <AccountGroupControl
              name={account.name}
              groups={data.operations.groups}
              value={accountGroupIds(policy)}
              revision={data.operations.revision}
              disabled={unavailable || working || !data.operations.storageHealthy}
              busy={ownPending === 'group'}
              save={(groupIds, revision) =>
                run(account, 'group', {
                  groupIds,
                  revision,
                  enabled: policy.enabled,
                  maxConcurrency: policy.maxConcurrency,
                })
              }
            />
            {ownPending === 'group' ? (
              <LoaderCircle size={14} className="spin" aria-label="正在保存分组" />
            ) : null}
            {working ? (
              <span className="account-group-hint" id={`${prefix}-${account.id}-group-hint`}>
                请求结束后可更改分组
              </span>
            ) : null}
          </div>
        ) : null}
        {desktop || !policy ? <span className="helper">—</span> : null}
      </div>
      <div className="account-control-cell account-runtime-cell">
        <span className="account-column-label">接入状态</span>
        <StatusBadge status={access} />
        {!desktop ? (
          <AccountActivationSwitch
            name={account.name}
            enabled={accountEnabled}
            pending={accessPending}
            disabled={
              unavailable ||
              !policy ||
              !data.operations.storageHealthy ||
              (!accountEnabled && !canEnable)
            }
            describedBy={hintId}
            onChange={(value) => void run(account, value ? 'enable' : 'disable')}
          />
        ) : null}
        <AccountActivationHelp
          account={account}
          configured={!!policy?.route}
          installationReady={data.installationReady}
        />
        {hintId ? <p id={hintId}>{access.detail}</p> : null}
        {!desktop && policy ? (
          <a
            className="account-action-hint account-proxy-summary"
            href={`${accountSettingsUrl(account, 'access')}#account-proxy`}
            aria-label={`${account.name}的代理设置`}
            title={accountProxyLabel(policy, data.automaticProxy)}
          >
            代理：{accountProxyLabel(policy, data.automaticProxy)}
            {policy.proxyStatus && policy.proxyStatus.state !== 'applied'
              ? ` · ${proxyStatusLabel[policy.proxyStatus.state]}`
              : ''}
          </a>
        ) : null}
        {!desktop &&
        account.source !== 'api-key' &&
        !!policy?.route &&
        !live &&
        !data.installationReady ? (
          <a href="?view=settings&tab=diagnostics" className="account-action-hint">
            查看原生运行环境
          </a>
        ) : null}
      </div>
    </>
  );
}
