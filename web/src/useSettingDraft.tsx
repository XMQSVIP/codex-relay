import { useState } from 'react';

// Compare only the editable fields. A polling update can advance the shared
// revision for unrelated changes, even while this form has a local draft.
function sameFields<T extends object>(a: T, b: T) {
  return (Object.keys(a) as (keyof T)[]).every((name) => Object.is(a[name], b[name]));
}

export function useSettingDraft<T extends object>(current: T, same = sameFields<T>) {
  const [draft, setDraft] = useState<{ base: T; value: T } | null>(null);
  const dirty = !!draft && !same(draft.value, current);
  // Once the server matches our edit, later polls must start from a clean form.
  if (draft && !dirty) setDraft(null);
  const conflict = dirty && !same(draft.base, current);
  const reset = () => setDraft(null);
  const edit = (value: T) => {
    if (same(value, current)) reset();
    else setDraft({ base: conflict ? draft.base : current, value });
  };
  return { value: dirty ? draft.value : current, dirty, conflict, edit, reset };
}

export function SettingConflict({
  name,
  reset,
  disabled,
}: {
  name: string;
  reset: () => void;
  disabled: boolean;
}) {
  return (
    <span role="alert" className="field-error">
      {name}已在其他页面更新。
      <button type="button" className="text-button" disabled={disabled} onClick={reset}>
        撤销编辑并载入最新值
      </button>
    </span>
  );
}
