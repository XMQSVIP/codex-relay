import { useEffect, useState } from 'react';
import { ScrollText } from 'lucide-react';
import { api, type ServiceLogSettings } from './api';
import { useToast } from './Toast';

const path = '/settings/service-log';
const fields = [
  ['retentionDays', '保留天数', 1, 90],
  ['fileMiB', '单文件 MiB', 1, 50],
  ['backups', '每类备份数', 0, 2],
] as const;

export function ServiceLogs({ token }: { token: string }) {
  const notify = useToast();
  const [saved, setSaved] = useState<ServiceLogSettings>();
  const [draft, setDraft] = useState<ServiceLogSettings>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const [attempt, reload] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    void api<ServiceLogSettings>(token, path, undefined, controller.signal)
      .then((value) => {
        if (!controller.signal.aborted) {
          setSaved(value);
          setDraft(value);
          setError('');
        }
      })
      .catch((cause) => {
        if (!controller.signal.aborted)
          setError(cause instanceof Error ? cause.message : '加载失败');
      });
    return () => controller.abort();
  }, [token, attempt]);
  useEffect(() => {
    if (!saved?.debugUntil) return;
    const timer = window.setTimeout(
      () => {
        setSaved({ ...saved, level: saved.baseLevel, debugUntil: null });
        setDraft((current) =>
          current?.level === 'DEBUG'
            ? { ...current, level: saved.baseLevel, debugUntil: null }
            : current,
        );
      },
      Math.max(0, saved.debugUntil - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [saved]);
  async function submit(clear: boolean) {
    if (!draft || pending) return;
    if (
      clear &&
      !window.confirm('清空当前管理端口的服务日志和备份？此操作无法撤销，请求记录与统计会保留。')
    )
      return;
    setPending(true);
    setError('');
    try {
      if (clear) {
        await api(token, path + '/clear', { confirmed: true });
        notify('当前端口的服务日志已清空。');
      } else {
        const { revision, level, retentionDays, fileMiB, backups } = draft;
        const next = await api<ServiceLogSettings>(token, path, {
          revision,
          settings: { level, retentionDays, fileMiB, backups },
        });
        setSaved(next);
        setDraft(next);
        notify('服务日志设置已生效。');
      }
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '操作失败');
    } finally {
      setPending(false);
    }
  }
  return (
    <section
      aria-labelledby="service-log-title"
      className="panel request-debug-settings service-logs"
    >
      <header className="environment-tool-heading">
        <ScrollText size={18} aria-hidden="true" />
        <h2 id="service-log-title">服务日志</h2>
      </header>
      {draft && saved ? (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            void submit(false);
          }}
        >
          <label>
            日志等级
            <select
              value={draft.level}
              disabled={pending}
              onChange={(event) =>
                setDraft({ ...draft, level: event.target.value as ServiceLogSettings['level'] })
              }
            >
              <option value="OFF">OFF · 关闭</option>
              <option value="ERROR">ERROR · 错误</option>
              <option value="WARN">WARN · 警告</option>
              <option value="INFO">INFO · 常规</option>
              <option value="DEBUG">DEBUG · 调试 30 分钟</option>
            </select>
          </label>
          <p className="helper">
            {saved.debugUntil
              ? '调试中，' +
                new Date(saved.debugUntil).toLocaleTimeString() +
                ' 恢复 ' +
                saved.baseLevel +
                '。'
              : draft.level === 'DEBUG'
                ? '记录请求耗时和进程复用，30 分钟后恢复 ' + saved.baseLevel + '。'
                : '仅 DEBUG 记录正常请求的详细耗时。'}{' '}
            日志等级不影响请求原文调试和用量统计。
          </p>
          {draft.fileLogging ? (
            <>
              <div className="log-limits">
                {fields.map(([key, label, min, max]) => (
                  <label key={key}>
                    {label}
                    <input
                      type="number"
                      required
                      min={min}
                      max={max}
                      value={Number.isNaN(draft[key]) ? '' : draft[key]}
                      disabled={pending}
                      onChange={(event) =>
                        setDraft({ ...draft, [key]: event.target.valueAsNumber })
                      }
                    />
                  </label>
                ))}
              </div>
              <p className="helper">
                当前管理端口最多{' '}
                {Number.isFinite(draft.fileMiB + draft.backups)
                  ? 2 * draft.fileMiB * (draft.backups + 1)
                  : '—'}{' '}
                MiB。调低上限会立即清理超出的日志。
              </p>
            </>
          ) : (
            <p className="helper">当前输出到控制台，未启用文件日志。</p>
          )}
          <div className="log-actions">
            {draft.fileLogging ? (
              <button
                type="button"
                className="text-button"
                disabled={pending}
                onClick={() => void submit(true)}
              >
                清空服务日志
              </button>
            ) : null}
            <button
              className="button primary"
              disabled={
                pending ||
                (fields.every(([key]) => draft[key] === saved[key]) && draft.level === saved.level)
              }
            >
              保存日志设置
            </button>
          </div>
        </form>
      ) : !error ? (
        <p>正在加载…</p>
      ) : null}
      {error ? (
        <p className="field-error" role="alert">
          {error}{' '}
          <button type="button" className="text-button" onClick={() => reload((n) => n + 1)}>
            重新加载
          </button>
        </p>
      ) : null}
    </section>
  );
}
