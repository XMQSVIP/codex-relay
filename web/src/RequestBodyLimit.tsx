import { useId } from 'react';
import { SettingHeading } from './SettingHeading';
import type { ConnectionDraft } from './useConnectionDraft';
import { SettingConflict } from './useSettingDraft';
import { FileInput } from 'lucide-react';

export function RequestBodyLimit({
  draft,
  disabled,
}: {
  draft: ConnectionDraft['body'];
  disabled: boolean;
}) {
  const id = useId();
  const { valid, conflict } = draft;
  const { mode, custom } = draft.value;
  return (
    <section className="connection-setting-card request-body-limit" aria-labelledby={id}>
      <div className="connection-setting-description">
        <SettingHeading id={id} icon={FileInput} title="请求体大小上限">
          <p>
            适用于 Responses 的单次 HTTP 请求或 WebSocket
            消息，包含文本、图片、音频和工具定义。保存后对新请求立即生效。
          </p>
          <p>
            {mode === 'adaptive'
              ? '不设固定上限。根据可用内存为并发请求预留空间，余量不足时返回 503，可稍后重试。'
              : '默认 128 MiB。传输或解压后超出上限时返回 413。'}
          </p>
        </SettingHeading>
      </div>
      <div className="connection-settings-form">
        <div className="request-body-fields">
          <label htmlFor={id + '-mode'}>单次上限</label>
          <select
            id={id + '-mode'}
            value={mode}
            onChange={(event) => draft.edit({ mode: event.target.value, custom })}
            disabled={disabled}
            aria-describedby={id + (conflict || !valid ? '-help' : '-info')}
          >
            <option value="custom">自定义</option>
            <option value="adaptive">按内存自动调整</option>
          </select>
          {mode === 'custom' && (
            <>
              <label htmlFor={id + '-limit'}>自定义上限</label>
              <div className="connection-number">
                <input
                  id={id + '-limit'}
                  type="number"
                  min={1}
                  max={0xffffffff}
                  step={1}
                  required
                  value={custom}
                  onChange={(event) => draft.edit({ mode, custom: event.target.value })}
                  disabled={disabled}
                  aria-invalid={!valid}
                  aria-describedby={id + (conflict || !valid ? '-help' : '-info')}
                />
                <span>MiB</span>
              </div>
            </>
          )}
        </div>
        {conflict || !valid ? (
          <p id={id + '-help'} className="field-error" aria-live="polite">
            {conflict ? (
              <SettingConflict name="请求体大小上限" reset={draft.reset} disabled={disabled} />
            ) : (
              '请输入有效的正整数，单位为 MiB。'
            )}
          </p>
        ) : null}
      </div>
    </section>
  );
}
