import { useEffect, useId, useRef, useState } from 'react';
import { Ellipsis, Pencil, Trash2 } from 'lucide-react';
import type { Group } from './api';

export function GroupActions({
  group,
  disabled,
  rename,
  remove,
}: {
  group: Group;
  disabled: boolean;
  rename: (trigger: HTMLButtonElement) => void;
  remove: (trigger: HTMLButtonElement) => void;
}) {
  const id = useId();
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  const reason =
    group.id === '00000000-0000-0000-0000-000000000000'
      ? '默认分组不能删除'
      : group.memberCount
        ? '请先移走账户'
        : group.active || group.queued
          ? '请等待执行和排队请求结束'
          : '';
  useEffect(() => {
    if (!open) return;
    const position = () => {
      const element = menu.current;
      const button = trigger.current;
      if (!element || !button) return;
      const rect = button.getBoundingClientRect();
      element.style.left = `${Math.max(8, Math.min(rect.right - element.offsetWidth, innerWidth - element.offsetWidth - 8))}px`;
      element.style.top = `${Math.max(8, Math.min(rect.bottom + 4, innerHeight - element.offsetHeight - 8))}px`;
    };
    position();
    menu.current?.querySelector<HTMLButtonElement>('button')?.focus();
    window.addEventListener('resize', position);
    window.addEventListener('scroll', position, true);
    return () => {
      window.removeEventListener('resize', position);
      window.removeEventListener('scroll', position, true);
    };
  }, [open]);
  const act = (action: (button: HTMLButtonElement) => void) => {
    menu.current?.hidePopover();
    if (trigger.current) {
      trigger.current.focus();
      action(trigger.current);
    }
  };
  return (
    <>
      <button
        ref={trigger}
        type="button"
        className="icon-action group-actions-trigger"
        aria-label={`分组操作：${group.name}`}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-controls={id}
        popoverTarget={id}
        title="分组操作"
        disabled={disabled}
        onKeyDown={(event) => {
          if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
            event.preventDefault();
            menu.current?.showPopover();
          }
        }}
      >
        <Ellipsis size={17} aria-hidden="true" />
      </button>
      <div
        ref={menu}
        id={id}
        className="group-actions-menu"
        popover="auto"
        role="menu"
        aria-label={`分组操作：${group.name}`}
        onToggle={(event) => setOpen(event.newState === 'open')}
        onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget)) menu.current?.hidePopover();
        }}
        onKeyDown={(event) => {
          const items = Array.from(
            event.currentTarget.querySelectorAll<HTMLButtonElement>('button:not(:disabled)'),
          );
          const index = items.indexOf(document.activeElement as HTMLButtonElement);
          if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
            event.preventDefault();
            const next =
              event.key === 'Home'
                ? 0
                : event.key === 'End'
                  ? items.length - 1
                  : (index + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
            items[next]?.focus();
          }
        }}
      >
        <button type="button" role="menuitem" tabIndex={-1} onClick={() => act(rename)}>
          <Pencil size={15} aria-hidden="true" />
          重命名
        </button>
        <button
          type="button"
          role="menuitem"
          tabIndex={-1}
          className="group-delete-action"
          disabled={!!reason}
          title={reason || '删除空分组'}
          onClick={() => act(remove)}
        >
          <Trash2 size={15} aria-hidden="true" />
          <span>
            删除分组
            {reason && <small>{reason}</small>}
          </span>
        </button>
      </div>
    </>
  );
}
