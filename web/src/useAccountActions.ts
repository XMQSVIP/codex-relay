import { useRef, useState } from 'react';
import { api, type Account, type AccountOverview, type AccountPolicy } from './api';
import { accountGroupIds, sameGroups } from './accountMembership';
import { useToast } from './Toast';

export type AccountAction = 'enable' | 'disable' | 'group';

// Keep one in-flight guard for the whole list, even while polling replaces the rows.
export function useAccountActions(
  token: string,
  operations: AccountOverview['operations'],
  policies: ReadonlyMap<string, AccountPolicy>,
  disabled: boolean,
  reload: () => Promise<void>,
) {
  const [pending, setPending] = useState<{
    id: string;
    action: AccountAction;
  } | null>(null);
  const notify = useToast();
  const inFlight = useRef(false);
  const run = async (
    account: Account,
    kind: AccountAction,
    values?: { groupIds: string[]; revision: number; enabled: boolean; maxConcurrency: number },
  ) => {
    const groupIds = values?.groupIds;
    if (inFlight.current || disabled) return false;
    const policy = policies.get(account.id);
    const nextGroups = operations.groups.filter((group) => groupIds?.includes(group.id));
    if (
      kind === 'group' &&
      (!policy ||
        !values ||
        !nextGroups.length ||
        policy.deleting ||
        !operations.storageHealthy ||
        operations.draining ||
        (!sameGroups(groupIds ?? [], accountGroupIds(policy)) && (policy.active || policy.queued)))
    )
      return false;
    inFlight.current = true;
    setPending({ id: account.id, action: kind });
    let succeeded = false;
    try {
      const isPolicy = kind === 'group';
      const result = await api<{ warning?: string }>(
        token,
        `/accounts/${account.id}/${isPolicy ? 'policy' : 'activation'}`,
        isPolicy
          ? { revision: operations.revision, ...values }
          : { revision: operations.revision, enabled: kind === 'enable' },
      );
      succeeded = true;
      const messages = {
        enable: '账户已启用，正在自动启动一个实例。',
        disable: '账户已停用，不再接收新请求；当前任务完成后自动停止实例。',
        group: `所属分组已保存为“${nextGroups.map((group) => group.name).join('、')}”。${nextGroups.every((group) => !group.enabled) ? '所选分组均已暂停，此账户暂不接收新请求。' : ''}`,
      };
      notify(
        `${account.name}：${result.warning ?? messages[kind]}`,
        result.warning ? 'error' : 'success',
      );
    } catch (error) {
      notify(
        error instanceof TypeError
          ? '无法连接服务，请检查连接后刷新状态。'
          : error instanceof Error
            ? error.message
            : '操作未完成，请重试。',
        'error',
      );
    }
    try {
      await reload();
    } catch {
      if (succeeded) notify('操作已完成，但状态刷新失败。请点击“刷新状态”重新读取。', 'error');
    } finally {
      inFlight.current = false;
      setPending(null);
    }
    return succeeded;
  };

  return { pending, run };
}
