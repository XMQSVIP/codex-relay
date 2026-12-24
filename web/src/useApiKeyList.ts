import { useEffect, useState } from 'react';
import { watchResource, type ClientKeys, type KeyOperations } from './api';
import { useQueryState, useQueryNumber } from './navigation';
import { pollWhileVisible } from './pollWhileVisible';

export type KeySortField = 'name' | 'state' | 'createdAt' | 'lastAuthenticatedAt';
export function useKeyResource<T>(
  token: string,
  path: string,
  refreshVersion: number,
  interval = 15000,
) {
  const [data, setData] = useState<T | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [loadError, setLoadError] = useState('');
  useEffect(() => {
    const controller = new AbortController();
    const read = watchResource<T>(token, path);
    const load = async () => {
      try {
        const next = await read(controller.signal);
        if (!controller.signal.aborted) {
          if (next) setData(next);
          setLoadError('');
        }
      } catch (cause) {
        if (!controller.signal.aborted)
          setLoadError(cause instanceof Error ? cause.message : '读取失败，请稍后重试。');
      }
    };
    pollWhileVisible(load, interval, controller.signal);
    return () => controller.abort();
  }, [token, refreshVersion, refresh, path, interval]);

  return { data, setData, loadError, refreshList: () => setRefresh((n) => n + 1) };
}

export function useApiKeyList(
  token: string,
  refreshVersion: number,
  groups: KeyOperations['groups'],
  groupId?: string,
) {
  const resource = useKeyResource<ClientKeys | Pick<ClientKeys, 'keys'>>(
    token,
    groupId ? '/groups/' + groupId + '/keys' : '/api-keys',
    refreshVersion,
  );
  const { data } = resource;
  const [filter, setFilter] = useQueryState('state', 'all');
  const [search, setSearch] = useQueryState('q', '');
  const [page, setPage] = useQueryNumber('page', 1);
  const [pageSize, setPageSize] = useQueryNumber('size', 10);
  const [sort, setSort] = useState<{ field: KeySortField; asc: boolean }>({
    field: 'createdAt',
    asc: false,
  });
  const groupsById = new Map(groups.map((group) => [group.id, group]));
  const term = search.trim().toLocaleLowerCase();
  const now = Date.now();
  const filtered = (data?.keys ?? [])
    .map((key) =>
      key.state !== 'revoked' && key.expiresAt !== null && key.expiresAt <= now
        ? { ...key, state: 'expired' as const }
        : key,
    )
    .filter(
      (key) =>
        (!groupId || key.groupIds.includes(groupId)) &&
        key.state !== 'revoked' &&
        (filter === 'all' || key.state === filter) &&
        [
          key.name,
          key.prefix,
          ...key.models,
          ...key.deniedModels,
          ...key.groupIds.map((id) => groupsById.get(id)?.name ?? ''),
        ].some((value) => value.toLocaleLowerCase().includes(term)),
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

  function clearFilters() {
    setPage(1);
    setFilter('all');
    setSearch('');
  }
  return {
    ...resource,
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
