import { useEffect, useRef, useState } from 'react';
import { pollWhileVisible } from '../pollWhileVisible';
import { watchResource } from '../api';
import type { RequestPage, Statistics } from '../api';
import { dateBounds } from '../dateRange';
import { goTo } from '../navigation';

export const STATISTICS_REFRESH_SECONDS = 30;

export interface StatisticsExtraFilters {
  keyId: string;
  model: string;
  errorCode: string;
  keyName: string;
  accountName: string;
  groupName: string;
}

interface StatisticsQuery {
  recordsOnly: boolean;
  token: string;
  startDate: string;
  endDate: string;
  groupId: string;
  accountId: string;
  kind: string;
  status: string;
  page: number;
  pageSize: number;
  refreshVersion: number;
  extra: StatisticsExtraFilters;
}

// Each query owns its controller and next poll. Changing filters, clearing
// records or unmounting must prevent an older response from restoring stale data.
export function useStatisticsData({
  recordsOnly,
  token,
  startDate,
  endDate,
  groupId,
  accountId,
  kind,
  status,
  page,
  pageSize,
  refreshVersion,
  extra: { keyId, model, errorCode, keyName, accountName, groupName },
}: StatisticsQuery) {
  const statisticsRequest = useRef<AbortController | null>(null);
  const [manualRefresh, setManualRefresh] = useState(0);
  const [recordsVersion, setRecordsVersion] = useState(0);
  const refreshSeconds = STATISTICS_REFRESH_SECONDS;
  const [data, setData] = useState<Statistics | RequestPage | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    const controller = new AbortController();
    statisticsRequest.current = controller;
    setData(null);
    setLoading(true);
    const bounds = dateBounds(startDate, endDate);
    if (!bounds) {
      setError('日期范围无效，请重新选择开始和结束日期。');
      setLoading(false);
      return () => controller.abort();
    }
    const params = new URLSearchParams({
      from: String(bounds.from),
      to: String(bounds.to),
      page: String(page),
      pageSize: String(pageSize),
    });
    if (recordsOnly) params.set('recordsOnly', 'true');
    else params.set('summaryOnly', 'true');
    for (const [key, value] of Object.entries({
      groupId,
      accountId,
      kind,
      status,
      keyId,
      model,
      errorCode,
      keyName,
      accountName,
      groupName,
    }))
      if (value) params.set(key, value);
    const read = watchResource<Statistics | RequestPage>(token, `/statistics?${params}`);
    const load = async () => {
      try {
        const next = await read(controller.signal);
        if (!controller.signal.aborted) {
          setError('');
          if (!next) return;
          setData(next);
          if (next.page !== page) {
            const url = new URLSearchParams(location.search);
            url.set('page', String(next.page));
            goTo(`?${url}`, true);
          }
        }
      } catch (e) {
        if (!controller.signal.aborted) setError(e instanceof Error ? e.message : '统计加载失败');
      } finally {
        if (!controller.signal.aborted) setLoading(false);
      }
    };
    pollWhileVisible(load, refreshSeconds * 1000, controller.signal);
    return () => controller.abort();
  }, [
    recordsOnly,
    token,
    startDate,
    endDate,
    refreshSeconds,
    manualRefresh,
    groupId,
    accountId,
    kind,
    status,
    page,
    pageSize,
    refreshVersion,
    keyId,
    model,
    errorCode,
    keyName,
    accountName,
    groupName,
    recordsVersion,
  ]);
  const invalidateRecords = () => {
    statisticsRequest.current?.abort();
    setData(null);
    setRecordsVersion((value) => value + 1);
  };
  return {
    data: data && 'trend' in data ? data : null,
    pageData: data,
    error,
    loading,
    invalidateRecords,
    refresh: () => setManualRefresh((value) => value + 1),
  };
}
