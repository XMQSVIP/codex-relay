import { pollWhileVisible } from './pollWhileVisible';
import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import type { AccountQuota as Quota } from './api';
import { timestamp } from './dateRange';
import { Modal } from './ui';
import { exactTokens, formatTokens } from './tokenFormat';

import {
  quotaDuration,
  quotaTone,
  quotaFailure,
  creditBalance,
  quotaLabel,
  type QuotaWindow,
} from './quotaStatus';
import { useQuotaPanel, type QuotaProps, type QuotaPanelProps } from './useQuotaPanel';
import { QuotaResetControls } from './QuotaResetControls';

export { quotaLabel, creditBalance } from './quotaStatus';

const resetWeekday = new Intl.DateTimeFormat('zh-CN', { weekday: 'short' });

function ResetCountdown({ resetsAt, now }: { resetsAt?: number | null; now: number }) {
  if (resetsAt == null || resetsAt <= now) return null;
  const remaining = resetsAt - now;
  const [unit, label] =
    remaining >= 86_400_000
      ? [
          'days',
          `${Math.floor(remaining / 86_400_000)} 天后\u202f·\u202f${resetWeekday.format(resetsAt)}重置`,
        ]
      : remaining >= 3_600_000
        ? ['hours', `${Math.floor(remaining / 3_600_000)} 小时后重置`]
        : ['minutes', `${Math.ceil(remaining / 60_000)} 分钟后重置`];
  return (
    <span
      className="quota-reset-countdown"
      data-unit={unit}
      title={`重置时间：${timestamp(resetsAt)}`}
    >
      {label}
    </span>
  );
}
function QuotaRefreshFailure({ quota, details }: { quota?: Quota; details?: QuotaProps }) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const cached =
    (quota?.windows.length ?? 0) > 0 || quota?.credits != null || quota?.resetCredits != null;
  return (
    <>
      {quota?.status === 'error' ? (
        <div className="quota-refresh-failure">
          {details ? (
            <button
              type="button"
              className="text-button quota-failure-trigger"
              onClick={() => setOpen(true)}
            >
              刷新失败 · 查看原因
            </button>
          ) : (
            <small className="quota-stale">{quotaFailure(quota)}</small>
          )}
          {cached ? <small className="helper">显示上次数据</small> : null}
        </div>
      ) : null}
      {open && details ? (
        <Modal title="额度刷新详情" trapFocus busy={busy} close={() => setOpen(false)}>
          <AccountQuotaPanel {...details} quota={quota} onBusyChange={setBusy} />
        </Modal>
      ) : null}
    </>
  );
}
function ResetCardsButton({ quota, ...props }: QuotaProps) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  return (
    <>
      {quota?.status !== 'unsupported' ? (
        <button className="text-button quota-reset-trigger" onClick={() => setOpen(true)}>
          重置卡：{quota?.resetCredits == null ? '未知' : `${quota.resetCredits.availableCount} 张`}
        </button>
      ) : null}
      {open ? (
        <Modal title="重置卡" trapFocus busy={busy} close={() => setOpen(false)}>
          <AccountQuotaPanel {...props} quota={quota} resetControls onBusyChange={setBusy} />
        </Modal>
      ) : null}
    </>
  );
}
function QuotaBenefits({
  quota,
  reset,
  children,
}: {
  quota?: Quota;
  reset?: QuotaProps;
  children?: React.ReactNode;
}) {
  const supported = quota?.status !== 'unsupported';
  if (!supported && !reset && !children) return null;
  // Keep an open reset dialog mounted when a refresh changes support status.
  return (
    <div className="quota-benefits">
      {children}
      {supported && !(children && reset) ? <span>点数：{creditBalance(quota)}</span> : null}
      {reset ? (
        <ResetCardsButton {...reset} quota={quota} />
      ) : (
        <span>
          重置卡：{quota?.resetCredits == null ? '未知' : `${quota.resetCredits.availableCount} 张`}
        </span>
      )}
    </div>
  );
}
const isGeneralWindow = (w: QuotaWindow) => w.bucket === 'codex' || !w.bucket;

export function useQuotaClock(quotas: (Quota | undefined)[]) {
  const [tick, setTick] = useState(0);
  const now = Date.now();
  let nextReset = Infinity;
  for (const quota of quotas) {
    for (const w of quota?.windows ?? []) {
      if (isGeneralWindow(w) && w.resetsAt != null && w.resetsAt > now) {
        nextReset = Math.min(nextReset, w.resetsAt);
      }
    }
  }
  // A normal overview refresh must not postpone the next tick. Wake earlier
  // for an expiring window, then choose the next deadline from the current page.
  useEffect(() => {
    if (!Number.isFinite(nextReset)) return;
    const controller = new AbortController();
    const delay = Math.max(0, Math.min(60_000, nextReset - Date.now()));
    pollWhileVisible(async () => setTick((value) => value + 1), delay, controller.signal, {
      delayed: true,
      repeat: () => false,
    });
    return () => controller.abort();
  }, [nextReset, tick]);
  return now;
}

function PlanUsageLink() {
  return (
    <a
      className="text-button"
      href="https://chatgpt.com/settings/usage"
      target="_blank"
      rel="noopener noreferrer"
    >
      查看 ChatGPT 用量
    </a>
  );
}

export function AccountQuotaCell({
  siwc,
  quota,
  now,
  apiAccount = false,
  ...reset
}: QuotaProps & { now: number; apiAccount?: boolean }) {
  const available =
    quota?.status === 'supported' &&
    quota.windows.some(
      (w) => isGeneralWindow(w) && w.usedPercent != null && w.resetsAt != null && w.resetsAt > now,
    );
  if (siwc) {
    const window = quota?.windows.find(
      (w) =>
        isGeneralWindow(w) && w.usedPercent != null && (w.resetsAt == null || w.resetsAt > now),
    );
    return (
      <div className="quota-summary">
        {window?.usedPercent != null && (
          <span>
            已用 {window.usedPercent.toFixed(1)}%{quota?.stale && ' · 已过期'}
          </span>
        )}
        {quota?.credits && (
          <span>
            点数：{creditBalance(quota)}
            {quota.stale && ' · 已过期'}
          </span>
        )}
        <PlanUsageLink />
      </div>
    );
  }
  if (apiAccount && !available) return <span className="helper">不支持</span>;
  return (
    <QuotaUsageCell now={now} quota={quota} reset={apiAccount ? undefined : { ...reset, quota }} />
  );
}
function QuotaUsageCell({ quota, reset, now }: { quota?: Quota; reset?: QuotaProps; now: number }) {
  const windows = quota?.windows.filter(isGeneralWindow) ?? [];
  const [open, setOpen] = useState(false);
  const [position, setPosition] = useState({ top: 0, left: 0 });
  const trigger = useRef<HTMLButtonElement>(null);
  const popup = useRef<HTMLDivElement>(null);
  const closeTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const tooltipId = useId();
  const show = () => {
    clearTimeout(closeTimer.current);
    setOpen(true);
  };
  const leave = () => {
    closeTimer.current = setTimeout(() => setOpen(false), 150);
  };
  useEffect(() => () => clearTimeout(closeTimer.current), []);
  useLayoutEffect(() => {
    if (!open || !trigger.current || !popup.current) return;
    const position = () => {
      if (!trigger.current || !popup.current) return;
      const anchor = trigger.current.getBoundingClientRect();
      if (anchor.bottom <= 0 || anchor.top >= window.innerHeight) {
        setOpen(false);
        return;
      }
      const panel = popup.current.getBoundingClientRect();
      setPosition({
        left: Math.max(12, Math.min(anchor.left, window.innerWidth - panel.width - 12)),
        top: Math.max(
          12,
          Math.min(
            anchor.bottom + 8 + panel.height <= window.innerHeight - 12
              ? anchor.bottom + 8
              : anchor.top - panel.height - 8,
            window.innerHeight - panel.height - 12,
          ),
        ),
      });
    };
    position();
    const dismiss = () => setOpen(false);
    const escape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') dismiss();
    };
    const outside = (event: Event) => {
      if (
        event.target instanceof Node &&
        !trigger.current?.contains(event.target) &&
        !popup.current?.contains(event.target)
      )
        dismiss();
    };
    const scroll = (event: Event) => {
      if (!(event.target instanceof Node) || !popup.current?.contains(event.target)) position();
    };
    document.addEventListener('keydown', escape);
    document.addEventListener('pointerdown', outside);
    document.addEventListener('focusin', outside);
    window.addEventListener('scroll', scroll, true);
    window.addEventListener('resize', dismiss);
    return () => {
      document.removeEventListener('keydown', escape);
      document.removeEventListener('pointerdown', outside);
      document.removeEventListener('focusin', outside);
      window.removeEventListener('scroll', scroll, true);
      window.removeEventListener('resize', dismiss);
    };
  }, [open]);
  const current = (w: Quota['windows'][number]) => w.resetsAt != null && w.resetsAt > now;
  const primary = windows
    .filter(current)
    .reduce<Quota['windows'][number] | undefined>(
      (longest, w) =>
        !longest || (w.durationMins ?? 0) > (longest.durationMins ?? 0) ? w : longest,
      undefined,
    );
  const usage = primary?.usage;
  const partial = usage != null && usage.usageKnownRequests < usage.requestCount;
  const percent = (w?: Quota['windows'][number]) =>
    w?.usedPercent == null ? '未知' : `${w.usedPercent.toFixed(1)}%`;
  const windowName = (w: QuotaWindow) => (w.window === 'primary' ? '主要窗口' : '次要窗口');
  const duration = (w: QuotaWindow) =>
    w.durationMins == null ? windowName(w) : `${quotaDuration(w.durationMins)}额度`;
  const tone = (w?: QuotaWindow) => quotaTone(w, now);
  // Removing a tooltip under a stationary pointer must not open the next row's tooltip.
  return (
    <div className="quota-summary">
      <button
        ref={trigger}
        type="button"
        className="quota-summary-trigger"
        aria-label="查看当前周期用量详情"
        aria-describedby={open ? tooltipId : undefined}
        aria-expanded={open}
        onPointerMove={(event) => {
          if (event.pointerType === 'mouse') show();
        }}
        onPointerLeave={leave}
        onFocus={show}
        onBlur={() => setOpen(false)}
        onClick={show}
      >
        <span className="quota-summary-meta">
          {primary ? (
            <>
              <span className="quota-summary-total">
                <strong>{formatTokens(usage?.totalTokens)}</strong>
                <span>Token{partial && usage?.totalTokens != null ? '（部分）' : ''}</span>
              </span>
              <span className={`quota-rate ${tone(primary)}`}>
                {quotaDuration(primary.durationMins) ?? windowName(primary)}使用率{' '}
                {percent(primary)}
              </span>
            </>
          ) : (
            '周期用量未知'
          )}
        </span>
        <span className="quota-summary-bars" aria-hidden="true">
          {windows.map((w) => (
            <span key={`${w.bucket}:${w.window}`} className={`quota-mini-track ${tone(w)}`}>
              <span
                style={{
                  width: `${current(w) ? Math.max(0, Math.min(100, w.usedPercent ?? 0)) : 0}%`,
                }}
              />
            </span>
          ))}
        </span>
      </button>
      <QuotaBenefits quota={quota} reset={reset}>
        {primary ? <ResetCountdown resetsAt={primary.resetsAt} now={now} /> : null}
      </QuotaBenefits>
      {quota?.blocked ? <small className="quota-stale">额度受限</small> : null}
      <QuotaRefreshFailure quota={quota} details={reset} />
      {!windows.length && quota?.status !== 'error' ? (
        <small className="helper">{quotaLabel(quota)}</small>
      ) : null}
      {open
        ? createPortal(
            <div
              ref={popup}
              id={tooltipId}
              role="tooltip"
              className="quota-tooltip"
              style={position}
              onPointerEnter={() => clearTimeout(closeTimer.current)}
              onPointerLeave={leave}
            >
              <div className="quota-tooltip-heading">通用额度</div>
              {quotaFailure(quota) ? <p className="quota-stale">{quotaFailure(quota)}</p> : null}
              {quota?.status === 'error' && windows.length ? (
                <p className="quota-stale">
                  显示上次成功读取的数据{quota.checkedAt ? `（${timestamp(quota.checkedAt)}）` : ''}
                  。
                </p>
              ) : null}
              {windows.map((w) => {
                const data = current(w) ? w.usage : null;
                return (
                  <section
                    className={`quota-tooltip-window ${tone(w)}`}
                    key={`${w.bucket}:${w.window}`}
                  >
                    <div className="quota-tooltip-window-heading">
                      <strong>{duration(w)}</strong>
                      <span className={`quota-rate ${tone(w)}`}>{percent(w)}</span>
                    </div>
                    {w.usedPercent != null ? (
                      <progress
                        max={100}
                        value={Math.max(0, Math.min(100, w.usedPercent))}
                        aria-label={`${duration(w)}使用率`}
                      />
                    ) : null}
                    <dl>
                      <div>
                        <dt>窗口消耗</dt>
                        <dd
                          title={
                            data?.totalTokens != null
                              ? `${exactTokens(data.totalTokens)} Token`
                              : undefined
                          }
                        >
                          {formatTokens(data?.totalTokens)}
                          {data?.totalTokens != null ? ' Token' : ''}
                        </dd>
                      </div>
                      <div>
                        <dt>重置时间</dt>
                        <dd>{timestamp(w.resetsAt)}</dd>
                      </div>
                    </dl>
                    {current(w) ? (
                      <p>
                        <ResetCountdown resetsAt={w.resetsAt} now={now} />
                      </p>
                    ) : null}
                    {!current(w) && w.resetsAt != null ? (
                      <p className="quota-stale">窗口已结束，等待刷新</p>
                    ) : null}
                    {data && data.usageKnownRequests < data.requestCount ? (
                      <p className="quota-stale">
                        {data.requestCount - data.usageKnownRequests} 个请求尚无完整 Token 用量
                      </p>
                    ) : null}
                  </section>
                );
              })}
              {!windows.length ? <p className="quota-tooltip-empty">{quotaLabel(quota)}</p> : null}
              <p className="quota-tooltip-note">
                Token
                为本站保留记录中的输入与输出总量，缓存不重复计入；使用率来自上游。主数字取最长有效窗口，各窗口不相加。
              </p>
            </div>,
            document.body,
          )
        : null}
    </div>
  );
}

function QuotaWindows({
  value,
  now,
  passive = false,
}: {
  value?: Quota;
  now: number;
  passive?: boolean;
}) {
  return (
    <>
      {value?.windows.map((w) => {
        const tone = quotaTone(w, now);
        return (
          <div className={`quota-window ${tone}`} key={`${w.bucket}:${w.window}`}>
            <strong>
              {w.bucket} · {quotaDuration(w.durationMins) ?? '未知'}窗口
            </strong>
            <span className={`quota-rate ${tone}`}>
              {w.usedPercent == null ? '未知' : `已用 ${w.usedPercent.toFixed(1)}%`}
            </span>
            {w.usedPercent != null ? (
              <progress
                max={100}
                value={Math.max(0, Math.min(100, w.usedPercent))}
                aria-label={`${w.bucket} ${w.window} 已用比例`}
              />
            ) : null}
            {w.resetsAt != null || !passive ? <small>重置：{timestamp(w.resetsAt)}</small> : null}
          </div>
        );
      })}
    </>
  );
}

function SiwcQuotaPanel({ quota }: { quota?: Quota }) {
  const now = useQuotaClock([quota]);
  const observed = quota?.credits || quota?.windows.length;
  return (
    <section className="account-quota-panel">
      <div className="section-heading">
        <h4>上游额度</h4>
        <PlanUsageLink />
      </div>
      <p className="helper">
        SIWC 不支持主动查询额度。请在 ChatGPT 中核对当前账户的套餐和应用限额。
      </p>
      {observed ? (
        <>
          <QuotaWindows value={quota} now={now} passive />
          {quota?.credits && <p>点数：{creditBalance(quota)}</p>}
          <p className="helper">
            推理时上游报告于 {timestamp(quota?.checkedAt)}
            {quota?.stale && ' · 数据已过期'}
          </p>
        </>
      ) : (
        <p>上游未报告套餐额度</p>
      )}
    </section>
  );
}

export function AccountQuotaPanel(props: QuotaPanelProps) {
  if (props.siwc) return <SiwcQuotaPanel quota={props.quota} />;
  return <RefreshableQuotaPanel {...props} />;
}

function RefreshableQuotaPanel(props: QuotaPanelProps) {
  const { id, token, configured, onQuotaChange, resetControls = false } = props;
  const { value, now, pending, refreshError, refresh, reset } = useQuotaPanel(props);
  const remainingWindow = value?.windows.find((w) => w.bucket === 'codex' && w.usedPercent != null);
  return (
    <section className="account-quota-panel" aria-busy={pending}>
      <div className="section-heading">
        <h4>上游额度</h4>
        <button
          className="text-button"
          disabled={pending || reset.resetPending || !configured}
          onClick={() => void refresh()}
        >
          {pending ? '正在读取…' : '刷新额度'}
        </button>
      </div>
      <p
        className={`quota-rate ${value?.status === 'supported' ? quotaTone(remainingWindow, now) : 'neutral'}`}
      >
        {quotaLabel(value)}
      </p>
      <QuotaBenefits
        quota={value}
        reset={resetControls ? undefined : { id, token, quota: value, configured, onQuotaChange }}
      />
      {refreshError || quotaFailure(value) ? (
        <p className="quota-stale" role="status">
          {refreshError || quotaFailure(value)}
        </p>
      ) : null}
      {(refreshError || value?.status === 'error') && value?.checkedAt ? (
        <p className="helper">
          当前显示上次成功读取的数据（{timestamp(value.checkedAt)}）。刷新成功后更新。
        </p>
      ) : null}
      <QuotaWindows value={value} now={now} />

      {resetControls ? <QuotaResetControls value={value} pending={pending} reset={reset} /> : null}
      <p className="helper">
        采集：{timestamp(value?.checkedAt)}
        {value?.stale ? ' · 数据已过期' : ''}
      </p>
      {value?.lastAttemptAt ? (
        <p className="helper">
          最近尝试：{timestamp(value.lastAttemptAt)}；额度刷新间隔至少 30 秒。
        </p>
      ) : null}
      {value?.blocked ? <p>已暂停新请求，等待额度恢复确认；管理员启用状态保持不变。</p> : null}
      <p className="helper">这是上游额度；中转站 Token 统计不用于推算此余量。</p>
    </section>
  );
}
