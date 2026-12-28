import { useEffect, useId, useRef, useState } from 'react';
import { Check, LoaderCircle, Pencil, Save, X } from 'lucide-react';
import type { AccountPolicy } from './api';
import { accountConcurrencyRange, validAccountConcurrency } from '../contracts/accountConcurrency';

const limitInput = { type: 'number', ...accountConcurrencyRange, step: 1, required: true } as const;

export function AccountConcurrencyControl({
  policy,
  disabled,
  pending,
  save,
}: {
  policy: AccountPolicy;
  disabled: boolean;
  pending: boolean;
  save: (limit: number) => Promise<boolean>;
}) {
  const trigger = useRef<HTMLButtonElement>(null);
  const [draft, setDraft] = useState<{ base: number; limit: number } | null>(null);
  const { active, queued, maxConcurrency, health } = policy;
  const recovery = health?.state === 'available' ? health.recoveryConcurrency : null;
  const effective = recovery ?? maxConcurrency;
  const usage = (
    <strong>
      {active} / {effective}
    </strong>
  );
  const conflict = draft && draft.base !== maxConcurrency && !pending;
  const valid = draft && validAccountConcurrency(draft.limit);
  const canSave = draft && valid && !disabled && !conflict && draft.limit !== maxConcurrency;
  const close = () => {
    setDraft(null);
    requestAnimationFrame(() => trigger.current?.focus());
  };
  return (
    <>
      {draft ? (
        <form
          className="account-limit-editor"
          noValidate
          aria-busy={pending}
          onKeyDown={(event) => {
            if (event.key === 'Escape' && !pending) close();
          }}
          onSubmit={async (event) => {
            event.preventDefault();
            if (canSave && (await save(draft.limit))) close();
          }}
        >
          <div className="account-limit-value">
            {recovery != null ? <span>上限</span> : <strong>{active} /</strong>}
            <input
              {...limitInput}
              autoFocus
              inputMode="numeric"
              aria-label={`账户并发上限：${policy.name}`}
              aria-invalid={!valid}
              value={Number.isNaN(draft.limit) ? '' : draft.limit}
              onFocus={(event) => event.currentTarget.select()}
              onChange={(event) => setDraft({ ...draft, limit: event.target.valueAsNumber })}
              disabled={disabled || !!conflict}
            />
          </div>
          <button type="submit" disabled={!canSave} aria-label="保存并发上限" title="保存并发上限">
            {pending ? <LoaderCircle size={16} className="spin" /> : <Check size={16} />}
          </button>
          <button
            type="button"
            aria-label="取消修改"
            title="取消修改"
            disabled={pending}
            onClick={close}
          >
            <X size={16} />
          </button>
          {conflict || !valid ? (
            <span role="alert">{conflict ? '上限已更新，请取消后重试' : '并发上限无效'}</span>
          ) : null}
        </form>
      ) : (
        <button
          type="button"
          className="account-limit-trigger"
          ref={trigger}
          aria-label={`调整账户并发上限：${policy.name}，当前 ${active} / ${effective}`}
          disabled={disabled}
          onClick={() => setDraft({ base: maxConcurrency, limit: maxConcurrency })}
        >
          {usage}
          <Pencil size={12} aria-hidden="true" />
        </button>
      )}
      {queued ? <p>{queued} 个请求排队</p> : null}
      {recovery != null ? (
        <p>{draft ? <>恢复中 {usage}</> : <>恢复中，配置上限 {maxConcurrency}</>}</p>
      ) : !queued && active >= maxConcurrency ? (
        <p>并发已满</p>
      ) : null}
    </>
  );
}

export function AccountScheduling({
  account,
  disabled,
  pending,
  cancel,
  save,
  additionalDirty = false,
  cancelLabel = '收起',
  onDirtyChange,
}: {
  account: AccountPolicy;
  disabled: boolean;
  pending: boolean;
  additionalDirty?: boolean;
  cancelLabel?: string;
  onDirtyChange?: (dirty: boolean) => void;
  cancel: () => void;
  save: (values: { maxConcurrency: number }) => Promise<boolean>;
}) {
  const id = useId();
  const [limit, setLimit] = useState(account.maxConcurrency);
  const valid = validAccountConcurrency(limit);
  const dirty = additionalDirty || limit !== account.maxConcurrency;
  useEffect(() => {
    onDirtyChange?.(dirty);
  }, [dirty, onDirtyChange]);
  return (
    <form
      className="account-scheduling-form"
      noValidate
      aria-label={`${account.name}的调度设置`}
      onSubmit={(event) => {
        event.preventDefault();
        if (valid && !disabled) void save({ maxConcurrency: limit });
      }}
    >
      <div className="account-scheduling-limit">
        <label htmlFor={`${id}-limit`}>账户并发上限</label>
        <input
          id={`${id}-limit`}
          {...limitInput}
          aria-invalid={!valid}
          value={Number.isNaN(limit) ? '' : limit}
          onChange={(event) => setLimit(event.target.valueAsNumber)}
          disabled={disabled}
          aria-describedby={`${id}-help`}
        />
        {!valid && (
          <p className="field-error" role="alert">
            并发上限无效
          </p>
        )}
        <p id={`${id}-help`} className="helper">
          新账户默认
          5。自动模式会同步调整服务总并发；请求仍受密钥上限限制。降低上限不会中断正在执行的请求。
        </p>
      </div>
      <div className="account-scheduling-actions">
        <button type="button" className="button secondary" disabled={disabled} onClick={cancel}>
          {cancelLabel}
        </button>
        <button className="button primary" disabled={disabled || !valid || !dirty}>
          {pending ? (
            <LoaderCircle size={15} className="spin" aria-hidden="true" />
          ) : (
            <Save size={15} aria-hidden="true" />
          )}
          {pending ? '正在保存' : '保存调度'}
        </button>
      </div>
    </form>
  );
}
