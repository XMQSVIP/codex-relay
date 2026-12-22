import { useEffect, useState } from 'react';
import { timestamp } from './dateRange';
import { pollWhileVisible } from './pollWhileVisible';

const pad = (value: number) => String(value).padStart(2, '0');

// Only the clock redraws each second. The overview remains authoritative for recovery.
export function RecoveryCountdown({ retryAt }: { retryAt: number }) {
  const [, tick] = useState(0);
  useEffect(() => {
    if (retryAt <= Date.now()) return;
    const controller = new AbortController();
    pollWhileVisible(
      async () => {
        tick((n) => n + 1);
        return Date.now() < retryAt;
      },
      1000,
      controller.signal,
      { delayed: true, repeat: (active) => active },
    );
    return () => controller.abort();
  }, [retryAt]);

  const seconds = Math.ceil((retryAt - Date.now()) / 1000);
  if (seconds <= 0) return <>等待恢复检查</>;
  const hours = Math.floor(seconds / 3600);
  return (
    <span className="account-recovery-countdown" title={`最早检查时间：${timestamp(retryAt)}`}>
      {hours > 0 ? `${pad(hours)}:` : ''}
      {pad(Math.floor(seconds / 60) % 60)}:{pad(seconds % 60)} 后检查
    </span>
  );
}
