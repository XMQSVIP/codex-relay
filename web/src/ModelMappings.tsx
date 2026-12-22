import { useState } from 'react';
import { ArrowRight, ArrowRightLeft, Plus, Save, Trash2 } from 'lucide-react';
import type { ConnectionOperations } from './api';
import { validCodexModel } from './codexConfig';

type Rules = ConnectionOperations['modelMappings'];

function validationError(rules: Rules) {
  const sources = new Set<string>();
  for (const [index, { source, target }] of rules.entries()) {
    const prefix = `第 ${index + 1} 条映射`;
    if (!source || !target) return `${prefix}需要填写两个模型 ID。`;
    if (!validCodexModel(source) || !validCodexModel(target)) {
      return `${prefix}的模型 ID 只能包含英文字母、数字和 -_.:/。`;
    }
    if (source === target) return `${prefix}的请求模型与目标模型不能相同。`;
    if (sources.has(source)) return `${prefix}的请求模型与前面的规则重复。`;
    sources.add(source);
  }
}

export function ModelMappings({
  rules,
  disabled,
  save,
}: {
  rules: Rules;
  disabled: boolean;
  save: (rules: Rules) => Promise<boolean>;
}) {
  const [draft, setDraft] = useState<{ base: Rules; rows: Rules } | null>(null);
  const rows = draft?.rows ?? rules;
  const update = (next: Rules) => setDraft({ base: draft?.base ?? rules, rows: next });
  const dirty = JSON.stringify(rows) !== JSON.stringify(rules);
  const conflict = draft && JSON.stringify(draft.base) !== JSON.stringify(rules);
  const error = conflict
    ? '模型映射已在其他页面更新，请撤销本次编辑后重新修改。'
    : validationError(rows);
  const submit = async () => {
    if (disabled || error || !dirty) return;
    if (await save(rows)) setDraft(null);
  };
  return (
    <section className="connection-setting-card model-mappings" aria-labelledby="mapping-title">
      <div className="connection-setting-description">
        <h3 id="mapping-title">
          <ArrowRightLeft size={17} aria-hidden="true" />
          模型映射
        </h3>
        <p className="helper">
          所有分组共用。按完整模型 ID 区分大小写，每次请求只映射一次。未匹配时使用原模型。
        </p>
        <p className="helper">
          若 API Key 限制了模型范围，需同时允许请求模型和目标模型。请求记录按目标模型统计。
        </p>
      </div>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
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
                      autoFocus={!!draft && index === rows.length - 1 && field === 'source'}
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
        {error ? (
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
          {draft ? (
            <button
              className="text-button"
              type="button"
              disabled={disabled}
              onClick={() => setDraft(null)}
            >
              撤销编辑
            </button>
          ) : null}
          <button
            className="button secondary"
            type="submit"
            disabled={disabled || !dirty || !!error}
          >
            <Save size={15} aria-hidden="true" />
            保存映射
          </button>
        </div>
      </form>
    </section>
  );
}
