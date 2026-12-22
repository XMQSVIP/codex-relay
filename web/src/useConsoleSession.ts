import { useCallback, useEffect, useRef, useState } from 'react';
import { pollWhileVisible } from './pollWhileVisible';
import { api, ApiError, initialToken, watchResource } from './api';
import type { AccountQuota, AdminSession, ConsoleOverview, ConsoleView } from './api';

export function useConsoleSession(
  stopAccepted: boolean,
  view: ConsoleView,
  accountId: string | null,
) {
  const [token, setToken] = useState(initialToken);
  const [requiresToken, setRequiresToken] = useState<boolean | null>(null);
  const [session, setSession] = useState<AdminSession | null>(null);
  const [sessionError, setSessionError] = useState('');
  const [sessionAttempt, setSessionAttempt] = useState(0);
  const [snapshot, setData] = useState<ConsoleOverview | null>(null);
  // These two tabs share an editor and connection examples. Keep them mounted
  // across tab changes, but never reuse a menu payload on an unrelated page.
  const switchingKeyTabs =
    (view === 'keys' || view === 'guide') &&
    (snapshot?.view === 'keys' || snapshot?.view === 'guide');
  const [loadedAccount, setLoadedAccount] = useState<string | null>(null);
  const data =
    (snapshot?.view === view && (view !== 'accounts' || loadedAccount === accountId)) ||
    switchingKeyTabs
      ? snapshot
      : null;
  const quotaVersion = useRef(0);
  const manualRead = useRef<() => Promise<void>>(async () => {});
  const [connectionError, setConnectionError] = useState('');
  const [pending, setPending] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  const reload = useCallback(() => {
    setRefreshing(true);
    setRefresh((value) => value + 1);
  }, []);
  const refreshAccounts = useCallback(() => manualRead.current(), []);
  const updateAccountQuota = useCallback((id: string, quota: AccountQuota) => {
    quotaVersion.current++;
    setData((previous) =>
      previous?.view === 'accounts'
        ? {
            ...previous,
            operations: {
              ...previous.operations,
              accounts: previous.operations.accounts.map((account) =>
                account.id === id ? { ...account, quota } : account,
              ),
            },
          }
        : previous,
    );
  }, []);
  useEffect(() => {
    const controller = new AbortController();
    setSessionError('');
    void api<AdminSession>('', '/session', undefined, controller.signal)
      .then((session) => {
        if (controller.signal.aborted) return;
        if (
          typeof session.requiresToken !== 'boolean' ||
          typeof session.passwordEnabled !== 'boolean' ||
          typeof session.authenticated !== 'boolean'
        )
          throw new Error('无法读取后台登录方式，请确认前后端版本一致。');
        if (!session.requiresToken) {
          setToken('');
          try {
            sessionStorage.removeItem('bridge-admin');
          } catch {
            /* Storage may be unavailable. */
          }
        }
        setRequiresToken(session.requiresToken);
        setSession(session);
      })
      .catch((cause) => {
        if (!controller.signal.aborted)
          setSessionError(cause instanceof Error ? cause.message : '无法连接本机服务');
      });
    return () => controller.abort();
  }, [sessionAttempt]);
  const recheckSession = useCallback(() => {
    setData(null);
    setSession(null);
    setRequiresToken(null);
    setSessionAttempt((value) => value + 1);
  }, []);
  useEffect(() => {
    window.addEventListener('bridge-auth-required', recheckSession);
    return () => window.removeEventListener('bridge-auth-required', recheckSession);
  }, [recheckSession]);
  useEffect(() => {
    if (
      stopAccepted ||
      requiresToken === null ||
      (requiresToken && !token) ||
      !session?.authenticated
    )
      return;
    const controller = new AbortController();
    let request: AbortController | undefined;
    const filter =
      accountId && /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i.test(accountId)
        ? '&accountId=' + accountId
        : '';
    const readOverview = watchResource<ConsoleOverview>(token, '/overview?view=' + view + filter);
    let delay = 4000;
    let syncedQuotaVersion = quotaVersion.current;
    const load = async (manual: boolean) => {
      request?.abort();
      request = new AbortController();
      const { signal } = request;
      try {
        const version = quotaVersion.current;
        const next = await readOverview(signal, manual || version !== syncedQuotaVersion);
        if (signal.aborted) return;
        if (next !== undefined) {
          if (next.view !== view) throw new Error('管理台数据与当前页面不匹配，请刷新页面。');
          delay = next.view === 'queue' && next.operations.queued === 0 ? 2000 : 4000;
          // An older overview can arrive after an explicit quota read or reset.
          // Keep the local result and bypass this response's ETag on the next poll.
          if (view === 'accounts' && version !== quotaVersion.current) return;
          syncedQuotaVersion = version;
          setLoadedAccount(accountId);
          setData(next);
        }
        setConnectionError('');
      } catch (error) {
        if (!signal.aborted) {
          // Account actions display their own failure and retry controls.
          if (manual) return error;
          setConnectionError(error instanceof Error ? error.message : '无法连接本机服务');
          if (error instanceof ApiError && error.code === 'UNAUTHORIZED') {
            try {
              sessionStorage.removeItem('bridge-admin');
            } catch {
              /* Memory-only session. */
            }
            setToken('');
            setData(null);
            setRequiresToken(null);
            setSessionAttempt((value) => value + 1);
          }
        }
      } finally {
        if (!signal.aborted) setRefreshing(false);
      }
    };
    const read = pollWhileVisible(load, () => delay, controller.signal);
    manualRead.current = async () => {
      const error = await read();
      if (error) throw error;
    };
    return () => {
      controller.abort();
      request?.abort();
      manualRead.current = async () => {};
    };
  }, [token, requiresToken, session?.authenticated, refresh, stopAccepted, view, accountId]);

  return {
    token,
    setToken,
    requiresToken,
    session,
    setSession,
    sessionError,
    setSessionAttempt,
    snapshot,
    data,
    connectionError,
    setConnectionError,
    pending,
    setPending,
    refresh,
    refreshing,
    reload,
    refreshAccounts,
    updateAccountQuota,
    recheckSession,
  };
}
