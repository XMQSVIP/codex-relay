import { SettingConflict } from './useSettingDraft';
import { SettingHeading } from './SettingHeading';
import { ArrowRight, ArrowRightLeft, Plus, Trash2 } from 'lucide-react';
import type { ConnectionDraft } from './useConnectionDraft';

export function ModelMappings({
  draft,
  disabled,
}: {
  draft: ConnectionDraft['mappings'];
  disabled: boolean;
}) {
  const { value: rows, edit: update, dirty, conflict, error } = draft;
  return (
    <section className="connection-setting-card model-mappings" aria-labelledby="mapping-title">
      <div className="connection-setting-description">
        <SettingHeading id="mapping-title" icon={ArrowRightLeft} title="模型映射">
          <p>所有分组共用。按完整模型 ID 区分大小写，每次请求只映射一次。未匹配时使用原模型。</p>
          <p>若 API Key 限制了模型范围，需同时允许请求模型和目标模型。请求记录按目标模型统计。</p>
        </SettingHeading>
      </div>
      <div className="mapping-editor">
        {rows.length === 0 ? (
          <p className="helper">{dirty ? '保存后将清空所有映射。' : '尚未设置映射。'}</p>
        ) : (
          <div className="mapping-list">
            {rows.map((row, index) => (
              <div className="mapping-row" key={index}>
                {(['source', 'target'] as const).map((field) => (
                  <label key={field}>
                    <span>{field === 'source' ? '请求模型 ID' : '目标模型 ID'}</span>
                    <input
                      autoFocus={dirty && index === rows.length - 1 && field === 'source'}
                      value={row[field]}
                      required
                      disabled={disabled}
                      maxLength={128}
                      spellCheck={false}
                      placeholder={field === 'source' ? '例如 model-a' : '例如 model-b'}
                      onChange={(event) =>
                        update(
                          rows.map((rule, i) =>
                            i === index ? { ...rule, [field]: event.target.value } : rule,
                          ),
                        )
                      }
                    />
                  </label>
                ))}
                <ArrowRight className="mapping-direction" size={16} aria-hidden="true" />
                <button
                  type="button"
                  className="text-button"
                  aria-label={`删除第 ${index + 1} 条映射`}
                  disabled={disabled}
                  onClick={() => update(rows.filter((_, i) => i !== index))}
                >
                  <Trash2 size={16} aria-hidden="true" />
                </button>
              </div>
            ))}
          </div>
        )}
        {conflict ? (
          <SettingConflict name="模型映射" reset={draft.reset} disabled={disabled} />
        ) : error ? (
          <p role="alert" className="field-error">
            {error}
          </p>
        ) : null}
        <div className="mapping-actions">
          <button
            className="text-button"
            type="button"
            disabled={disabled || rows.length >= 64}
            onClick={() => update([...rows, { source: '', target: '' }])}
          >
            <Plus size={15} aria-hidden="true" />
            {rows.length >= 64 ? '已达 64 条上限' : '添加映射'}
          </button>
        </div>
      </div>
    </section>
  );
}
