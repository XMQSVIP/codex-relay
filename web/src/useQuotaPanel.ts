import { pollWhileVisible } from './pollWhileVisible';
import { useToast } from './Toast';
import { useEffect, useEffectEvent, useState } from 'react';
import { quotaFailure } from './quotaStatus';
import { api, ApiError } from './api';
import type { AccountQuota as Quota } from './api';

export type QuotaProps = {
  siwc?: boolean;
  id: string;
  token: string;
  quota?: Quota;
  configured: boolean;
  onQuotaChange?: (quota: Quota) => void;
};

export type QuotaPanelProps = QuotaProps & {
  resetControls?: boolean;
  onBusyChange?: (busy: boolean) => void;
};
function benefitStale(checkedAt?: number) {
  return checkedAt != null && Date.now() - checkedAt > 300_000;
}
type ResetAttempt = { context: string; idempotencyKey: string; creditId?: string | null };
type ResetAutomation = {
  enabled: boolean;
  revision: number;
  pendingRequest?: ResetAttempt | null;
  lastResult?: string | null;
};
function savedAttempt(id: string): ResetAttempt | null {
  try {
    const value = JSON.parse(sessionStorage.getItem(`quota-reset:${id}`) ?? 'null');
    return value && typeof value.context === 'string' && typeof value.idempotencyKey === 'string'
      ? value
      : null;
  } catch {
    return null;
  }
}

export function useQuotaPanel({
  id,
  token,
  quota,
  configured,
  onQuotaChange,
  resetControls = false,
  onBusyChange,
}: QuotaPanelProps) {
  const [latest, setLatest] = useState<Quota>();
  const [pending, setPending] = useState(resetControls && configured);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const value =
    latest &&
    (latest.lastAttemptAt ?? latest.checkedAt ?? 0) >=
      (quota?.lastAttemptAt ?? quota?.checkedAt ?? 0)
      ? latest
      : quota;
  const now = Date.now();
  const [confirmReset, setConfirmReset] = useState(false);
  const [resetPending, setResetPending] = useState(false);
  const [attempt, setAttempt] = useState<ResetAttempt | null>(() => savedAttempt(id));
  const [automation, setAutomation] = useState<ResetAutomation>();
  const [automationBusy, setAutomationBusy] = useState(false);
  const [automationError, setAutomationError] = useState(false);
  useEffect(() => {
    if (!resetControls) return;
    const controller = new AbortController();
    const read = async () => {
      try {
        const next = await api<ResetAutomation>(
          token,
          `/accounts/${id}/quota/reset/automation`,
          undefined,
          controller.signal,
        );
        if (!controller.signal.aborted) {
          setAutomation(next);
          setAutomationError(false);
        }
      } catch {
        if (!controller.signal.aborted) setAutomationError(true);
      }
    };
    pollWhileVisible(read, 15_000, controller.signal);
    return () => controller.abort();
  }, [id, token, resetControls]);
  useEffect(() => {
    onBusyChange?.(resetPending || automationBusy || pending);
  }, [resetPending, automationBusy, pending, onBusyChange]);
  const notify = useToast();
  const [selectedCard, setSelectedCard] = useState('');
  const hasCardDetails = value?.resetCredits?.credits != null;
  const cards = value?.resetCredits?.credits ?? [];
  const availableCards = cards.filter(
    (card) =>
      card.status === 'available' &&
      card.resetType === 'codexRateLimits' &&
      (card.expiresAt == null || card.expiresAt > now),
  );
  const cardId = hasCardDetails ? selectedCard || availableCards[0]?.id : undefined;
  const storedAttempt = automation?.pendingRequest ?? attempt;
  const retry = storedAttempt?.context === value?.resetContext ? storedAttempt : null;
  const canReset =
    configured &&
    !!automation &&
    !!value?.resetContext &&
    (retry ||
      (value.status === 'supported' &&
        !value.stale &&
        !benefitStale(value.resetCredits?.checkedAt) &&
        (value.resetCredits?.availableCount ?? 0) > 0));
  const refresh = async (signal?: AbortSignal) => {
    setPending(true);
    setRefreshError(null);
    try {
      const next = await api<Quota>(token, `/accounts/${id}/quota/refresh`, {}, signal);
      if (signal?.aborted) return;
      setLatest(next);
      onQuotaChange?.(next);
      const failure = quotaFailure(next);
      if (failure) notify(failure, 'error');
      else if (next.status !== 'supported' || next.stale)
        notify('尚未取得新的额度数据，请稍后再试。', 'info');
      else if ((next.resetCredits?.availableCount ?? 0) > 0 && next.resetCredits?.credits == null)
        notify('额度已读取，但暂未读到重置卡明细；请至少间隔 30 秒后重试。', 'info');
      else notify('上游额度已刷新。');
    } catch (cause) {
      if (signal?.aborted) return;
      const message =
        cause instanceof ApiError
          ? `${cause.message}（${cause.code}）`
          : '额度刷新请求未完成，请检查网络和中转站连接。';
      setRefreshError(message);
      notify(message, 'error');
    } finally {
      if (!signal?.aborted) setPending(false);
    }
  };
  const refreshOnOpen = useEffectEvent((signal: AbortSignal) => {
    void refresh(signal);
  });
  useEffect(() => {
    if (!resetControls || !configured) {
      setPending(false);
      return;
    }
    const controller = new AbortController();
    // Defer the request so StrictMode's setup/cleanup check does not send it twice.
    const timer = setTimeout(() => refreshOnOpen(controller.signal), 0);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [id, token, resetControls, configured]);
  const consume = async () => {
    if (pending || resetPending || !canReset || !value?.resetContext) return;
    if (!retry && hasCardDetails && !availableCards.some((card) => card.id === cardId)) return;
    const next = retry ?? {
      context: value.resetContext,
      idempotencyKey: crypto.randomUUID(),
      ...(cardId ? { creditId: cardId } : {}),
    };
    setAttempt(next);
    try {
      sessionStorage.setItem(`quota-reset:${id}`, JSON.stringify(next));
    } catch {
      /* Keep the same key in memory when storage is unavailable. */
    }
    setResetPending(true);
    try {
      const response = await api<{ outcome: string; refreshed: boolean; quota: Quota }>(
        token,
        `/accounts/${id}/quota/reset`,
        next,
      );
      const labels: Record<string, string> = {
        reset: '已使用一张重置卡。',
        alreadyRedeemed: '这次重置已完成，没有重复消耗。',
        nothingToReset: '当前没有可重置的额度窗口。',
        noCredit: '当前没有可用重置卡。',
      };
      if (!labels[response.outcome]) throw new Error('无法确认重置结果，请重试核验。');
      setLatest(response.quota);
      onQuotaChange?.(response.quota);
      notify(
        labels[response.outcome] +
          (response.refreshed ? '额度已重新读取。' : '额度读取失败，请手动刷新。'),
        response.refreshed ? 'success' : 'error',
      );
      setAttempt(null);
      try {
        sessionStorage.removeItem(`quota-reset:${id}`);
      } catch {
        /* Optional storage. */
      }
      setConfirmReset(false);
    } catch (cause) {
      notify(
        cause instanceof ApiError && cause.code === 'RESET_UNSUPPORTED'
          ? '当前原生版本或提供方不支持使用重置卡。'
          : cause instanceof Error
            ? cause.message
            : '无法确认重置结果，请使用原请求重试。',
        'error',
      );
    } finally {
      try {
        setAutomation(await api<ResetAutomation>(token, `/accounts/${id}/quota/reset/automation`));
      } catch {
        setAutomationError(true);
      }
      setResetPending(false);
    }
  };

  async function changeAutomation(enabled: boolean) {
    if (!automation) return;
    setAutomationBusy(true);
    try {
      setAutomation(
        await api<ResetAutomation>(token, `/accounts/${id}/quota/reset/automation`, {
          enabled,
          revision: automation.revision,
        }),
      );
      notify(enabled ? '已开启自动使用重置卡。' : '已切换为手动使用重置卡。');
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '保存失败，请稍后重试。', 'error');
    } finally {
      setAutomationBusy(false);
    }
  }
  return {
    value,
    now,
    pending,
    refreshError,
    refresh,
    reset: {
      confirmReset,
      setConfirmReset,
      resetPending,
      availableCards,
      hasCardDetails,
      cardId,
      setSelectedCard,
      retry,
      canReset,
      consume,
      automation,
      automationBusy,
      automationError,
      changeAutomation,
    },
  };
}
