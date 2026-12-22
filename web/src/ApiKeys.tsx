import { useToast } from './Toast';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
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
import type { ClientKey, KeyOperations } from './api';
import { KeyEditor } from './KeyEditor';
import { CreateKeyDialog } from './CreateKeyDialog';
import type { KeyEditValues } from './KeyEditor';
import { useQueryState } from './navigation';
import { Tabs } from './ui';
import { ClientConnection } from './ClientConnection';
import { KeyUsage } from './KeyUsage';
import { ApiKeyTransfer } from './ApiKeyTransfer';
import { ApiKeyRow, keyStateLabels as labels } from './ApiKeyRow';
import { useApiKeyList, type KeySortField } from './useApiKeyList';

export function ApiKeys({
  token,
  operations,
  refreshVersion,
  onChange,
  allowPublicAccess,
}: {
  token: string;
  operations: KeyOperations;
  refreshVersion: number;
  onChange: () => void;
  allowPublicAccess: boolean;
}) {
  const [tab] = useQueryState('tab', 'manage');
  const connectionOnly = tab === 'guide';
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
  } = useApiKeyList(token, refreshVersion, connectionOnly, operations.groups);
  const notify = useToast();

  const [pending, setPending] = useState('');
  const [createOpen, setCreateOpen] = useState(false);
  const createDialog = useRef<HTMLDialogElement>(null);
  const createButton = useRef<HTMLButtonElement>(null);
  const [confirm, setConfirm] = useState<Pick<ClientKey, 'id' | 'revision'> | null>(null);
  const [editing, setEditing] = useState<ClientKey | null>(null);
  const [editId, setEditId] = useQueryState('edit', '');
  useEffect(() => {
    if (!editId || !data || connectionOnly || editing || createOpen) return;
    const key = data.keys.find((item) => item.id === editId);
    setEditId('');
    if (key && (key.state === 'active' || key.state === 'paused')) setEditing(key);
    else notify('密钥不存在或已失效，无法编辑。', 'error');
  }, [editId, data, connectionOnly, editing, createOpen, notify, setEditId]);
  const editButton = useRef<HTMLButtonElement | null>(null);
  const [usingKeyId, setUsingKeyId] = useState<string | null>(null);
  const useButton = useRef<HTMLButtonElement | null>(null);
  const closeUsage = useCallback(() => {
    setUsingKeyId(null);
    requestAnimationFrame(() => {
      if (useButton.current?.isConnected && !useButton.current.disabled) useButton.current.focus();
      else createButton.current?.focus();
    });
  }, []);
  const nameInput = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (new URLSearchParams(location.search).get('create') === '1') {
      setCreateOpen(true);
      createDialog.current?.showModal();
      nameInput.current?.focus();
    }
  }, []);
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
  const copy = async (text: string, label: string) => {
    try {
      await copyText(text);
      notify(`${label}已复制。`);
    } catch {
      notify('复制失败，请手动选择下方文本。', 'error');
    }
  };
  return (
    <div className="keys-page">
      <Tabs
        label="客户端接入分类"
        items={[
          { label: 'API 密钥', href: '?view=keys', active: tab !== 'guide' },
          { label: '接入指南', href: '?view=keys&tab=guide', active: tab === 'guide' },
        ]}
      />
      <div hidden={tab !== 'guide'}>
        <ClientConnection token={token} data={data} allowPublicAccess={allowPublicAccess} />
      </div>

      {loadError ? (
        <div className="message error" role="alert">
          {loadError}
        </div>
      ) : null}

      <div className="keys-layout" hidden={tab === 'guide'}>
        <section className="panel key-list" aria-labelledby="api-key-heading">
          <h2 id="api-key-heading" className="visually-hidden">
            API Key
          </h2>
          <div className="key-table-toolbar">
            <div className="key-search-box">
              <Search size={18} aria-hidden="true" />
              <input
                id="key-search"
                aria-label="搜索密钥名称、前缀或分组"
                type="search"
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  setPage(1);
                }}
                placeholder="搜索名称、密钥前缀或分组"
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
              <button
                ref={createButton}
                className="button primary"
                onClick={openCreate}
                disabled={busy || !data}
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
            aria-label="API 密钥列表，可横向滚动"
          >
            <table className="key-table">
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
                  <th scope="col">分组</th>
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
                    group={groupsById.get(key.groupId)}
                    busy={busy}
                    confirmedRevision={confirm?.id === key.id ? confirm.revision : undefined}
                    change={change}
                    remove={remove}
                    copy={copy}
                    onUse={(button) => {
                      useButton.current = button;
                      setUsingKeyId(key.id);
                      setConfirm(null);
                    }}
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
                    <td colSpan={8}>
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
                              ? '没有符合筛选条件的密钥。'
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
                  setPage(1);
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
                  onClick={() => setPage(currentPage - 1)}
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
                    onClick={() => setPage(number)}
                  >
                    {number}
                  </button>
                ))}
                <button
                  className="icon-action"
                  aria-label="下一页"
                  disabled={currentPage >= pages}
                  onClick={() => setPage(currentPage + 1)}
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
      {usingKeyId && data ? (
        <KeyUsage
          token={token}
          key={usingKeyId}
          value={data.keys.find((key) => key.id === usingKeyId)}
          data={data}
          operations={operations}
          allowPublicAccess={allowPublicAccess}
          close={closeUsage}
        />
      ) : null}
      <CreateKeyDialog
        token={token}
        groups={operations.groups}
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
          setData((current) =>
            current
              ? { ...current, keys: [{ ...result.key, secret: result.secret }, ...current.keys] }
              : current,
          );
          notify(`“${result.key.name}”创建成功。`);
          setSort({ field: 'createdAt', asc: false });
          clearFilters();
          refreshList();
        }}
      />
    </div>
  );
}
