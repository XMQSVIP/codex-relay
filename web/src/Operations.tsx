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
  Users,
  X,
} from 'lucide-react';
import { api, ApiError } from './api';
import { Modal } from './ui';
import { goTo, useQueryState } from './navigation';
import { useToast } from './Toast';
import { ApiKeys } from './ApiKeys';
import { GroupMemberEditor } from './GroupAccess';
import { KeyModels, useModelLists } from './KeyModels';
import { GroupActions } from './GroupActions';
import type { Group, GroupOperations } from './api';
import './groups.css';

export function Groups({
  token,
  operations: ops,
  reload,
  refreshVersion,
  defaultGroup,
  allowPublicAccess,
}: {
  defaultGroup: boolean;
  allowPublicAccess: boolean;
  token: string;
  operations: GroupOperations;
  reload: () => void;
  refreshVersion: number;
}) {
  const [query, setQuery] = useQueryState('groupQ', '');
  const [state, setState] = useQueryState('groupState', 'all');
  const [selected] = useQueryState('group', '');
  const [keyPageSize] = useQueryState('size', '');
  const select = (id: string) => {
    const params = new URLSearchParams({ view: 'keys' });
    if (keyPageSize) params.set('size', keyPageSize);
    if (id) params.set('group', id);
    if (query) params.set('groupQ', query);
    if (state !== 'all') params.set('groupState', state);
    goTo('?' + params);
  };
  const [section, setSection] = useQueryState('panel', 'keys');
  const [checking, setChecking] = useState(false);
  const editorTrigger = useRef<HTMLButtonElement | null>(null);
  const closeEditor = () => {
    setEditing(null);
    editorTrigger.current?.focus();
  };
  const [pending, setPending] = useState(false);
  const notify = useToast();
  const [editing, setEditing] = useState<{
    mode: 'new' | 'rename' | 'settings';
    group?: Group;
  } | null>(null);
  const removeTrigger = useRef<HTMLButtonElement | null>(null);
  const closeRemove = () => {
    setRemove(null);
    removeTrigger.current?.focus();
  };
  const [managing, setManaging] = useState<Group | null>(null);
  const [remove, setRemove] = useState<{ id: string; name: string; revision: number } | null>(null);
  const removalStale =
    remove !== null &&
    (remove.revision !== ops.revision || !ops.groups.some((item) => item.id === remove.id));
  const mutate = async (path: string, body: unknown, message: string, method?: string) => {
    setPending(true);
    try {
      const result = await api<{ id?: string }>(token, path, body, undefined, method);
      if (path === '/groups' && result.id) {
        goTo('?view=keys&group=' + encodeURIComponent(result.id));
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
  const group = selected
    ? ops.groups.find((g) => g.id === selected)
    : defaultGroup
      ? ops.groups[0]
      : undefined;
  const allKeys = !selected && !defaultGroup;
  const keyList = (
    <ApiKeys
      key={group?.id ?? 'all'}
      group={group}
      operations={ops}
      token={token}
      refreshVersion={refreshVersion}
      onChange={reload}
      allowPublicAccess={allowPublicAccess}
    />
  );
  const members = group ? (membersByGroup.get(group.id) ?? []) : [];
  const keys = section === 'keys';
  return (
    <div className="group-browser">
      {editing && (
        <Modal
          title={
            editing.mode === 'new'
              ? '新建分组'
              : `${editing.mode === 'rename' ? '重命名分组' : '分组设置'}：${editing.group?.name}`
          }
          busy={pending}
          close={closeEditor}
        >
          <GroupEditor
            group={editing.group}
            mode={editing.mode}
            revision={ops.revision}
            disabled={pending}
            cancel={closeEditor}
            save={async (values) => {
              if (
                await mutate(
                  editing.mode === 'new' ? '/groups' : `/groups/${editing.group!.id}`,
                  values,
                  '分组已保存。',
                )
              )
                closeEditor();
            }}
          />
        </Modal>
      )}
      {remove && (
        <Modal title={`删除分组：${remove.name}`} busy={pending} close={closeRemove}>
          <p>删除空分组“{remove.name}”？历史统计会保留。</p>
          {removalStale && <p role="alert">分组配置已变化，请关闭弹窗并重新确认。</p>}
          <div className="row-actions">
            <button className="button secondary" disabled={pending} onClick={closeRemove}>
              保留
            </button>
            <button
              className="button danger"
              disabled={pending || removalStale}
              onClick={async () => {
                if (pending || removalStale) return;
                if (
                  await mutate(
                    `/groups/${remove.id}`,
                    { revision: remove.revision },
                    '分组已删除。',
                    'DELETE',
                  )
                ) {
                  setRemove(null);
                  if (group?.id === remove.id)
                    select(ops.groups.find((item) => item.id !== remove.id)?.id ?? '');
                }
              }}
            >
              删除分组
            </button>
          </div>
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
              setEditing({ mode: 'new' });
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
        <div className="group-option group-all" data-current={allKeys || undefined}>
          <button
            type="button"
            className="group-option-select"
            aria-current={allKeys ? 'true' : undefined}
            disabled={pending}
            onClick={() => select('')}
          >
            <KeyRound size={17} aria-hidden="true" />
            <span>全部密钥</span>
          </button>
        </div>
        <hr className="group-divider" />
        <div className="group-options">
          {!filtered.length && (
            <div className="group-no-match">
              没有匹配的分组{' '}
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
          )}
          {filtered.map((item) => {
            const current = item.id === group?.id;
            const Icon = current ? FolderOpen : Folder;
            return (
              <div key={item.id} className="group-option" data-current={current || undefined}>
                <button
                  type="button"
                  className="group-option-select"
                  aria-current={current ? 'true' : undefined}
                  aria-label={item.name}
                  disabled={pending}
                  onClick={() => select(item.id)}
                >
                  <Icon size={17} aria-hidden="true" />
                  <span>{item.name}</span>
                  {!item.enabled && <small>已暂停</small>}
                  <span className="count">{item.memberCount}</span>
                </button>
                <GroupActions
                  group={item}
                  disabled={pending}
                  rename={(trigger) => {
                    editorTrigger.current = trigger;
                    setEditing({ mode: 'rename', group: item });
                  }}
                  remove={(trigger) => {
                    removeTrigger.current = trigger;
                    setRemove({ id: item.id, name: item.name, revision: ops.revision });
                  }}
                />
              </div>
            );
          })}
        </div>
      </nav>
      {allKeys ? (
        keyList
      ) : !group ? (
        <div className="panel compact-empty" role="status">
          找不到该分组，请从左侧重新选择。
        </div>
      ) : (
        <article className="panel group-details" aria-label={group.name} aria-busy={checking}>
          <header className="group-line">
            <div className="group-heading">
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
                {group.models.length > 0 && (
                  <span title={group.models.join('、')}>模型白名单 {group.models.length}</span>
                )}
                {group.deniedModels.length > 0 && (
                  <span title={group.deniedModels.join('、')}>
                    模型黑名单 {group.deniedModels.length}
                  </span>
                )}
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
                aria-label={`分组设置：${group.name}`}
                disabled={pending}
                onClick={(event) => {
                  editorTrigger.current = event.currentTarget;
                  setEditing({ mode: 'settings', group });
                }}
              >
                分组设置
              </button>
            </div>
          </header>
          {checking && (
            <div className="message info" role="status">
              正在等待或执行原生检查，全局当前有 {ops.queued}{' '}
              个请求排队。等待上限为入队时的配置值，超时后会自动返回结果。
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
            keyList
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
  mode,
  group,
  revision,
  disabled,
  save,
  cancel,
}: {
  mode: 'new' | 'rename' | 'settings';
  group?: Group;
  revision: number;
  disabled: boolean;
  save: (value: {
    revision: number;
    name: string;
    enabled: boolean;
    models?: string[];
    deniedModels?: string[];
  }) => Promise<void>;
  cancel: () => void;
}) {
  const [baseRevision] = useState(revision);
  const draft = useModelLists(group);
  const [name, setName] = useState(group?.name ?? '');
  const [enabled, setEnabled] = useState(group?.enabled ?? true);
  const id = useId();
  return (
    <form
      className="group-editor"
      onSubmit={(e) => {
        e.preventDefault();
        if (mode === 'rename' || draft.valid)
          void save({
            revision: baseRevision,
            name,
            enabled,
            ...(mode === 'rename' ? {} : draft.values),
          });
      }}
    >
      {mode !== 'settings' && (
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
      )}
      {mode === 'settings' && <p className="group-hint">暂停后，此分组的密钥将无法调度账户。</p>}
      {mode !== 'rename' && (
        <label className="checkbox-label">
          <input
            type="checkbox"
            autoFocus={mode === 'settings'}
            checked={enabled}
            onChange={(e) => setEnabled(e.target.checked)}
            disabled={disabled}
          />
          启用分组
        </label>
      )}
      {mode !== 'rename' && <KeyModels id={id + '-models'} draft={draft} disabled={disabled} />}
      <div className="row-actions">
        <button className="button primary" disabled={disabled || !name.trim() || !draft.valid}>
          <Save size={16} aria-hidden="true" />
          {mode === 'new' ? '创建分组' : mode === 'rename' ? '保存名称' : '保存设置'}
        </button>
        <button type="button" className="button secondary" disabled={disabled} onClick={cancel}>
          <X size={16} aria-hidden="true" />
          取消
        </button>
      </div>
    </form>
  );
}
