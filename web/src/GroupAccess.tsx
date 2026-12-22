import { useEffect, useState } from 'react';
import { Copy, Pencil, UserMinus } from 'lucide-react';
import { copyText } from './clipboard';
import { useToast } from './Toast';
import { api } from './api';
import { modelSummary } from './KeyModels';
import type { CopiedGroupKey, Group, GroupKeys, GroupOperations } from './api';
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

const states = { active: '已启用', paused: '已暂停', expired: '已过期', revoked: '已撤销' };
type ListedKey = GroupKeys['keys'][number];
export function GroupKeyList({
  groups,
  group,
  token,
  refreshVersion,
}: {
  group: Group;
  token: string;
  refreshVersion: number;
  groups: Group[];
}) {
  const [data, setData] = useState<GroupKeys | null>(null);
  const [query, setQuery] = useState('');
  const [error, setError] = useState('');
  const [retry, setRetry] = useState(0);
  const [moving, setMoving] = useState<ListedKey | null>(null);
  const [target, setTarget] = useState('');
  const [busy, setBusy] = useState(false);
  const notify = useToast();
  const targets = groups.filter((g) => g.enabled && g.id !== group.id);
  const destination = targets.find((g) => g.id === target);
  const copy = async (key: ListedKey) => {
    setBusy(true);
    try {
      const { secret } = await api<CopiedGroupKey>(
        token,
        `/groups/${group.id}/keys/${key.id}/copy`,
        { revision: key.revision },
      );
      await copyText(secret);
      notify('完整密钥已复制。');
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '复制失败，请在客户端接入中复制。', 'error');
    } finally {
      setBusy(false);
    }
  };
  const move = async () => {
    if (!moving || !destination || busy) return;
    setBusy(true);
    try {
      await api(token, `/api-keys/${moving.id}`, {
        revision: moving.revision,
        groupId: destination.id,
      });
      setData((current) => current && { keys: current.keys.filter((k) => k.id !== moving.id) });
      setMoving(null);
      notify(`已将“${moving.name}”移至“${destination.name}”。`);
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '移出失败，请刷新后重试。', 'error');
    } finally {
      setBusy(false);
      setRetry((n) => n + 1);
    }
  };
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    setError('');
    void api<GroupKeys>(token, `/groups/${group.id}/keys`, undefined, signal)
      .then((result) => {
        if (!signal.aborted) setData(result);
      })
      .catch((cause) => {
        if (!signal.aborted) setError(cause instanceof Error ? cause.message : '密钥读取失败。');
      });
    return () => controller.abort();
  }, [token, group.id, refreshVersion, retry]);
  if (error)
    return (
      <p className="field-error" role="alert">
        {error}{' '}
        <button className="text-button" onClick={() => setRetry((n) => n + 1)}>
          重试
        </button>
      </p>
    );
  if (!data)
    return (
      <p className="group-empty" role="status">
        正在读取关联密钥…
      </p>
    );
  const filtered = data.keys.filter((key) =>
    [key.name, key.prefix, ...key.models, ...key.deniedModels].some((value) =>
      value.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase()),
    ),
  );
  return (
    <>
      <div className="group-line group-tools">
        <span role="status">
          {query ? `匹配 ${filtered.length} / ${data.keys.length}` : `共 ${data.keys.length}`} 个
          API Key
        </span>
        <input
          type="search"
          aria-label="搜索关联密钥"
          placeholder="搜索名称、前缀或模型"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
        />
      </div>
      {moving && (
        <Modal title="移出分组" busy={busy} close={() => setMoving(null)}>
          <p className="group-hint">
            将密钥“{moving.name}”移出“{group.name}
            ”。密钥内容和启停状态保持不变，新请求使用目标分组的账户，原分组的排队请求会失去授权。
          </p>
          {targets.length ? (
            <label>
              目标分组
              <select
                className="full"
                value={destination?.id ?? ''}
                disabled={busy}
                onChange={(e) => setTarget(e.target.value)}
              >
                <option value="">请选择其他已启用的分组</option>
                {targets.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name}
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <p className="helper">密钥必须属于一个分组，请先新建或启用其他分组。</p>
          )}
          <div className="row-actions">
            <button className="button secondary" disabled={busy} onClick={() => setMoving(null)}>
              取消
            </button>
            <button
              className="button primary"
              disabled={!destination || busy}
              onClick={() => void move()}
            >
              确认移出
            </button>
          </div>
        </Modal>
      )}
      {!group.enabled && <p className="group-hint">分组已暂停，组内密钥暂时无法调用模型。</p>}
      {filtered.length ? (
        <div className="group-key-scroll" role="region" aria-label="关联密钥列表" tabIndex={0}>
          <table className="group-keys" aria-label="关联密钥">
            <thead>
              <tr>
                {['名称', '密钥前缀', '模型范围', '并发上限', '有效期', '状态', '操作'].map(
                  (title) => (
                    <th scope="col" key={title}>
                      {title}
                    </th>
                  ),
                )}
              </tr>
            </thead>
            <tbody>
              {filtered.map((key) => (
                <tr key={key.id}>
                  <td>
                    <strong title={key.name}>{key.name}</strong>
                  </td>
                  <td>
                    <code>{key.prefix}</code>
                  </td>
                  <td>
                    <span title={modelSummary(key, group)}>
                      {modelSummary(key, group) || '不限制'}
                    </span>
                  </td>
                  <td>{key.maxConcurrency || '不限制'}</td>
                  <td>
                    {key.expiresAt
                      ? new Date(key.expiresAt).toLocaleDateString() + ' 到期'
                      : '长期有效'}
                  </td>
                  <td>
                    <span className={`badge ${key.state === 'active' ? 'success' : 'neutral'}`}>
                      {states[key.state]}
                    </span>
                  </td>
                  <td>
                    <div className="group-key-actions">
                      <button
                        className="icon-action"
                        aria-label={`复制${key.name}完整密钥`}
                        title="复制完整密钥"
                        disabled={busy}
                        onClick={() => void copy(key)}
                      >
                        <Copy size={16} />
                      </button>
                      {key.state !== 'expired' && key.state !== 'revoked' && (
                        <>
                          <a
                            className="icon-action"
                            title="编辑密钥"
                            aria-label={`编辑${key.name}`}
                            href={`?view=keys&edit=${encodeURIComponent(key.id)}`}
                          >
                            <Pencil size={16} />
                          </a>
                          <button
                            className="icon-action"
                            title="移出分组"
                            aria-label={`将${key.name}移出分组`}
                            disabled={busy}
                            onClick={() => {
                              setTarget('');
                              setMoving(key);
                            }}
                          >
                            <UserMinus size={16} />
                          </button>
                        </>
                      )}
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <p className="group-empty">{data.keys.length ? '没有匹配的密钥' : '此分组暂无关联密钥'}</p>
      )}
    </>
  );
}
