import { useToast } from './Toast';
import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Power, X } from 'lucide-react';
import { api, type AdminSession } from './api';

export type ServiceAction = 'stop' | 'restart';

export function RestartStatus() {
  const [timedOut, setTimedOut] = useState(false);
  useEffect(() => {
    if (timedOut) return;
    const controller = new AbortController();
    let timer: number;
    const probe = async () => {
      try {
        const session = await api<AdminSession>('', '/session', undefined, controller.signal);
        if (!controller.signal.aborted && typeof session?.requiresToken === 'boolean') {
          window.location.reload();
          return;
        }
      } catch {
        // The management listener is unavailable during restart.
      }
      if (!controller.signal.aborted) timer = window.setTimeout(probe, 1000);
    };
    timer = window.setTimeout(probe, 1000);
    const deadline = window.setTimeout(() => setTimedOut(true), 60000);
    return () => {
      controller.abort();
      window.clearTimeout(timer);
      window.clearTimeout(deadline);
    };
  }, [timedOut]);
  return (
    <main className="connect-screen">
      <section className="connect-panel" role="status">
        <h1>{timedOut ? '暂时无法连接中转站' : '中转站正在重启'}</h1>
        {timedOut ? (
          <>
            <p>请检查服务日志。如果服务已退出，请双击“启动中转站”。</p>
            <button className="button primary" onClick={() => setTimedOut(false)}>
              重试连接
            </button>
          </>
        ) : (
          <p>正在清理任务并重新启动服务。连接恢复后，本页会自动刷新。</p>
        )}
      </section>
    </main>
  );
}

export function StopService({
  token,
  disabled,
  accepted,
}: {
  token: string;
  disabled: boolean;
  accepted: (action: ServiceAction) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const [pending, setPending] = useState<ServiceAction | null>(null);
  const busy = pending !== null;
  const notify = useToast();
  const submit = async (action: ServiceAction) => {
    if (busy) return;
    setPending(action);
    try {
      await api(token, `/service/${action}`, {});
      dialog.current?.close();
      accepted(action);
    } catch (cause) {
      notify(
        cause instanceof Error ? cause.message : '无法确认操作结果，请检查服务状态。',
        'error',
      );
    } finally {
      setPending(null);
    }
  };
  return (
    <>
      <button
        type="button"
        className="toolbar-icon sidebar-stop-service"
        title="停止中转站"
        aria-label="停止中转站"
        aria-haspopup="dialog"
        disabled={disabled || busy}
        onClick={() => {
          dialog.current?.showModal();
          cancelButton.current?.focus();
        }}
      >
        <Power size={18} aria-hidden="true" />
      </button>
      {createPortal(
        <dialog
          className="stop-service-dialog"
          ref={dialog}
          aria-labelledby="stop-service-title"
          aria-describedby="stop-service-help"
          onCancel={(event) => {
            if (busy) event.preventDefault();
          }}
        >
          <div className="section-heading">
            <h2 id="stop-service-title">停止或重启中转站？</h2>
            <button
              type="button"
              className="toolbar-icon"
              aria-label="关闭停止服务窗口"
              disabled={busy}
              onClick={() => dialog.current?.close()}
            >
              <X size={18} aria-hidden="true" />
            </button>
          </div>
          <div className="dialog-body">
            <p id="stop-service-help">
              停止和重启都会关闭所有客户端入口和管理后台。排队请求会取消，正在执行的推理会中断，并回收本服务管理的后端实例。如已启动桌面调试，其窗口会保留，但调试连接将断开。
            </p>
            <p>重启后本页会自动刷新。停止后需双击“启动中转站”才能再次使用。</p>

            <div className="row-actions">
              <button
                ref={cancelButton}
                className="button secondary"
                autoFocus
                disabled={busy}
                onClick={() => dialog.current?.close()}
              >
                继续运行
              </button>
              <button
                className="button secondary"
                disabled={busy}
                onClick={() => void submit('restart')}
              >
                {pending === 'restart' ? '正在提交…' : '确认重启'}
              </button>
              <button className="button danger" disabled={busy} onClick={() => void submit('stop')}>
                {pending === 'stop' ? '正在提交…' : '确认停止'}
              </button>
            </div>
          </div>
        </dialog>,
        document.body,
      )}
    </>
  );
}
