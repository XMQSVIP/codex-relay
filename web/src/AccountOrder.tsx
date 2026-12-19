import { useEffect, useRef, useState } from 'react';
import type { PointerEvent } from 'react';
import { GripVertical } from 'lucide-react';
import type { Account } from './api';
import { useToast } from './Toast';
import './account-order.css';

const storageKey = 'codex-relay.account-order.v1';

function readOrder(): string[] {
  try {
    const value: unknown = JSON.parse(localStorage.getItem(storageKey) ?? '[]');
    if (Array.isArray(value) && value.every((id) => typeof id === 'string')) return value;
  } catch {
    /* Storage can be unavailable or contain invalid data. */
  }
  return [];
}

// Resolve IDs against the latest overview so polling can add, remove or rename
// accounts without retaining stale account data.
function ordered(accounts: Account[], ids: string[]) {
  if (!ids.length) return accounts;
  const remaining = new Map(accounts.map((account) => [account.id, account]));
  const result: Account[] = [];
  for (const id of ids) {
    const account = remaining.get(id);
    if (account) {
      result.push(account);
      remaining.delete(id);
    }
  }
  return result.concat([...remaining.values()]);
}

export function useAccountOrder(accounts: Account[]) {
  const [order, setOrder] = useState(readOrder);
  const notify = useToast();
  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key === storageKey || event.key === null) setOrder(readOrder());
    };
    window.addEventListener('storage', sync);
    return () => window.removeEventListener('storage', sync);
  }, []);
  const sortedAccounts = ordered(accounts, order);
  function move(visible: Account[], source: number, destination: number) {
    if (source === destination || destination < 0 || destination >= visible.length) return;
    // Only reorder the visible slots. A hidden account keeps its original rank.
    const ids = visible.map((item) => item.id);
    const slots = new Set(ids);
    ids.splice(destination, 0, ...ids.splice(source, 1));
    let next = 0;
    const updated = sortedAccounts.map((item) => (slots.has(item.id) ? ids[next++] : item.id));
    setOrder(updated);
    try {
      localStorage.setItem(storageKey, JSON.stringify(updated));
    } catch {
      notify('浏览器无法保存顺序，本次调整仅在当前页面生效。', 'error');
    }
  }
  return { sortedAccounts, move };
}

type GripProps = {
  account: Account;
  index: number;
  visible: Account[];
  move: (visible: Account[], source: number, destination: number) => void;
};

export function AccountGrip({ account, index, visible, move }: GripProps) {
  const cancel = useRef<(() => void) | null>(null);
  useEffect(() => () => cancel.current?.(), []);

  function start(event: PointerEvent<HTMLButtonElement>) {
    if (!event.isPrimary || event.button !== 0 || cancel.current) return;
    const grip: HTMLButtonElement = event.currentTarget;
    const row = grip.closest('li')!;
    const list = row.parentElement!;
    const pointerId = event.pointerId;
    const origin = event.clientY;
    let y = origin;
    let x = event.clientX;
    let frame = 0;
    let target: HTMLElement | null = null;
    const scope = new AbortController();
    const options = { signal: scope.signal };
    grip.setPointerCapture(pointerId);

    function track() {
      frame = 0;
      const bounds = list.getBoundingClientRect();
      const el = document.elementFromPoint(x, y)?.closest<HTMLElement>('li[data-account-id]');
      const next = el?.parentElement === list && el !== row ? el : null;
      if (target !== next) {
        target?.removeAttribute('data-drop');
        target = next;
        if (target)
          target.dataset.drop =
            row.compareDocumentPosition(target) & Node.DOCUMENT_POSITION_FOLLOWING
              ? 'after'
              : 'before';
      }
      if (x < bounds.left || x > bounds.right) return;
      const step =
        y < 48 && bounds.top < 0
          ? -12
          : y > innerHeight - 48 && bounds.bottom > innerHeight
            ? 12
            : 0;
      if (step) {
        window.scrollBy(0, step);
        frame = requestAnimationFrame(track);
      }
    }

    function clear() {
      scope.abort();
      cancelAnimationFrame(frame);
      target?.removeAttribute('data-drop');
      row.classList.remove('account-dragging');
      if (grip.hasPointerCapture(pointerId)) grip.releasePointerCapture(pointerId);
      cancel.current = null;
    }
    cancel.current = clear;
    window.addEventListener('blur', clear, options);
    window.addEventListener(
      'keydown',
      (e) => {
        if (e.key === 'Escape') clear();
      },
      options,
    );
    grip.addEventListener('lostpointercapture', clear, options);
    grip.addEventListener('pointercancel', clear, options);
    grip.addEventListener(
      'pointermove',
      (e) => {
        if (e.pointerId !== pointerId) return;
        x = e.clientX;
        y = e.clientY;
        if (Math.abs(y - origin) < 4 && !row.classList.contains('account-dragging')) return;
        row.classList.add('account-dragging');
        if (!frame) frame = requestAnimationFrame(track);
      },
      options,
    );
    grip.addEventListener(
      'pointerup',
      (e) => {
        if (e.pointerId !== pointerId) return;
        const drop = document
          .elementFromPoint(e.clientX, e.clientY)
          ?.closest<HTMLElement>('li[data-account-id]');
        const active = row.classList.contains('account-dragging');
        clear();
        if (active && drop?.parentElement === list)
          move(
            visible,
            index,
            visible.findIndex((item) => item.id === drop.dataset.accountId),
          );
      },
      options,
    );
  }

  return (
    <button
      type="button"
      className="account-grip"
      aria-label={`拖动排序：${account.name}`}
      title={visible.length > 1 ? '拖动排序，或使用上下方向键移动' : '至少显示两个账户才能排序'}
      disabled={visible.length < 2}
      onPointerDown={start}
      onKeyDown={(event) => {
        if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') return;
        event.preventDefault();
        if (cancel.current) return;
        const grip: HTMLButtonElement = event.currentTarget;
        move(visible, index, index + (event.key === 'ArrowUp' ? -1 : 1));
        requestAnimationFrame(() => {
          grip.focus({ preventScroll: true });
          grip.scrollIntoView({ block: 'nearest' });
        });
      }}
    >
      <GripVertical size={17} aria-hidden="true" />
    </button>
  );
}
