import { useEffect, useState } from 'react';
import { watchResource, type ClientKeys, type KeyOperations } from './api';
import { useQueryState, useQueryNumber } from './navigation';
import { pollWhileVisible } from './pollWhileVisible';

export type KeySortField = 'name' | 'state' | 'createdAt' | 'lastAuthenticatedAt';
export function useApiKeyList(
  token: string,
  refreshVersion: number,
  connectionOnly: boolean,
  groups: KeyOperations['groups'],
) {
  const [data, setData] = useState<ClientKeys | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [loadError, setLoadError] = useState('');
  const [filter, setFilter] = useQueryState('state', 'all');
  const [search, setSearch] = useQueryState('q', '');
  const [page, setPage] = useQueryNumber('page', 1);
  const [pageSize, setPageSize] = useQueryNumber('size', 20);
  const [sort, setSort] = useState<{ field: KeySortField; asc: boolean }>({
    field: 'createdAt',
    asc: false,
  });
  useEffect(() => {
    const controller = new AbortController();
    const read = watchResource<ClientKeys>(
      token,
      connectionOnly ? '/api-keys?connectionOnly=true' : '/api-keys',
    );
    const load = async () => {
      try {
        const next = await read(controller.signal);
        if (!controller.signal.aborted) {
          if (next) setData(next);
          setLoadError('');
        }
      } catch (cause) {
        if (!controller.signal.aborted)
          setLoadError(cause instanceof Error ? cause.message : '密钥列表加载失败');
      }
    };
    pollWhileVisible(load, 15000, controller.signal);
    return () => controller.abort();
  }, [token, refreshVersion, refresh, connectionOnly]);

  const groupsById = new Map(groups.map((group) => [group.id, group]));
  const term = search.toLocaleLowerCase();
  const filtered = (data?.keys ?? []).filter(
    (key) =>
      key.state !== 'revoked' &&
      (filter === 'all' || key.state === filter) &&
      [key.name, key.prefix, groupsById.get(key.groupId)?.name ?? ''].some((value) =>
        value.toLocaleLowerCase().includes(term),
      ),
  );
  filtered.sort((a, b) => {
    const x = a[sort.field] ?? 0,
      y = b[sort.field] ?? 0;
    const compared =
      typeof x === 'string' && typeof y === 'string'
        ? x.localeCompare(y, 'zh-CN')
        : Number(x) - Number(y);
    return (sort.asc ? compared : -compared) || a.id.localeCompare(b.id);
  });
  const sortBy = (field: typeof sort.field) => {
    setSort((current) => ({ field, asc: current.field === field ? !current.asc : true }));
    setPage(1);
  };
  const pages = Math.max(1, Math.ceil(filtered.length / pageSize));
  const currentPage = Math.min(page, pages);
  const rows = filtered.slice((currentPage - 1) * pageSize, currentPage * pageSize);

  function refreshList() {
    setRefresh((current) => current + 1);
  }
  function clearFilters() {
    setPage(1);
    setFilter('all');
    setSearch('');
  }
  return {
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
    total: filtered.length,
    groupsById,
  };
}
