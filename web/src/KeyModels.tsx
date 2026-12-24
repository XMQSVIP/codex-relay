import { useState } from 'react';
import type { ClientKey } from './api';
import './key-editor.css';
import { validCodexModel } from './codexConfig';

export function parseKeyModels(value: string) {
  const models = [...new Set(value.split(/[\s,，、]+/).filter(Boolean))].sort();
  let error = '';
  if (value.trim() && !models.length) error = '请填写模型 ID，或清空输入框以取消限制。';
  else if (models.length > 32) error = '最多允许 32 个不同的模型 ID。';
  else if (!models.every(validCodexModel))
    error = '每个模型 ID 限 1–128 个字符，只能使用英文字母、数字和 . _ : / -。';
  return { models, error };
}

type Lists = Pick<ClientKey, 'models' | 'deniedModels'>;

export function useModelLists(initial?: Lists) {
  const [allow, setAllow] = useState(initial?.models.join('\n') ?? '');
  const [deny, setDeny] = useState(initial?.deniedModels.join('\n') ?? '');
  const white = parseKeyModels(allow);
  const black = parseKeyModels(deny);
  const values = { models: white.models, deniedModels: black.models };
  return {
    values,
    valid: !white.error && !black.error,
    fields: [
      {
        text: allow,
        set: setAllow,
        error: white.error,
        label: '白名单 · 允许的模型 ID（选填）',
        hint: '留空不设白名单',
      },
      {
        text: deny,
        set: setDeny,
        error: black.error,
        label: '黑名单 · 禁止的模型 ID（选填）',
        hint: '留空不禁止任何模型',
      },
    ],
    clear: () => {
      setAllow('');
      setDeny('');
    },
  };
}

export function modelSummary(value: Lists, group?: Lists) {
  const lines = [];
  if (value.models.length) lines.push(value.models.join('、'));
  if (value.deniedModels.length) lines.push('禁止 ' + value.deniedModels.join('、'));
  if (group && (group.models.length || group.deniedModels.length)) lines.push('受分组限制');
  return lines.join(' · ');
}

export function KeyModels({
  id,
  draft,
  disabled,
  groups = [],
}: {
  id: string;
  draft: ReturnType<typeof useModelLists>;
  disabled: boolean;
  groups?: (Lists & { id: string; name: string })[];
}) {
  return (
    <div className="model-lists">
      <div className="model-list-fields">
        {draft.fields.map(({ text, set, error, label, hint }, index) => {
          const field = index ? id + '-deny' : id;
          return (
            <div className="key-edit-field" key={field}>
              <label htmlFor={field}>{label}</label>
              <textarea
                id={field}
                value={text}
                onChange={(event) => set(event.target.value)}
                placeholder={hint}
                rows={3}
                maxLength={4128}
                spellCheck={false}
                aria-invalid={!!error}
                aria-describedby={error ? field + '-error' : id + '-help'}
                disabled={disabled}
              />
              {error && (
                <p id={field + '-error'} className="field-error" role="alert">
                  {error}
                </p>
              )}
            </div>
          );
        })}
      </div>
      <p className="helper" id={id + '-help'}>
        每份名单最多 32 个模型 ID，用逗号或换行分隔。映射前后均须分组和密钥授权，黑名单优先。
      </p>
      {groups.map(
        (group) =>
          (group.models.length > 0 || group.deniedModels.length > 0) && (
            <div key={group.id} className="model-group-scope">
              {groups.length > 1 && <strong>{group.name}</strong>}
              {group.models.length > 0 && <div>分组白名单　{group.models.join('、')}</div>}
              {group.deniedModels.length > 0 && (
                <div>分组黑名单　{group.deniedModels.join('、')}</div>
              )}
            </div>
          ),
      )}
    </div>
  );
}
