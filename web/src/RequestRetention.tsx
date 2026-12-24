import type { ConnectionDraft } from './useConnectionDraft';
import { SettingHeading } from './SettingHeading';
import { SettingConflict } from './useSettingDraft';
import { History } from 'lucide-react';
import './api-key-transfer.css';

export function RequestRetention({
  value,
  disabled,
  draft,
}: {
  value: number;
  disabled: boolean;
  draft: ConnectionDraft['retention'];
}) {
  const { days } = draft.value;
  const { valid } = draft;
  const showFeedback = draft.conflict || !valid || days < value;
  return (
    <section className="connection-setting-card capacity-card" aria-labelledby="retention-title">
      <div className="connection-setting-description">
        <SettingHeading id="retention-title" icon={History} title="请求记录">
          <p>记录、统计和失败诊断默认保留 30 天，可设 1–365 天。</p>
          <p>保存即清理过期记录，无法恢复。</p>
        </SettingHeading>
      </div>
      <div className="capacity-form">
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
              disabled={disabled}
              aria-invalid={!valid}
              aria-describedby={showFeedback ? 'retention-help' : 'retention-title-info'}
            />
            <span>天</span>
          </div>
        </div>
        {showFeedback ? (
          <p id="retention-help" className={valid ? 'helper' : 'field-error'}>
            {draft.conflict ? (
              <SettingConflict name="请求记录保存时长" reset={draft.reset} disabled={disabled} />
            ) : valid ? (
              '保存即清理过期记录，无法恢复。'
            ) : (
              '请输入 1–365 之间的整数。'
            )}
          </p>
        ) : null}
      </div>
    </section>
  );
}
