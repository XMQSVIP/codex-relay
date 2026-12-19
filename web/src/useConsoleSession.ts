import { useCallback, useEffect, useRef, useState } from 'react';
import { pollWhileVisible } from './pollWhileVisible';
import { api, ApiError, initialToken } from './api';
import type { AccountQuota, AdminSession, ConsoleOverview, ConsoleView } from './api';

export function useConsoleSession(stopAccepted: boolean, view: ConsoleView) {
  const [token, setToken] = useState(initialToken);
  const [requiresToken, setRequiresToken] = useState<boolean | null>(null);
  const [session, setSession] = useState<AdminSession | null>(null);
  const [sessionError, setSessionError] = useState('');
  const [sessionAttempt, setSessionAttempt] = useState(0);
  const [snapshot, setData] = useState<ConsoleOverview | null>(null);
  // These two tabs share an editor and connection examples. Keep them mounted
  // across tab changes, but never reuse a menu payload on an unrelated page.
  const switchingKeyTabs = (view === 'keys' || view === 'guide') &&
    (snapshot?.view === 'keys' || snapshot?.view === 'guide');
  const data = snapshot?.view === view || switchingKeyTabs ? snapshot : null;
  const manualRead = useRef<() => Promise<void>>(async () => {});
  const [connectionError, setConnectionError] = useState('');
  const [pending, setPending] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  const reload = useCallback(() => { setRefreshing(true); setRefresh(value => value + 1); }, []);
  const refreshAccounts = useCallback(() => manualRead.current(), []);
  const updateAccountQuota = useCallback((id: string, quota: AccountQuota) => {
    setData(previous => previous?.view === 'accounts' ? { ...previous, operations: { ...previous.operations, accounts: previous.operations.accounts.map(account => account.id === id ? { ...account, quota } : account) } } : previous);
  }, []);
  useEffect(() => {
    const controller = new AbortController();
    setSessionError('');
    void api<AdminSession>('', '/session', undefined, controller.signal).then(session => {
      if (controller.signal.aborted) return;
      if (typeof session.requiresToken !== 'boolean' || typeof session.passwordEnabled !== 'boolean' || typeof session.authenticated !== 'boolean') throw new Error('无法读取后台登录方式，请确认前后端版本一致。');
      if (!session.requiresToken) {
        setToken('');
        try { sessionStorage.removeItem('bridge-admin'); } catch { /* Storage may be unavailable. */ }
      }
      setRequiresToken(session.requiresToken);
      setSession(session);
    }).catch(cause => {
      if (!controller.signal.aborted) setSessionError(cause instanceof Error ? cause.message : '无法连接本机服务');
    });
    return () => controller.abort();
  }, [sessionAttempt]);
  const recheckSession = useCallback(() => {
    setData(null); setSession(null); setRequiresToken(null); setSessionAttempt(value => value + 1);
  }, []);
  useEffect(() => {
    window.addEventListener('bridge-auth-required', recheckSession);
    return () => window.removeEventListener('bridge-auth-required', recheckSession);
  }, [recheckSession]);
  useEffect(() => {
    if (stopAccepted || requiresToken === null || requiresToken && !token || !session?.authenticated) return;
    const controller = new AbortController();
    let request: AbortController | undefined;
    const load = async (manual: boolean) => {
      request?.abort();
      request = new AbortController();
      const { signal } = request;
      try {
        const next = await api<ConsoleOverview>(token, '/overview?view=' + view, undefined, signal);
        if (next.view !== view) throw new Error('管理台数据与当前页面不匹配，请刷新页面。');
        if (!signal.aborted) { setData(next); setConnectionError(''); }
      }
      catch (error) {
        if (!signal.aborted) {
          // Account actions display their own failure and retry controls.
          if (manual) return error;
          setConnectionError(error instanceof Error ? error.message : '无法连接本机服务');
          if (error instanceof ApiError && error.code === 'UNAUTHORIZED') {
            try { sessionStorage.removeItem('bridge-admin'); } catch { /* Memory-only session. */ }
            setToken(''); setData(null); setRequiresToken(null); setSessionAttempt(value => value + 1);
          }
        }
      }
      finally { if (!signal.aborted) setRefreshing(false); }
    };
    const read = pollWhileVisible(load, 4000, controller.signal);
    manualRead.current = async () => {
      const error = await read();
      if (error) throw error;
    };
    return () => {
      controller.abort();
      request?.abort();
      manualRead.current = async () => {};
    };
  }, [token, requiresToken, session?.authenticated, refresh, stopAccepted, view]);

  return { token, setToken, requiresToken, session, setSession, sessionError, setSessionAttempt, snapshot, data, connectionError, setConnectionError, pending, setPending, refresh, refreshing, reload, refreshAccounts, updateAccountQuota, recheckSession };
}
