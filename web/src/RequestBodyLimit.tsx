import { useId, useState } from 'react';
import { FileInput, Save } from 'lucide-react';

export function RequestBodyLimit({
  value,
  disabled,
  save,
}: {
  value: number;
  disabled: boolean;
  save: (mib: number) => Promise<boolean>;
}) {
  const id = useId();
  const [draft, setDraft] = useState<{ base: number; mode: string; custom: string } | null>(null);
  const mode = draft?.mode ?? (value === 0 ? 'adaptive' : 'custom');
  const custom = draft?.custom ?? String(value || 128);
  const size = mode === 'custom' ? Number(custom) : 0;
  const valid = mode !== 'custom' || (Number.isInteger(size) && size > 0 && size <= 0xffffffff);
  if (draft && valid && size === value) setDraft(null);
  const conflict = draft && draft.base !== value && (!valid || size !== value);
  const base = conflict ? draft.base : value;
  const canSave = !disabled && !conflict && valid && size !== value;

  return (
    <section className="connection-setting-card request-body-limit" aria-labelledby={id}>
      <div className="connection-setting-description">
        <h3 id={id}>
          <FileInput size={17} aria-hidden="true" />
          请求体大小上限
        </h3>
        <p className="helper">
          适用于 Responses 的单次 HTTP 请求或 WebSocket
          消息，包含文本、图片、音频和工具定义。保存后对新请求立即生效。
        </p>
      </div>
      <form
        className="connection-settings-form"
        onSubmit={async (event) => {
          event.preventDefault();
          if (canSave && (await save(size))) setDraft(null);
        }}
      >
        <div className="request-body-fields">
          <label htmlFor={id + '-mode'}>单次上限</label>
          <select
            id={id + '-mode'}
            value={mode}
            onChange={(event) => setDraft({ base, mode: event.target.value, custom })}
            disabled={disabled}
            aria-describedby={id + '-help'}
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
                  onChange={(event) => setDraft({ base, mode, custom: event.target.value })}
                  disabled={disabled}
                  aria-invalid={!valid}
                  aria-describedby={id + '-help'}
                />
                <span>MiB</span>
              </div>
            </>
          )}
        </div>
        <div className="connection-settings-footer">
          <p
            id={id + '-help'}
            className={valid && !conflict ? 'helper' : 'field-error'}
            aria-live="polite"
          >
            {conflict ? (
              <>
                请求体大小上限已在其他页面更新。
                <button
                  type="button"
                  className="text-button"
                  disabled={disabled}
                  onClick={() => setDraft(null)}
                >
                  撤销编辑并载入最新值
                </button>
              </>
            ) : !valid ? (
              '请输入有效的正整数，单位为 MiB。'
            ) : mode === 'adaptive' ? (
              '不设固定上限。根据可用内存为并发请求预留空间，余量不足时返回 503，可稍后重试。'
            ) : (
              '默认 128 MiB。传输或解压后超出上限时返回 413。'
            )}
          </p>
          <button type="submit" className="button secondary" disabled={!canSave}>
            <Save size={15} aria-hidden="true" />
            保存上限
          </button>
        </div>
      </form>
    </section>
  );
}
