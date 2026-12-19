import { useId, useRef, useState } from 'react';
import {
  Folder,
  FolderOpen,
  FolderPlus,
  KeyRound,
  LoaderCircle,
  Play,
  Save,
  Search,
  Trash2,
  Users,
  X,
} from 'lucide-react';
import { api, ApiError } from './api';
import { Modal } from './ui';
import { useQueryState } from './navigation';
import { useToast } from './Toast';
import { GroupKeyList, GroupMemberEditor } from './GroupAccess';
import type { Group, GroupOperations } from './api';
import './groups.css';

export function Groups({
  token,
  operations: ops,
  reload,
  refreshVersion,
}: {
  token: string;
  operations: GroupOperations;
  reload: () => void;
  refreshVersion: number;
}) {
  const [query, setQuery] = useQueryState('q', '');
  const [state, setState] = useQueryState('state', 'all');
  const [selected, select] = useQueryState('group', '', false);
  const [section, setSection] = useQueryState('panel', 'keys');
  const [checking, setChecking] = useState(false);
  const editorTrigger = useRef<HTMLButtonElement | null>(null);
  const closeEditor = () => {
    setEditing(null);
    editorTrigger.current?.focus();
  };
  const [pending, setPending] = useState(false);
  const notify = useToast();
  const [editing, setEditing] = useState<Group | 'new' | null>(null);
  const [managing, setManaging] = useState<Group | null>(null);
  const [remove, setRemove] = useState<Group | null>(null);
  const mutate = async (path: string, body: unknown, message: string, method?: string) => {
    setPending(true);
    try {
      const result = await api<{ id?: string }>(token, path, body, undefined, method);
      if (path === '/groups' && result.id) {
        setQuery('');
        setState('all');
        select(result.id);
        setSection('keys');
      }
      reload();
      notify(message);
      return true;
    } catch (e) {
      notify(e instanceof Error ? e.message : '操作失败', 'error');
      if (e instanceof ApiError && e.code === 'CONFIG_CONFLICT') reload();
      return false;
    } finally {
      setPending(false);
    }
  };
  const check = async (group: Group) => {
    setChecking(true);
    setPending(true);
    try {
      const result = await api<{ accountId: string; credentialsLoaded: boolean }>(
        token,
        `/groups/${group.id}/check`,
        {},
      );
      notify(
        `已调度到“${ops.accounts.find((a) => a.id === result.accountId)?.name ?? result.accountId}”，${result.credentialsLoaded ? '凭据已加载' : '尚未登录'}。未发送模型请求。`,
      );
    } catch (e) {
      if (e instanceof ApiError && e.code === 'REQUEST_CANCELLED') notify('等待请求已取消。');
      else notify(e instanceof Error ? e.message : '检查失败', 'error');
    } finally {
      reload();
      setChecking(false);
      setPending(false);
    }
  };
  const membersByGroup = new Map(
    ops.groups.map((group) => [
      group.id,
      ops.accounts.filter((account) => account.groupIds.includes(group.id)),
    ]),
  );
  const filtered = ops.groups.filter((group) => {
    const text = [
      group.name,
      ...(membersByGroup.get(group.id) ?? []).map((account) => account.name),
    ]
      .join(' ')
      .toLocaleLowerCase();
    return (
      text.includes(query.trim().toLocaleLowerCase()) &&
      (state === 'all' ||
        (state === 'enabled' && group.enabled) ||
        (state === 'paused' && !group.enabled))
    );
  });
  const group = filtered.find((g) => g.id === selected) ?? filtered[0];
  const members = membersByGroup.get(group?.id) ?? [];
  const keys = section === 'keys';
  const isDefault = group?.id === '00000000-0000-0000-0000-000000000000';
  return (
    <div className="group-browser">
      {editing && (
        <Modal
          title={editing === 'new' ? '新建分组' : '编辑分组'}
          busy={pending}
          close={closeEditor}
        >
          <GroupEditor
            group={editing === 'new' ? undefined : editing}
            revision={ops.revision}
            disabled={pending}
            cancel={closeEditor}
            save={async (values) => {
              if (
                await mutate(
                  editing === 'new' ? '/groups' : `/groups/${editing.id}`,
                  values,
                  '分组已保存。',
                )
              )
                closeEditor();
            }}
          />
        </Modal>
      )}
      {managing && (
        <GroupMemberEditor
          group={managing}
          operations={ops}
          pending={pending}
          close={() => setManaging(null)}
          save={async (changes) => {
            if (
              await mutate(
                `/groups/${managing.id}/members`,
                changes,
                `已添加 ${changes.add.length} 个账户，移除 ${changes.remove.length} 个账户。`,
              )
            )
              setManaging(null);
          }}
        />
      )}
      <nav className="panel group-menu" aria-label="账户分组">
        <div className="group-line">
          <h2>
            分组<span className="count">{ops.groups.length}</span>
          </h2>
          <button
            className="text-button"
            disabled={pending}
            onClick={(event) => {
              editorTrigger.current = event.currentTarget;
              setEditing('new');
              setRemove(null);
            }}
          >
            <FolderPlus size={16} aria-hidden="true" />
            新建分组
          </button>
        </div>
        <label className="inventory-search">
          <Search size={16} aria-hidden="true" />
          <span className="visually-hidden">搜索分组或组内账户</span>
          <input
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="搜索分组或组内账户"
          />
        </label>
        <div className="inventory-filters" role="group" aria-label="筛选分组状态">
          {[
            ['all', '全部'],
            ['enabled', '已启用'],
            ['paused', '已暂停'],
          ].map(([value, label]) => (
            <button
              type="button"
              key={value}
              aria-pressed={state === value}
              onClick={() => setState(value)}
            >
              {label}
            </button>
          ))}
        </div>
        <div className="group-options">
          {filtered.map((item) => {
            const current = item.id === group.id;
            const Icon = current ? FolderOpen : Folder;
            return (
              <button
                key={item.id}
                type="button"
                aria-current={current ? 'true' : undefined}
                aria-label={item.name}
                disabled={pending}
                onClick={() => {
                  select(item.id);
                  setSection('keys');
                  setRemove(null);
                }}
              >
                <Icon size={17} aria-hidden="true" />
                <span>{item.name}</span>
                {!item.enabled && <small>已暂停</small>}
                <span className="count">{item.memberCount}</span>
              </button>
            );
          })}
        </div>
      </nav>
      {!group ? (
        <div className="panel inventory-empty">
          <h3>没有匹配的分组</h3>
          <button
            className="text-button"
            onClick={() => {
              setQuery('');
              setState('all');
            }}
          >
            清除筛选
          </button>
        </div>
      ) : (
        <article className="panel group-details" aria-label={group.name} aria-busy={checking}>
          <header className="group-line">
            <div>
              <div className="group-title">
                <h2>{group.name}</h2>
                <span className={`badge ${group.enabled ? 'success' : 'neutral'}`}>
                  {group.enabled ? '已启用' : '已暂停'}
                </span>
              </div>
              <div className="group-summary">
                <span>{members.length} 个账户</span>
                <span>
                  {
                    members.filter((a) => group.enabled && a.enabled && a.configured && !a.deleting)
                      .length
                  }{' '}
                  个接入可用
                </span>
                <span>{group.active} 执行中</span>
                <span>{group.queued} 排队</span>
              </div>
            </div>
            <div className="row-actions">
              <button
                className="button secondary"
                disabled={pending || !group.enabled || !members.length}
                onClick={() => void check(group)}
              >
                {checking ? (
                  <LoaderCircle size={14} className="spin" aria-hidden="true" />
                ) : (
                  <Play size={14} aria-hidden="true" />
                )}
                {checking ? '检查中…' : '调度检查'}
              </button>
              <button
                className="button secondary"
                aria-label={`编辑分组：${group.name}`}
                disabled={pending}
                onClick={(event) => {
                  editorTrigger.current = event.currentTarget;
                  setEditing(group);
                  setRemove(null);
                }}
              >
                编辑
              </button>
              <button
                className="icon-action"
                aria-label={`删除${group.name}`}
                title={
                  isDefault ? '默认分组不能删除' : members.length ? '请先移走账户' : '删除空分组'
                }
                disabled={
                  pending || !!members.length || !!group.active || !!group.queued || isDefault
                }
                onClick={() => setRemove(group)}
              >
                <Trash2 size={16} aria-hidden="true" />
              </button>
            </div>
          </header>
          {checking && (
            <div className="message info" role="status">
              正在等待或执行原生检查，全局当前有 {ops.queued}{' '}
              个请求排队。等待上限为入队时的配置值，超时后会自动返回结果。
            </div>
          )}
          {remove?.id === group.id && (
            <div className="inline-confirm" role="alert">
              <span>删除空分组“{remove.name}”？历史统计会保留。</span>
              <button
                className="button secondary"
                disabled={pending}
                onClick={() => setRemove(null)}
              >
                保留
              </button>
              <button
                className="button danger"
                disabled={pending}
                onClick={async () => {
                  if (
                    await mutate(
                      `/groups/${remove.id}`,
                      { revision: ops.revision },
                      '分组已删除。',
                      'DELETE',
                    )
                  ) {
                    setRemove(null);
                    select('');
                  }
                }}
              >
                删除分组
              </button>
            </div>
          )}
          <div className="group-sections" role="group" aria-label="分组详情">
            <button aria-pressed={keys} onClick={() => setSection('keys')}>
              <KeyRound size={16} aria-hidden="true" />
              关联密钥
            </button>
            <button aria-pressed={!keys} onClick={() => setSection('members')}>
              <Users size={16} aria-hidden="true" />
              组内账户
            </button>
          </div>
          {keys ? (
            <GroupKeyList
              key={group.id}
              groups={ops.groups}
              group={group}
              token={token}
              refreshVersion={refreshVersion}
            />
          ) : (
            <>
              <div className="group-line group-tools">
                <span>账户与接入状态</span>
                <button
                  className="button primary"
                  disabled={pending || ops.draining || !ops.storageHealthy}
                  onClick={() => setManaging(group)}
                >
                  管理成员
                </button>
              </div>
              {members.length ? (
                <ul className="group-list">
                  {members.map((account) => (
                    <li key={account.id}>
                      <a href={`?view=accounts&account=${encodeURIComponent(account.id)}`}>
                        {account.name}
                      </a>
                      <span
                        className={`badge ${group.enabled && account.enabled && account.configured && !account.deleting ? 'success' : 'neutral'}`}
                      >
                        {account.deleting
                          ? '正在删除'
                          : !group.enabled
                            ? '分组已暂停'
                            : !account.enabled
                              ? '已暂停调度'
                              : account.configured
                                ? '已配置接入'
                                : '未配置接入'}
                      </span>
                      <small>
                        {account.active} / {account.maxConcurrency} 并发
                      </small>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="group-empty">暂无组内账户，点击“管理成员”添加账户。</p>
              )}
              <p className="helper">
                调度检查会启动原生实例并读取登录状态，不调用模型。可在账户页停止实例。
              </p>
            </>
          )}
        </article>
      )}
    </div>
  );
}
function GroupEditor({
  group,
  revision,
  disabled,
  save,
  cancel,
}: {
  group?: Group;
  revision: number;
  disabled: boolean;
  save: (value: { revision: number; name: string; enabled: boolean }) => Promise<void>;
  cancel: () => void;
}) {
  const [baseRevision] = useState(revision);
  const [name, setName] = useState(group?.name ?? '');
  const [enabled, setEnabled] = useState(group?.enabled ?? true);
  const id = useId();
  return (
    <form
      className="group-editor"
      onSubmit={(e) => {
        e.preventDefault();
        void save({ revision: baseRevision, name, enabled });
      }}
    >
      <div>
        <label htmlFor={`${id}-name`}>分组名称</label>
        <input
          id={`${id}-name`}
          value={name}
          maxLength={60}
          required
          autoFocus
          onChange={(e) => setName(e.target.value)}
          disabled={disabled}
          placeholder="例如：日常使用"
        />
      </div>
      <label className="checkbox-label">
        <input
          type="checkbox"
          checked={enabled}
          onChange={(e) => setEnabled(e.target.checked)}
          disabled={disabled}
        />
        启用分组
      </label>
      <div className="row-actions">
        <button className="button primary" disabled={disabled || !name.trim()}>
          <Save size={16} aria-hidden="true" />
          {group ? '保存分组' : '创建分组'}
        </button>
        <button type="button" className="button secondary" disabled={disabled} onClick={cancel}>
          <X size={16} aria-hidden="true" />
          取消
        </button>
      </div>
    </form>
  );
}
