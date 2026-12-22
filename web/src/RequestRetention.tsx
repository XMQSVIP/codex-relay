import { useState } from 'react';
import { SettingConflict, useSettingDraft } from './useSettingDraft';
import { History, Save } from 'lucide-react';
import './api-key-transfer.css';

export function RequestRetention({
  value,
  disabled,
  save,
}: {
  value: number;
  disabled: boolean;
  save: (path: string, body: object, message: string) => Promise<boolean>;
}) {
  const draft = useSettingDraft({ days: value });
  const { days } = draft.value;
  const valid = Number.isInteger(days) && days >= 1 && days <= 365;
  const [pending, setPending] = useState(false);
  const submit = async () => {
    if (disabled || pending || !valid || !draft.dirty || draft.conflict) return;
    setPending(true);
    try {
      if (
        await save(
          '/settings/retention',
          { retentionDays: days },
          `请求记录保存时长已设为 ${days} 天，过期记录已清理。`,
        )
      )
        draft.reset();
    } finally {
      setPending(false);
    }
  };
  return (
    <section className="connection-setting-card capacity-card" aria-labelledby="retention-title">
      <div className="connection-setting-description">
        <h3 id="retention-title">
          <History size={17} aria-hidden="true" />
          请求记录
        </h3>
        <p className="helper">记录、统计和失败诊断默认保留 30 天。</p>
      </div>
      <form
        className="capacity-form"
        aria-busy={pending}
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <div className="connection-duration-field">
          <label htmlFor="request-retention-days">请求记录保存时长</label>
          <div className="connection-number">
            <input
              id="request-retention-days"
              type="number"
              required
              min={1}
              max={365}
              step={1}
              value={Number.isNaN(days) ? '' : days}
              onChange={(event) => draft.edit({ days: event.target.valueAsNumber })}
              disabled={disabled || pending}
              aria-invalid={!valid}
              aria-describedby="retention-help"
            />
            <span>天</span>
          </div>
        </div>
        <button
          type="submit"
          className="button secondary"
          disabled={disabled || pending || !valid || !draft.dirty || draft.conflict}
        >
          <Save size={15} aria-hidden="true" />
          {pending ? '正在保存…' : '保存时长'}
        </button>
        <p id="retention-help" className={valid ? 'helper' : 'field-error'}>
          {draft.conflict ? (
            <SettingConflict
              name="请求记录保存时长"
              reset={draft.reset}
              disabled={disabled || pending}
            />
          ) : (
            '可设 1–365 天。保存即清理过期记录，无法恢复。'
          )}
        </p>
      </form>
    </section>
  );
}
