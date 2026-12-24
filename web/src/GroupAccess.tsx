import { useState } from 'react';
import type { Group, GroupOperations } from './api';
import { Modal } from './ui';

type Member = GroupOperations['accounts'][number];
type Changes = { revision: number; add: string[]; remove: string[] };

function lockedReason(account: Member, member: boolean) {
  if (account.id === '00000000-0000-0000-0000-000000000001') return '桌面调试连接';
  if (account.deleting) return '正在删除';
  if (member && account.groupIds.length === 1) return '仅属于此组，请先加入其他分组';
  return '';
}

export function GroupMemberEditor({
  group,
  operations,
  pending,
  save,
  close,
}: {
  group: Group;
  operations: GroupOperations;
  pending: boolean;
  save: (changes: Changes) => Promise<void>;
  close: () => void;
}) {
  const [base] = useState(operations);
  const [search, setSearch] = useState('');
  const [checked, setChecked] = useState(
    () => new Set(base.accounts.filter((a) => a.groupIds.includes(group.id)).map((a) => a.id)),
  );
  const stale = base.revision !== operations.revision;
  const rows = base.accounts.map((a) => {
    const current = operations.accounts.find((item) => item.id === a.id) ?? a;
    const member = a.groupIds.includes(group.id);
    const changed = member !== checked.has(a.id);
    const reason = lockedReason(current, member);
    return { ...a, reason, member, changed };
  });
  const visible = rows.filter((a) =>
    a.name.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase()),
  );
  const add = rows.filter((a) => a.changed && !a.member).map((a) => a.id);
  const remove = rows.filter((a) => a.changed && a.member).map((a) => a.id);
  const blocked = rows.some((a) => a.changed && a.reason);
  const update = (accounts: typeof rows, value: boolean) => {
    const next = new Set(checked);
    for (const row of accounts) {
      if (row.reason && !row.changed) continue;
      if (value) next.add(row.id);
      else next.delete(row.id);
    }
    setChecked(next);
  };
  return (
    <Modal title={`管理成员：${group.name}`} busy={pending} close={close}>
      <p className="group-hint">勾选加入，取消勾选移出。保留账户的其他分组、启用状态和并发设置。</p>
      <fieldset disabled={pending || stale}>
        <input
          type="search"
          aria-label="搜索账户"
          placeholder="搜索账户"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <div className="group-select-tools">
          <small>
            已选 {checked.size} / {rows.length}
          </small>
          <button
            type="button"
            className="text-button"
            disabled={!visible.some((a) => !a.reason && !checked.has(a.id))}
            onClick={() => update(visible, true)}
          >
            全选可选项
          </button>
          <button
            type="button"
            className="text-button"
            disabled={!visible.some((a) => !a.reason && checked.has(a.id))}
            onClick={() => update(visible, false)}
          >
            取消全选
          </button>
        </div>
        <div className="group-choices">
          {visible.map((row) => (
            <label key={row.id}>
              <input
                type="checkbox"
                aria-label={row.name}
                checked={checked.has(row.id)}
                disabled={!!row.reason && !row.changed}
                onChange={(e) => update([row], e.target.checked)}
              />
              <span>
                {row.name}
                <small>
                  {row.reason ||
                    base.groups
                      .filter((g) => row.groupIds.includes(g.id))
                      .map((g) => g.name)
                      .join('、')}
                </small>
              </span>
              {row.changed && (
                <span className={`badge ${row.member ? 'neutral' : 'success'}`}>
                  {row.member ? '移出' : '加入'}
                </span>
              )}
            </label>
          ))}
          {!visible.length && (
            <p className="group-empty">
              {rows.length ? '没有匹配的账户' : '暂无账户，请先在账户管理中添加。'}
            </p>
          )}
        </div>
      </fieldset>
      {remove.length > 0 && <p className="group-hint">移出账户不会中断正在执行的请求。</p>}
      {stale ? (
        <p className="field-error" role="alert">
          账户或分组设置已更新，请关闭后重新打开成员管理。
        </p>
      ) : (
        blocked && (
          <p className="field-error" role="alert">
            部分选中账户当前无法调整，请等待或撤回相应修改。
          </p>
        )
      )}
      <div className="group-line group-save">
        <small role="status">
          将添加 {add.length} 个，移除 {remove.length} 个
        </small>
        <button className="button secondary" disabled={pending} onClick={close}>
          取消
        </button>
        <button
          className="button primary"
          disabled={pending || stale || blocked || (!add.length && !remove.length)}
          onClick={() => void save({ revision: base.revision, add, remove })}
        >
          {pending ? '保存中…' : '保存成员'}
        </button>
      </div>
    </Modal>
  );
}
