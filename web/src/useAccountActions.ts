import { useRef, useState } from 'react';
import { api, type Account, type AccountOverview, type AccountPolicy } from './api';
import { useToast } from './Toast';

type AccountUpdate =
  | { action: 'enable' | 'disable' }
  | { action: 'group'; groupIds: string[]; revision: number }
  | { action: 'concurrency'; maxConcurrency: number };
export type AccountAction = AccountUpdate['action'];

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
  const run = async (account: Account, update: AccountUpdate) => {
    if (inFlight.current || disabled) return false;
    const policy = policies.get(account.id);
    if (!policy || policy.deleting || !operations.storageHealthy || operations.draining)
      return false;
    const { action: kind } = update;
    const isPolicy = kind === 'group' || kind === 'concurrency';
    const groupIds = kind === 'group' ? update.groupIds : policy.groupIds;
    const nextGroups = operations.groups.filter((group) => groupIds.includes(group.id));
    if (isPolicy && !nextGroups.length) return false;
    const maxConcurrency = kind === 'concurrency' ? update.maxConcurrency : policy.maxConcurrency;
    inFlight.current = true;
    setPending({ id: account.id, action: kind });
    let succeeded = false;
    try {
      const result = await api<{ warning?: string }>(
        token,
        `/accounts/${account.id}/${isPolicy ? 'policy' : 'activation'}`,
        isPolicy
          ? {
              revision: kind === 'group' ? update.revision : operations.revision,
              groupIds,
              enabled: policy.enabled,
              maxConcurrency,
            }
          : { revision: operations.revision, enabled: kind === 'enable' },
      );
      succeeded = true;
      const messages = {
        enable: '账户已启用，正在自动启动一个实例。',
        disable: '账户已停用，不再接收新请求；当前任务完成后自动停止实例。',
        concurrency: `账户并发上限已调整为 ${maxConcurrency}。`,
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
