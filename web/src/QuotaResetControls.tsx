import type { useQuotaPanel } from './useQuotaPanel';
import { timestamp } from './dateRange';

type QuotaPanel = ReturnType<typeof useQuotaPanel>;
export function QuotaResetControls({
  value,
  pending,
  reset,
}: Pick<QuotaPanel, 'value' | 'pending' | 'reset'>) {
  const {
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
  } = reset;
  const confirmation = confirmReset ? (
    <div className="quota-reset-confirm">
      <p>
        {retry
          ? '核验上次使用结果，不会重复消耗重置卡。'
          : '确认使用这张重置卡？使用后会重新读取额度。'}
      </p>
      <button
        className="button primary"
        disabled={pending || resetPending || !canReset}
        onClick={() => void consume()}
      >
        {resetPending ? '正在处理…' : retry ? '重试同一次重置' : '确认使用一张'}
      </button>
      <button
        className="button secondary"
        disabled={resetPending}
        onClick={() => setConfirmReset(false)}
      >
        取消
      </button>
    </div>
  ) : null;
  const globalReset =
    !hasCardDetails || (!!retry && !availableCards.some((card) => card.id === retry.creditId));
  return (
    <>
      {availableCards.length ? (
        <div className="quota-reset-card-list" role="group" aria-label="重置卡列表">
          {availableCards.map((card, index) => {
            const label = `Codex 重置卡 ${index + 1}`;
            const checking = !!retry && retry.creditId === card.id;
            return (
              <div className="quota-reset-card" role="group" aria-label={label} key={card.id}>
                <span>
                  <strong>{label}</strong>
                  <small>
                    可用 ·{' '}
                    {card.expiresAt == null
                      ? '未提供到期时间'
                      : `到期：${timestamp(card.expiresAt)}`}
                  </small>
                </span>
                <button
                  className="button secondary"
                  disabled={pending || resetPending || !canReset || (!!retry && !checking)}
                  onClick={() => {
                    setSelectedCard(card.id);
                    setConfirmReset(true);
                  }}
                >
                  {checking ? '核验上次重置' : '使用'}
                </button>
                {confirmReset && (retry?.creditId ?? cardId) === card.id ? confirmation : null}
              </div>
            );
          })}
        </div>
      ) : (
        <p className="helper">
          {hasCardDetails || value?.resetCredits?.availableCount === 0
            ? '暂无可用重置卡。'
            : '暂未读到卡片明细，可能是明细请求失败或当前原生版本不支持。请至少间隔 30 秒后刷新额度；手动使用时由上游选择一张可用卡片。'}
        </p>
      )}
      {globalReset && (retry || (value?.resetCredits?.availableCount ?? 0) > 0) ? (
        <>
          <button
            className="button secondary"
            disabled={pending || resetPending || !canReset}
            onClick={() => setConfirmReset(true)}
          >
            {retry ? '核验上次重置' : '使用'}
          </button>
          {confirmation}
        </>
      ) : null}
      <div className="quota-reset-mode">
        <label className="field">
          <span>重置卡使用方式</span>
          <select
            aria-label="重置卡使用方式"
            value={automation?.enabled ? 'auto' : 'manual'}
            disabled={!automation || automationBusy || resetPending}
            onChange={(event) => void changeAutomation(event.target.value === 'auto')}
          >
            <option value="manual">手动使用（默认）</option>
            <option value="auto">自动使用</option>
          </select>
        </label>
        <p className="helper">
          自动模式会在重置卡到期前 10
          分钟尝试使用，不中断正在执行的请求；关闭页面后仍生效。账户停用时暂停，未提供卡片编号或到期时间的卡片需手动使用。
        </p>
        {automation?.pendingRequest ? (
          <p className="helper">上次重置结果待确认，将使用原请求核验。切换为手动后仍可手动核验。</p>
        ) : null}
        {automationError ? (
          <p className="helper" role="status">
            重置卡设置读取失败，正在等待重试。
          </p>
        ) : null}
      </div>
    </>
  );
}
