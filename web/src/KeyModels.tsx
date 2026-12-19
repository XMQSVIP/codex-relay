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

export function KeyModels({
  id,
  value,
  error,
  disabled,
  onChange,
}: {
  id: string;
  value: string;
  error: string;
  disabled: boolean;
  onChange: (value: string) => void;
}) {
  return (
    <div className="key-edit-field">
      <label htmlFor={id}>允许的模型 ID（选填）</label>
      <textarea
        id={id}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder="留空不限制模型 ID，由上游判断是否支持"
        rows={3}
        maxLength={4128}
        spellCheck={false}
        aria-invalid={!!error}
        aria-describedby={`${id}-help`}
        disabled={disabled}
      />
      <p
        id={`${id}-help`}
        className={error ? 'field-error' : 'helper'}
        role={error ? 'alert' : undefined}
      >
        {error ||
          '留空不限制模型。最多填写 32 个 ID，用逗号或换行分隔。使用模型映射时，请同时填写请求模型和目标模型。'}
      </p>
    </div>
  );
}
