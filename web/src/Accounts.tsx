import { AccountPolicyCells } from './AccountPolicyCells';
import { accountGroupIds, availableAccountGroup } from './accountMembership';
import { useToast } from './Toast';
import { useEffect, useId, useRef, useState } from 'react';
import {
  ChevronDown,
  LoaderCircle,
  Search,
  Settings2,
  ShieldCheck,
  TriangleAlert,
  Users,
} from 'lucide-react';
import type { AccountQuota, AccountOverview } from './api';
import { CreateAccount } from './CreateAccount';
import { DeleteAccount } from './DeleteAccount';
import { AccountGrip, useAccountOrder } from './AccountOrder';
import { useQueryState } from './navigation';
import { accountStatus, hasCredentials, hasProcess, isAccountAlert } from './accountStatus';
import { AccountInsights, useAccountMetrics, timestamp } from './AccountInsights';
import { TokenCount } from './TokenCount';
import './account-management.css';
import { AccountQuotaCell, useQuotaClock } from './AccountQuota';
import { AccountSubscription, isApiAccount } from './AccountSubscription';
import { AccountBatch } from './AccountBatch';
import { AccountImport } from './AccountImport';
import './account-proxy-summary.css';
import { ModelTraceDialog } from './ModelTrace';
import { AccountTestChatButton } from './AccountTestChat';

import { accountProxyLabel, accountSettingsUrl, StatusBadge, loginStatus } from './AccountSummary';
import { useAccountActions } from './useAccountActions';

export { AccountSummary, accountProxyLabel, accountSettingsUrl } from './AccountSummary';

export function Accounts({
  data,
  token,
  disabled,
  reload,
  onQuotaChange,
}: {
  data: AccountOverview;
  token: string;
  disabled: boolean;
  reload: () => Promise<void>;
  onQuotaChange: (id: string, quota: AccountQuota) => void;
}) {
  const prefix = useId();
  const [query, setQuery] = useQueryState('q', '');
  const [filter, setFilter] = useQueryState('state', 'all');
  const [groupFilter, setGroupFilter] = useQueryState('groupId', '');
  const [expanded, setExpanded] = useQueryState('expanded', '');
  const [metricsVersion, setMetricsVersion] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  const refreshInFlight = useRef(false);
  const [selected, setSelected] = useState<string[]>([]);
  useEffect(() => setSelected([]), [query, filter, groupFilter]);
  const metrics = useAccountMetrics(token, '', 0);
  const notify = useToast();
  const policies = new Map(data.operations.accounts.map((policy) => [policy.id, policy]));
  const { pending, run } = useAccountActions(token, data.operations, policies, disabled, reload);
  const groups = new Map(data.operations.groups.map((group) => [group.id, group]));
  const pool = data.accounts.filter((account) => account.source !== 'shared-desktop');
  const { sortedAccounts, move } = useAccountOrder(pool);
  const term = query.trim().toLocaleLowerCase();
  const scoped = sortedAccounts.filter((account) => {
    const policy = policies.get(account.id);
    const text = [
      account.name,
      account.note,
      account.email,
      account.id,
      account.account?.email,
      ...accountGroupIds(policy).map((id) => groups.get(id)?.name),
    ]
      .filter(Boolean)
      .join(' ')
      .toLocaleLowerCase();
    return (
      (!term || text.includes(term)) &&
      (!groupFilter || accountGroupIds(policy).includes(groupFilter))
    );
  });
  const statuses = new Map(
    scoped.map((account) => {
      const policy = policies.get(account.id);
      return [
        account.id,
        accountStatus(account, policy, availableAccountGroup(policy, data.operations.groups)),
      ];
    }),
  );
  const [traceId, setTraceId] = useState('');
  const tracePolicy = policies.get(traceId);
  const alert = (id: string) =>
    isAccountAlert(statuses.get(id)!) || !!policies.get(id)?.modelTrace?.report?.warnings.length;
  const alertCount = scoped.filter((account) => alert(account.id)).length;
  const visible = scoped.filter((account) => {
    const status = statuses.get(account.id)!;
    return (
      filter === 'all' ||
      filter === status.category ||
      (filter === 'alerts' && alert(account.id)) ||
      (filter === 'enabled' && status.category === 'available') ||
      (filter === 'running' && hasProcess(account)) ||
      (filter === 'unconfigured' && !policies.get(account.id)?.route)
    );
  });
  const metricsById = new Map(metrics.data?.accounts.map((row) => [row.id, row]));
  const quotaNow = useQuotaClock(visible.map((account) => policies.get(account.id)?.quota));
  const selectedIds = new Set(selected);
  const visibleIds = new Set(visible.map((account) => account.id));
  const selectedVisible = selected.filter((id) => visibleIds.has(id));
  // A recovering account can leave the filtered list between overview refreshes.
  useEffect(() => {
    if (selectedVisible.length !== selected.length) {
      setSelected((ids) => ids.filter((id) => visibleIds.has(id)));
    }
  }, [selectedVisible.length, selected.length, visibleIds]);
  const selectAll = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (selectAll.current)
      selectAll.current.indeterminate =
        selectedVisible.length > 0 && selectedVisible.length < visible.length;
  }, [selectedVisible.length, visible.length]);
  const busy = disabled || !!pending;
  useEffect(() => {
    if (location.hash.startsWith('#account-'))
      document.getElementById(location.hash.slice(1))?.focus();
  }, []);

  const refreshAccounts = async () => {
    if (refreshInFlight.current || busy) return;
    refreshInFlight.current = true;
    setRefreshing(true);
    setMetricsVersion((value) => value + 1);
    try {
      const [overview, usage] = await Promise.allSettled([reload(), metrics.reload()]);
      const failures = [
        overview.status === 'rejected'
          ? `账号状态读取失败${overview.reason instanceof Error ? `（${overview.reason.message}）` : ''}`
          : '',
        usage.status === 'rejected' || !usage.value ? '今日用量读取失败' : '',
      ].filter(Boolean);
      if (failures.length) notify(`账号数据刷新未完成：${failures.join('；')}。请重试。`, 'error');
      else notify('账号数据已刷新。', 'success');
    } finally {
      refreshInFlight.current = false;
      setRefreshing(false);
    }
  };

  return (
    <div className="account-list-page">
      <section className="panel account-console" aria-labelledby={`${prefix}-title`}>
        <h2 id={`${prefix}-title`} className="visually-hidden">
          账户列表
        </h2>
        <div className="account-console-toolbar">
          <label className="account-search">
            <Search size={17} aria-hidden="true" />
            <span className="sr-only">搜索账户</span>
            <input
              type="search"
              placeholder="搜索名称、备注、邮箱或分组"
              value={query}
              onChange={(event) => {
                setQuery(event.target.value);
              }}
              disabled={!!pending}
            />
          </label>
          <label className="account-filter-select">
            <span className="visually-hidden">筛选账户状态</span>
            <select
              aria-label="筛选账户状态"
              value={filter}
              onChange={(event) => {
                setFilter(event.target.value);
              }}
            >
              {[
                ['all', '全部状态'],
                ['alerts', '异常账户'],
                ['available', '可调度'],
                ['limited', '暂时受限'],
                ['pending', '待处理'],
                ['disabled', '已停用'],
                ['paused', '分组已暂停'],
                ['unconfigured', '待配置'],
                ['running', '运行中'],
              ].map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <label className="account-filter-select">
            <span className="visually-hidden">筛选所属分组</span>
            <select
              aria-label="筛选所属分组"
              value={groupFilter}
              onChange={(event) => {
                setGroupFilter(event.target.value);
              }}
            >
              <option value="">全部分组</option>
              {data.operations.groups.map((group) => (
                <option key={group.id} value={group.id}>
                  {group.name}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            className="account-alert-filter"
            aria-pressed={filter === 'alerts'}
            disabled={alertCount === 0 && filter !== 'alerts'}
            onClick={() => setFilter(filter === 'alerts' ? 'all' : 'alerts')}
          >
            <TriangleAlert size={15} aria-hidden="true" />
            异常账户 <strong>{alertCount}</strong>
          </button>
          {!selectedVisible.length ? (
            <div className="account-list-count" role="status" aria-atomic="true">
              <span>显示 {visible.length} 个账户</span>
            </div>
          ) : null}
          <AccountBatch
            token={token}
            accounts={pool}
            operations={data.operations}
            selected={selectedVisible}
            clear={() => setSelected([])}
            reload={reload}
            disabled={busy || data.operations.draining}
          />
          <div className="account-heading-actions">
            <button
              type="button"
              className="text-button account-refresh-button"
              disabled={busy || refreshing}
              aria-busy={refreshing}
              onClick={() => void refreshAccounts()}
            >
              {refreshing ? <LoaderCircle size={15} className="spin" aria-hidden="true" /> : null}
              {refreshing ? '正在刷新账号数据…' : '刷新账号数据'}
            </button>
            <AccountImport
              token={token}
              operations={data.operations}
              disabled={busy || data.operations.draining || !data.operations.storageHealthy}
              reload={reload}
            />
            <CreateAccount
              token={token}
              disabled={busy || data.operations.draining}
              operations={data.operations}
              accounts={data.accounts}
              onChange={reload}
            />
          </div>
          {query || filter !== 'all' || groupFilter ? (
            <button
              className="text-button"
              onClick={() => {
                setQuery('');
                setFilter('all');
                setGroupFilter('');
              }}
            >
              清除筛选
            </button>
          ) : null}
        </div>
        {data.accounts.length ? (
          <>
            {metrics.error ? (
              <p className="message error" role="alert">
                {metrics.error}
              </p>
            ) : null}
            <div className="account-column-headings">
              <label className="account-select-heading">
                <input
                  ref={selectAll}
                  type="checkbox"
                  aria-label="选择所有匹配账户"
                  disabled={!visible.length}
                  checked={visible.length > 0 && selectedVisible.length === visible.length}
                  onChange={(event) => {
                    setSelected(event.target.checked ? visible.map((account) => account.id) : []);
                  }}
                />
                <span>账户</span>
              </label>
              <span>周期用量</span>
              <span>订阅</span>
              <span>所属分组</span>
              <span>接入状态</span>
              <span>账户并发</span>
              <span>今日 Token</span>
              <span>操作</span>
            </div>
            <ul className="account-console-list">
              {visible.map((account, index) => {
                const policy = policies.get(account.id);
                const status = statuses.get(account.id)!;
                const login = loginStatus(account, policy, status);
                const recoveryLimit =
                  policy?.health?.state === 'available' ? policy.health.recoveryConcurrency : null;
                const metric = metricsById.get(account.id);
                const desktop = account.source === 'shared-desktop';
                const ownPending = pending?.id === account.id ? pending.action : null;
                const isExpanded = expanded === account.id;
                const detailsLabel = isExpanded ? '收起详情' : '展开详情';
                const unavailable = busy || data.operations.draining || !!policy?.deleting;
                return (
                  <li key={account.id} data-account-id={account.id}>
                    <article
                      className="account-console-row"
                      id={`account-${account.id}`}
                      tabIndex={-1}
                      aria-labelledby={`${prefix}-${account.id}`}
                      aria-busy={!!ownPending}
                    >
                      <div className="account-identity">
                        <div className="account-row-controls">
                          <input
                            className="account-selection"
                            type="checkbox"
                            aria-label={`选择账号：${account.name}`}
                            checked={selectedIds.has(account.id)}
                            onChange={(event) =>
                              setSelected((old) =>
                                event.target.checked
                                  ? [...old, account.id]
                                  : old.filter((id) => id !== account.id),
                              )
                            }
                          />
                          <AccountGrip
                            account={account}
                            index={index}
                            visible={visible}
                            move={move}
                          />
                        </div>
                        <div className="account-identity-body">
                          <div className="account-name-line">
                            <h3 id={`${prefix}-${account.id}`}>
                              <a href={accountSettingsUrl(account)} title={account.name}>
                                {account.name}
                              </a>
                            </h3>
                            <StatusBadge status={login} />
                          </div>
                          <div className="account-identity-meta">
                            {account.email || hasCredentials(account) ? (
                              <span className="account-email" title={account.email ?? login.detail}>
                                {account.email ?? login.detail}
                              </span>
                            ) : (
                              <code title={account.id}>{account.id.slice(0, 8)}</code>
                            )}
                          </div>
                          {account.clients?.length ? (
                            <div className="account-identity-meta">
                              <span>
                                {[
                                  ...new Set(
                                    account.clients.map(
                                      (client) =>
                                        `${client.clientInfo.name} ${client.clientInfo.version}`,
                                    ),
                                  ),
                                ].join(' / ')}
                              </span>
                            </div>
                          ) : null}
                        </div>
                      </div>
                      <div
                        className="account-control-cell account-quota-cell"
                        aria-label={`${account.name}的周期用量`}
                      >
                        <span className="account-column-label">周期用量</span>
                        <AccountQuotaCell
                          siwc={account.source === 'siwc'}
                          now={quotaNow}
                          id={account.id}
                          token={token}
                          configured={!!policy?.route}
                          quota={policy?.quota}
                          apiAccount={isApiAccount(account, policy)}
                          onQuotaChange={(quota) => onQuotaChange(account.id, quota)}
                        />
                      </div>
                      <div
                        className="account-control-cell account-subscription-cell"
                        aria-label={`${account.name}的订阅类型`}
                      >
                        <span className="account-column-label">订阅</span>
                        <AccountSubscription
                          key={`${account.id}:${policy?.route?.auth}:${policy?.route?.baseUrl}`}
                          account={account}
                          policy={policy}
                          token={token}
                          reload={reload}
                        />
                      </div>

                      <AccountPolicyCells
                        account={account}
                        status={status}
                        policy={policy}
                        data={data}
                        prefix={prefix}
                        unavailable={unavailable}
                        ownPending={ownPending}
                        openTrace={() => setTraceId(account.id)}
                        run={run}
                      />
                      <div className="account-control-cell account-concurrency-cell">
                        <span className="account-column-label">账户并发</span>
                        {policy && !desktop ? (
                          <>
                            <strong>
                              {policy.active}
                              <span> / {recoveryLimit ?? policy.maxConcurrency}</span>
                            </strong>
                            <p>
                              {policy.queued
                                ? `${policy.queued} 个请求排队`
                                : recoveryLimit != null
                                  ? `恢复中，配置上限 ${policy.maxConcurrency}`
                                  : policy.active >= policy.maxConcurrency
                                    ? '并发已满'
                                    : '可调整上限'}
                            </p>
                          </>
                        ) : (
                          <p>仅用于调试</p>
                        )}
                      </div>
                      <div className="account-control-cell account-usage-cell">
                        <span className="account-column-label">今日 Token</span>
                        <strong>
                          <TokenCount value={metric?.totalTokens} />
                        </strong>
                        <p title={`保留 ${data.operations.retentionDays} 天内的最后一次推理`}>
                          {timestamp(metric?.lastUsedAt)}
                        </p>
                      </div>
                      <div className="account-row-actions" aria-label={`${account.name}的操作`}>
                        {!desktop && policy ? (
                          <AccountTestChatButton
                            iconOnly
                            account={account}
                            policy={policy}
                            proxy={accountProxyLabel(policy, data.automaticProxy)}
                            token={token}
                            disabled={unavailable || !data.operations.storageHealthy}
                          />
                        ) : null}
                        {!desktop && policy ? (
                          <DeleteAccount
                            iconOnly
                            token={token}
                            account={policy}
                            revision={data.operations.revision}
                            disabled={busy || data.operations.draining}
                            onChange={() => {
                              void reload().catch(() =>
                                notify('账户状态刷新失败，请点击“刷新状态”重试。', 'error'),
                              );
                            }}
                          />
                        ) : null}
                        <a
                          className="account-icon-button account-settings-link"
                          title="账户设置"
                          href={accountSettingsUrl(account)}
                          aria-label={`账户设置：${account.name}`}
                        >
                          <Settings2 size={18} aria-hidden="true" />
                        </a>
                        <button
                          type="button"
                          className="account-icon-button"
                          title={detailsLabel}
                          aria-label={`${detailsLabel}：${account.name}`}
                          aria-expanded={isExpanded}
                          aria-controls={`insights-${account.id}`}
                          onClick={() => setExpanded(isExpanded ? '' : account.id)}
                        >
                          <ChevronDown size={18} aria-hidden="true" />
                        </button>
                      </div>
                    </article>
                    {isExpanded ? (
                      <div id={`insights-${account.id}`}>
                        <AccountInsights
                          status={status}
                          account={account}
                          policy={policy}
                          token={token}
                          refresh={metricsVersion}
                          retentionDays={data.operations.retentionDays}
                          onQuotaChange={(quota) => onQuotaChange(account.id, quota)}
                        />
                      </div>
                    ) : null}
                  </li>
                );
              })}
            </ul>
            {!visible.length ? (
              <div className="account-no-results">
                <Search size={24} aria-hidden="true" />
                <h3>{filter === 'alerts' ? '当前范围内没有异常账户' : '没有匹配的账户'}</h3>
                {filter !== 'alerts' ? <p>试试其他名称、邮箱或分组。</p> : null}
                <button
                  className="button secondary"
                  onClick={() => {
                    setQuery('');
                    setFilter('all');
                    setGroupFilter('');
                  }}
                >
                  清除筛选
                </button>
              </div>
            ) : null}
          </>
        ) : (
          <div className="empty-state">
            <div className="empty-icon">
              <Users size={31} aria-hidden="true" />
            </div>
            <h3>添加第一个账户</h3>
            <p>点击“添加账户”，使用本机 Codex 一键连接，或登录其他账户、导入凭据。</p>
          </div>
        )}
        <div className="account-console-foot">
          <ShieldCheck size={15} aria-hidden="true" />
          <p>
            启用账户即可接收请求。停用后不再接收新请求，当前任务完成后自动停止。
            {data.operations.modelTrace.schedule.enabled
              ? '已开启自动降智检测，账户启动后会依次发送 3 个请求，消耗上游额度。并发已满时顺延。'
              : null}
          </p>
        </div>
      </section>
      {tracePolicy ? (
        <ModelTraceDialog
          policy={tracePolicy}
          config={data.operations.modelTrace}
          disabled={
            busy ||
            data.operations.draining ||
            !data.operations.storageHealthy ||
            !!tracePolicy.deleting
          }
          token={token}
          reload={reload}
          close={() => setTraceId('')}
        />
      ) : null}
    </div>
  );
}
