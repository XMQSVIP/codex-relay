import { LoaderCircle } from 'lucide-react';
import type { Account, AccountPolicy, AccountOverview } from './api';
import { accountGroupIds } from './accountMembership';
import { type AccountStatus, hasCredentials, hasProcess } from './accountStatus';
import { ModelTraceButton } from './ModelTrace';
import { RecoveryCountdown } from './RecoveryCountdown';
import { AccountGroupControl } from './AccountGroups';
import { AccountConcurrencyControl } from './AccountScheduling';
import { AccountActivationHelp, AccountActivationSwitch } from './AccountActivationSwitch';
import { StatusBadge, accountSettingsUrl, accountProxyLabel, type Status } from './AccountSummary';
import type { AccountAction, useAccountActions } from './useAccountActions';
import { proxyStatusLabel } from './ProxySettings';

export function AccountPolicyCells({
  account,
  status,
  policy,
  data,
  prefix,
  unavailable,
  ownPending,
  openTrace,
  run,
}: {
  account: Account;
  status: AccountStatus;
  policy?: AccountPolicy;
  data: Pick<AccountOverview, 'operations' | 'automaticProxy' | 'installationReady'>;
  prefix: string;
  unavailable: boolean;
  ownPending: AccountAction | null;
  openTrace: () => void;
  run: ReturnType<typeof useAccountActions>['run'];
}) {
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
        : status;
  const hintId =
    access.label === '可调度' || access.label === '已停用'
      ? undefined
      : `${prefix}-${account.id}-activation-hint`;
  return (
    <>
      <div className="account-control-cell account-concurrency-cell">
        <span className="account-column-label">账户并发</span>
        {!desktop && policy ? (
          <AccountConcurrencyControl
            policy={policy}
            disabled={unavailable || !data.operations.storageHealthy}
            pending={ownPending === 'concurrency'}
            save={(maxConcurrency) => run(account, { action: 'concurrency', maxConcurrency })}
          />
        ) : (
          <p>仅用于调试</p>
        )}
      </div>
      <div className="account-group-cell">
        <span className="account-column-label">所属分组</span>
        {!desktop && policy ? (
          <div className="account-group-control">
            <AccountGroupControl
              name={account.name}
              groups={data.operations.groups}
              value={accountGroupIds(policy)}
              revision={data.operations.revision}
              disabled={unavailable || !data.operations.storageHealthy}
              busy={ownPending === 'group'}
              save={(groupIds, revision) => run(account, { action: 'group', groupIds, revision })}
            />
            {ownPending === 'group' ? (
              <LoaderCircle size={14} className="spin" aria-label="正在保存分组" />
            ) : null}
          </div>
        ) : null}
        {desktop || !policy ? <span className="helper">—</span> : null}
      </div>
      <div className="account-control-cell account-runtime-column">
        <div className="account-runtime-cell">
          <span className="account-column-label">运行状态</span>
          <StatusBadge status={access} />
          {!desktop && policy ? <ModelTraceButton policy={policy} open={openTrace} /> : null}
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
              onChange={(value) => void run(account, { action: value ? 'enable' : 'disable' })}
            />
          ) : null}
          <AccountActivationHelp
            account={account}
            configured={!!policy?.route}
            installationReady={data.installationReady}
          />
          {hintId ? (
            <p id={hintId}>
              {!accessPending && status.retryAt != null ? (
                <RecoveryCountdown retryAt={status.retryAt} />
              ) : (
                access.detail
              )}
            </p>
          ) : null}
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
      </div>
    </>
  );
}
