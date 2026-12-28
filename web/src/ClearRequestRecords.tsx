import { useToast } from './Toast';
import { useId, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Trash2, X } from 'lucide-react';
import { api } from './api';

export function ClearRequestRecords({
  token,
  disabled,
  onCleared,
}: {
  token: string;
  disabled?: boolean;
  onCleared: (deleted: number) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const heading = useId();
  const description = useId();
  const [pending, setPending] = useState(false);
  const notify = useToast();
  const clear = async () => {
    if (pending || disabled) return;
    setPending(true);
    try {
      const result = await api<{ deleted: number }>(
        token,
        '/requests',
        { confirmed: true },
        undefined,
        'DELETE',
      );
      dialog.current?.close();
      onCleared(result.deleted);
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '清空失败，请重试。', 'error');
    } finally {
      setPending(false);
    }
  };
  return (
    <>
      <button
        ref={button}
        type="button"
        className="toolbar-icon clear-records-button"
        aria-label="清空历史记录"
        title="清空历史记录"
        disabled={disabled || pending}
        onClick={() => {
          dialog.current?.showModal();
          cancelButton.current?.focus();
        }}
      >
        <Trash2 size={17} aria-hidden="true" />
      </button>
      {createPortal(
        <dialog
          ref={dialog}
          className="stop-service-dialog"
          aria-labelledby={heading}
          aria-describedby={description}
          onClose={() => button.current?.focus()}
          onCancel={(event) => {
            if (pending) event.preventDefault();
          }}
        >
          <div className="section-heading">
            <h2 id={heading}>清空请求历史记录？</h2>
            <button
              type="button"
              className="toolbar-icon"
              aria-label="关闭清空记录窗口"
              disabled={pending}
              onClick={() => dialog.current?.close()}
            >
              <X size={18} aria-hidden="true" />
            </button>
          </div>
          <div className="dialog-body">
            <p id={description}>
              将永久删除所有分组、所有时间段内已结束的请求记录，不受当前筛选条件限制。请求图表和
              Token 用量统计会同步更新。此操作无法撤销。
            </p>
            <p>执行中和排队中的请求会保留，结束后正常记录。账户、API Key 和调度设置保持不变。</p>

            <div className="row-actions">
              <button
                ref={cancelButton}
                type="button"
                className="button secondary"
                autoFocus
                disabled={pending}
                onClick={() => dialog.current?.close()}
              >
                取消
              </button>
              <button
                type="button"
                className="button danger"
                disabled={disabled || pending}
                onClick={() => void clear()}
              >
                {pending ? '正在清空…' : '确认清空历史记录'}
              </button>
            </div>
          </div>
        </dialog>,
        document.body,
      )}
    </>
  );
}
