import { useToast } from './Toast';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  BookOpen,
  KeyRound,
  LoaderCircle,
  Plus,
  Search,
  ChevronLeft,
  ChevronRight,
  ArrowUpDown,
} from 'lucide-react';
import { api, ApiError } from './api';
import { copyText } from './clipboard';
import type { ClientKey, ClientKeys, CopiedGroupKey, Group, GroupOperations } from './api';
import { KeyEditor } from './KeyEditor';
import { CreateKeyDialog } from './CreateKeyDialog';
import type { KeyEditValues } from './KeyEditor';
import { goTo, useQueryState } from './navigation';
import { KeyUsage } from './KeyUsage';
import { ApiKeyTransfer } from './ApiKeyTransfer';
import { ApiKeyRow, keyStateLabels as labels } from './ApiKeyRow';
import { useApiKeyList, type KeySortField } from './useApiKeyList';

export function ApiKeys({
  token,
  operations,
  group,
  refreshVersion,
  onChange,
  allowPublicAccess,
}: {
  token: string;
  operations: GroupOperations;
  group?: Group;
  refreshVersion: number;
  onChange: () => void;
  allowPublicAccess: boolean;
}) {
  const guideParams = new URLSearchParams(location.search);
  guideParams.set('view', 'keys');
  guideParams.set('tab', 'guide');
  if (group) guideParams.set('group', group.id);
  guideParams.delete('create');
  guideParams.delete('edit');
  const {
    data,
    setData,
    refreshList,
    loadError,
    filter,
    setFilter,
    search,
    setSearch,
    setPage,
    pageSize,
    setPageSize,
    sort,
    setSort,
    sortBy,
    clearFilters,
    pages,
    currentPage,
    rows,
    total,
    groupsById,
  } = useApiKeyList(token, refreshVersion, operations.groups, group?.id);
  const keyList = useRef<HTMLElement>(null);
  const changePage = (next: number) => {
    setPage(next);
    keyList.current?.scrollIntoView({ block: 'start' });
  };
  const notify = useToast();

  const [pending, setPending] = useState('');
  const [createOpen, setCreateOpen] = useState(false);
  const createDialog = useRef<HTMLDialogElement>(null);
  const createButton = useRef<HTMLButtonElement>(null);
  const [confirm, setConfirm] = useState<Pick<ClientKey, 'id' | 'revision'> | null>(null);
  const [editing, setEditing] = useState<ClientKey | null>(null);
  const [editId, setEditId] = useQueryState('edit', '');
  useEffect(() => {
    if (!editId || !data || editing || createOpen) return;
    const key = data.keys.find((item) => item.id === editId);
    setEditId('');
    if (key && (key.state === 'active' || key.state === 'paused')) setEditing(key);
    else notify('密钥不存在或已失效，无法编辑。', 'error');
  }, [editId, data, editing, createOpen, notify, setEditId]);
  const editButton = useRef<HTMLButtonElement | null>(null);
  const [usage, setUsage] = useState<{
    id: string;
    scoped?: { revision: number; secret: string; connection: ClientKeys };
  } | null>(null);
  const useButton = useRef<HTMLButtonElement | null>(null);
  const closeUsage = useCallback(() => {
    setUsage(null);
    requestAnimationFrame(() => {
      if (useButton.current?.isConnected && !useButton.current.disabled) useButton.current.focus();
      else createButton.current?.focus();
    });
  }, []);
  const nameInput = useRef<HTMLInputElement>(null);
  const [create, setCreate] = useQueryState('create', '');
  useEffect(() => {
    if (create === '1' && !createOpen) {
      setCreate('');
      if (group && !group.enabled) {
        notify('请先启用当前分组。', 'error');
        return;
      }
      setCreateOpen(true);
      createDialog.current?.showModal();
      nameInput.current?.focus();
    }
  }, [create, createOpen, group, notify, setCreate]);
  useEffect(() => {
    if (!createOpen) return;
    const previous = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    return () => {
      document.body.style.overflow = previous;
    };
  }, [createOpen]);
  const openCreate = () => {
    createDialog.current?.showModal();
    setCreateOpen(true);
    nameInput.current?.focus();
    if (createDialog.current) createDialog.current.scrollTop = 0;
  };
  const busy = Boolean(pending) || operations.draining;

  const loadSecret = async (key: ClientKey) => {
    if (!group) return key.secret;
    const result = await api<CopiedGroupKey>(
      token,
      '/groups/' + group.id + '/keys/' + key.id + '/copy',
      { revision: key.revision },
    );
    return result.secret;
  };
  const openUsage = async (key: ClientKey, button: HTMLButtonElement) => {
    useButton.current = button;
    setConfirm(null);
    if (!group) {
      setUsage({ id: key.id });
      return;
    }
    setPending('usage');
    try {
      const [secret, connection] = await Promise.all([
        loadSecret(key),
        api<ClientKeys>(token, '/api-keys?connectionOnly=true'),
      ]);
      if (!secret) throw new Error('未取得完整密钥。');
      setUsage({ id: key.id, scoped: { secret, connection, revision: key.revision } });
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '无法读取密钥配置。', 'error');
      refreshList();
    } finally {
      setPending('');
    }
  };
  const selectedKey = usage && data?.keys.find((item) => item.id === usage.id);
  const usageKey =
    selectedKey && usage?.scoped
      ? {
          ...selectedKey,
          secret: usage.scoped.revision === selectedKey.revision ? usage.scoped.secret : undefined,
        }
      : selectedKey;
  const connection = usage?.scoped?.connection ?? (data && 'baseUrl' in data ? data : null);

  const applyKeyUpdate = (next: ClientKey) => {
    setData((current) =>
      current
        ? {
            ...current,
            keys: current.keys.map((item) =>
              item.id === next.id ? { ...next, secret: item.secret } : item,
            ),
          }
        : current,
    );
  };
  const change = async (key: ClientKey, state: 'active' | 'paused') => {
    setPending(`switch:${key.id}`);
    try {
      const next = await api<ClientKey>(token, `/api-keys/${key.id}`, {
        revision: key.revision,
        state,
      });
      applyKeyUpdate(next);
      setConfirm(null);
      notify(`“${key.name}”${labels[state]}，下次请求即生效。`);
      refreshList();
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '操作失败', 'error');
      refreshList();
    } finally {
      setPending('');
    }
  };
  const saveKey = async (key: ClientKey, values: KeyEditValues) => {
    setPending(key.id);
    try {
      const next = await api<ClientKey>(token, `/api-keys/${key.id}`, {
        revision: key.revision,
        ...values,
      });
      applyKeyUpdate(next);
      notify(`“${next.name}”的设置已保存。`);
      onChange();
    } catch (cause) {
      refreshList();
      throw cause;
    } finally {
      setPending('');
    }
  };
  const remove = async (key: ClientKey) => {
    if (busy || confirm?.id !== key.id || confirm.revision !== key.revision) return;
    setPending(key.id);
    try {
      await api(
        token,
        `/api-keys/${confirm.id}`,
        { revision: confirm.revision },
        undefined,
        'DELETE',
      );
      setData((current) =>
        current ? { ...current, keys: current.keys.filter((item) => item.id !== key.id) } : current,
      );
      setConfirm(null);
      setEditing(null);
      notify(`“${key.name}”已删除，历史统计保留。`);
      onChange();
    } catch (cause) {
      if (cause instanceof ApiError && cause.code === 'CONFIG_CONFLICT') {
        setConfirm(null);
        refreshList();
      }
      notify(cause instanceof Error ? cause.message : '删除失败', 'error');
    } finally {
      setPending('');
    }
  };
  const copy = async (key: ClientKey) => {
    setPending('copy');
    try {
      const secret = await loadSecret(key);
      if (!secret) throw new Error('未取得完整密钥。');
      await copyText(secret);
      notify('完整密钥已复制。');
    } catch (cause) {
      notify(
        cause instanceof ApiError ? cause.message : '复制失败，请检查剪贴板权限后重试。',
        'error',
      );
    } finally {
      setPending('');
    }
  };
  return (
    <div className="keys-page">
      {group && !group.enabled && (
        <p className="group-hint">分组已暂停，密钥仍可通过其他已授权的分组调用模型。</p>
      )}
      {loadError ? (
        <div className="message error" role="alert">
          {loadError}
        </div>
      ) : null}

      <div className="keys-layout">
        <section
          ref={keyList}
          className={group ? 'key-list' : 'panel key-list'}
          aria-labelledby="api-key-heading"
        >
          <h2 id="api-key-heading" className="visually-hidden">
            {group ? '关联密钥' : '全部密钥'}
          </h2>
          <div className="key-table-toolbar">
            <div className="key-search-box">
              <Search size={18} aria-hidden="true" />
              <input
                id="key-search"
                aria-label={group ? '搜索关联密钥' : '搜索密钥名称、前缀或分组'}
                type="search"
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  setPage(1);
                }}
                placeholder={group ? '搜索名称、前缀或模型' : '名称、前缀、分组或模型'}
              />
            </div>
            <select
              aria-label="密钥状态"
              value={filter}
              onChange={(e) => {
                setFilter(e.target.value);
                setPage(1);
              }}
            >
              <option value="all">全部状态</option>
              {Object.entries(labels)
                .filter(([value]) => value !== 'revoked')
                .map(([value, label]) => (
                  <option key={value} value={value}>
                    {label}
                  </option>
                ))}
            </select>
            <label className="key-mobile-sort">
              <span className="visually-hidden">密钥排序</span>
              <select
                value={`${sort.field}:${sort.asc ? 'asc' : 'desc'}`}
                onChange={(event) => {
                  const [field, direction] = event.target.value.split(':');
                  setSort({ field: field as KeySortField, asc: direction === 'asc' });
                  setPage(1);
                }}
              >
                {(
                  [
                    ['createdAt', '创建时间'],
                    ['lastAuthenticatedAt', '最近鉴权'],
                    ['name', '名称'],
                    ['state', '状态'],
                  ] as const
                ).flatMap(([field, label]) => [
                  <option key={`${field}:desc`} value={`${field}:desc`}>
                    {label}降序
                  </option>,
                  <option key={`${field}:asc`} value={`${field}:asc`}>
                    {label}升序
                  </option>,
                ])}
              </select>
            </label>
            <div className="key-toolbar-actions">
              {!group && (
                <ApiKeyTransfer
                  token={token}
                  groups={operations.groups}
                  disabled={busy || !data}
                  busyChanged={(value) => setPending(value ? 'transfer' : '')}
                  imported={() => {
                    refreshList();
                    clearFilters();
                    onChange();
                  }}
                />
              )}
              <a href={'?' + guideParams} className="button secondary">
                <BookOpen size={16} aria-hidden="true" />
                接入指南
              </a>
              <button
                ref={createButton}
                className="button primary"
                onClick={openCreate}
                title={group?.enabled === false ? '请先启用当前分组' : undefined}
                disabled={busy || !data || group?.enabled === false}
              >
                <Plus size={17} aria-hidden="true" />
                创建 API Key
              </button>
            </div>
          </div>

          <div
            className={`key-table-scroll${rows.length ? '' : ' is-empty'}`}
            tabIndex={0}
            role="region"
            aria-label={group ? '关联密钥列表' : 'API 密钥列表，可横向滚动'}
          >
            <table className="key-table" aria-label={group ? '关联密钥' : 'API 密钥'}>
              <thead>
                <tr>
                  <th
                    scope="col"
                    aria-sort={
                      sort.field === 'name' ? (sort.asc ? 'ascending' : 'descending') : 'none'
                    }
                  >
                    <button onClick={() => sortBy('name')}>
                      名称
                      <ArrowUpDown size={13} />
                    </button>
                  </th>
                  <th scope="col">API Key</th>
                  <th
                    scope="col"
                    aria-sort={
                      sort.field === 'state' ? (sort.asc ? 'ascending' : 'descending') : 'none'
                    }
                  >
                    <button onClick={() => sortBy('state')}>
                      状态
                      <ArrowUpDown size={13} />
                    </button>
                  </th>
                  {!group && <th scope="col">分组</th>}
                  <th scope="col">调用方并发</th>
                  <th
                    scope="col"
                    aria-sort={
                      sort.field === 'createdAt' ? (sort.asc ? 'ascending' : 'descending') : 'none'
                    }
                  >
                    <button onClick={() => sortBy('createdAt')}>
                      创建时间
                      <ArrowUpDown size={13} />
                    </button>
                  </th>
                  <th
                    scope="col"
                    aria-sort={
                      sort.field === 'lastAuthenticatedAt'
                        ? sort.asc
                          ? 'ascending'
                          : 'descending'
                        : 'none'
                    }
                  >
                    <button onClick={() => sortBy('lastAuthenticatedAt')}>
                      最近鉴权
                      <ArrowUpDown size={13} />
                    </button>
                  </th>
                  <th scope="col">操作</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((key) => (
                  <ApiKeyRow
                    key={key.id}
                    value={key}
                    switching={pending === `switch:${key.id}`}
                    groups={key.groupIds.map((id) => groupsById.get(id))}
                    busy={busy}
                    confirmedRevision={confirm?.id === key.id ? confirm.revision : undefined}
                    change={change}
                    remove={remove}
                    copy={copy}
                    scoped={!!group}
                    onUse={(button) => void openUsage(key, button)}
                    onEdit={(button) => {
                      editButton.current = button;
                      setEditing(key);
                      setConfirm(null);
                    }}
                    onConfirm={(open) => {
                      setConfirm(open ? { id: key.id, revision: key.revision } : null);
                      if (open) setEditing(null);
                    }}
                  />
                ))}
                {!rows.length ? (
                  <tr>
                    <td colSpan={group ? 7 : 8}>
                      <div className="compact-empty">
                        {!data ? (
                          <LoaderCircle className="spin" size={22} aria-hidden="true" />
                        ) : (
                          <KeyRound size={27} aria-hidden="true" />
                        )}
                        <p>
                          {!data
                            ? loadError
                              ? '密钥列表暂时无法读取。'
                              : '正在读取密钥…'
                            : search || filter !== 'all'
                              ? group
                                ? '没有匹配的密钥'
                                : '没有符合筛选条件的密钥。'
                              : group
                                ? '此分组暂无关联密钥'
                                : '创建第一个调用方密钥，为客户端分配访问范围。'}
                        </p>
                        {data && (search || filter !== 'all') ? (
                          <button
                            type="button"
                            className="button secondary"
                            onClick={() => {
                              setSearch('');
                              setFilter('all');
                              setPage(1);
                            }}
                          >
                            清除筛选
                          </button>
                        ) : loadError ? (
                          <button
                            type="button"
                            className="button secondary"
                            onClick={() => refreshList()}
                          >
                            重新读取
                          </button>
                        ) : null}
                      </div>
                    </td>
                  </tr>
                ) : null}
              </tbody>
            </table>
          </div>
          <div className="key-table-footer">
            <span>共 {total} 个密钥</span>
            {total > 10 ? (
              <select
                aria-label="每页条数"
                value={pageSize}
                onChange={(e) => {
                  setPageSize(Number(e.target.value));
                  changePage(1);
                }}
              >
                {[10, 20, 50].map((size) => (
                  <option key={size} value={size}>
                    {size} 条/页
                  </option>
                ))}
              </select>
            ) : null}
            {pages > 1 ? (
              <>
                <button
                  className="icon-action"
                  aria-label="上一页"
                  disabled={currentPage <= 1}
                  onClick={() => changePage(currentPage - 1)}
                >
                  <ChevronLeft size={17} />
                </button>
                {Array.from(
                  { length: Math.min(5, pages) },
                  (_, i) => Math.min(Math.max(1, currentPage - 2), Math.max(1, pages - 4)) + i,
                ).map((number) => (
                  <button
                    key={number}
                    className={`key-page-button ${currentPage === number ? 'selected' : ''}`}
                    aria-current={currentPage === number ? 'page' : undefined}
                    aria-label={`第 ${number} 页`}
                    onClick={() => changePage(number)}
                  >
                    {number}
                  </button>
                ))}
                <button
                  className="icon-action"
                  aria-label="下一页"
                  disabled={currentPage >= pages}
                  onClick={() => changePage(currentPage + 1)}
                >
                  <ChevronRight size={17} />
                </button>
                <span className="helper">
                  {currentPage} / {pages}
                </span>
              </>
            ) : null}
          </div>
        </section>
      </div>
      {editing ? (
        <KeyEditor
          value={editing}
          groups={operations.groups}
          disabled={busy}
          save={(values) => saveKey(editing, values)}
          close={() => {
            setEditing(null);
            if (editButton.current?.isConnected) editButton.current.focus();
            else createButton.current?.focus();
          }}
        />
      ) : null}
      {usage && connection ? (
        <KeyUsage
          token={token}
          key={usage.id}
          value={usageKey ?? undefined}
          data={connection}
          allowPublicAccess={allowPublicAccess}
          close={closeUsage}
        />
      ) : null}
      <CreateKeyDialog
        token={token}
        groups={operations.groups}
        initialGroup={group?.id}
        createDialog={createDialog}
        nameInput={nameInput}
        busy={busy}
        creating={pending === 'create'}
        ready={!!data}
        onCreating={(value) => setPending(value ? 'create' : '')}
        onClose={() => {
          setCreateOpen(false);
          createButton.current?.focus();
        }}
        onCreated={(result) => {
          if (!group)
            setData((current) =>
              current
                ? { ...current, keys: [{ ...result.key, secret: result.secret }, ...current.keys] }
                : current,
            );
          notify(`“${result.key.name}”创建成功。`);
          if (group && !result.key.groupIds.includes(group.id)) {
            goTo('?view=keys&group=' + encodeURIComponent(result.key.groupId));
            return;
          }
          setSort({ field: 'createdAt', asc: false });
          clearFilters();
          refreshList();
        }}
      />
    </div>
  );
}
