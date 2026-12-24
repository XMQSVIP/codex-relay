import { ChevronUp, ChevronDown, X } from 'lucide-react';
import { useId } from 'react';
import type { Group } from './api';

export function KeyGroups({
  groups,
  ids,
  change,
  disabled,
}: {
  groups: Pick<Group, 'id' | 'name' | 'enabled'>[];
  ids: string[];
  change: (ids: string[]) => void;
  disabled: boolean;
}) {
  const field = useId();
  const unused = groups.filter((g) => g.enabled && !ids.includes(g.id));
  const move = (from: number, to: number) => {
    const next = [...ids];
    [next[from], next[to]] = [next[to], next[from]];
    change(next);
  };
  const options = unused.map((g) => (
    <option value={g.id} key={g.id}>
      {g.name}
    </option>
  ));
  return (
    <div className="key-edit-field key-groups">
      <div className="key-group-heading">
        <label htmlFor={field}>授权分组</label>
        {unused.length > 0 && (
          <select
            aria-label="添加备用分组"
            value=""
            disabled={disabled}
            onChange={(e) => change([...ids, e.target.value])}
          >
            <option value="" disabled>
              ＋ 添加备用分组
            </option>
            {options}
          </select>
        )}
      </div>
      <div className="key-priorities">
        {ids.map((id, index) => {
          const current = groups.find((g) => g.id === id);
          const label = current?.name ?? '分组不可用';
          const rank = index === 0 ? '首选' : '备用 ' + index;
          return (
            <div className="key-priority" key={id}>
              <span>{rank}</span>
              <select
                id={index === 0 ? field : undefined}
                aria-label={index ? rank : undefined}
                value={id}
                disabled={disabled || !unused.length}
                onChange={(e) =>
                  change(ids.map((item, i) => (i === index ? e.target.value : item)))
                }
              >
                <option value={id}>
                  {id
                    ? label + (current && !current.enabled ? '（已暂停）' : '')
                    : '请先启用一个分组'}
                </option>
                {options}
              </select>
              {ids.length > 1 && (
                <>
                  <button
                    type="button"
                    className="icon-action"
                    aria-label={'上移' + label}
                    title="提高优先级"
                    onClick={() => move(index, index - 1)}
                    disabled={disabled || !index}
                  >
                    <ChevronUp size={16} />
                  </button>
                  <button
                    type="button"
                    className="icon-action"
                    aria-label={'下移' + label}
                    title="降低优先级"
                    onClick={() => move(index, index + 1)}
                    disabled={disabled || index === ids.length - 1}
                  >
                    <ChevronDown size={16} />
                  </button>
                  <button
                    type="button"
                    className="icon-action"
                    aria-label={'移除' + label}
                    title="解除分组授权"
                    onClick={() => change(ids.filter((item) => item !== id))}
                    disabled={disabled}
                  >
                    <X size={15} />
                  </button>
                </>
              )}
            </div>
          );
        })}
      </div>
      <p className="helper">按顺序选择有可用账户的分组，所有分组共享密钥并发上限。</p>
    </div>
  );
}
