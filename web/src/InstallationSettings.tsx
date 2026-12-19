import { useState } from 'react';
import { Check, CircleAlert, Copy, LoaderCircle, RefreshCw, Terminal } from 'lucide-react';
import { copyText } from './clipboard';
import { api } from './api';
import type { DiagnosticOverview } from './api';
import { ManagedCodexSettings } from './ManagedCodexSettings';
import { InstallationVersions } from './InstallationVersions';

const pathFields = [
  ['appServerExecutable', 'Codex 路径'],
  ['desktopExecutable', '桌面程序路径'],
  ['archive', '应用归档路径（app.asar）'],
] as const;

export function InstallationSettings({
  token,
  data,
  disabled,
  reload,
}: {
  token: string;
  data: DiagnosticOverview;
  disabled: boolean;
  reload: () => void;
}) {
  const [codexPath, setCodexPath] = useState(data.installation?.appServerExecutable ?? '');
  const [mode, setMode] = useState<'automatic' | 'standalone' | 'managed'>(() =>
    data.managedCodex.supported
      ? !data.installation || data.managedCodex.activeVersion
        ? 'managed'
        : 'standalone'
      : data.installation?.manuallyConfigured
        ? 'standalone'
        : 'automatic',
  );
  const standalone = mode !== 'automatic';
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const [copyStatus, setCopyStatus] = useState('');
  const [acceptedId, setAcceptedId] = useState<string | null>(null);
  const installation = data.installation;
  const ready = installation && !data.installationError;
  const clients = data.clients;
  const pending = ready
    ? clients.filter(
        (client) =>
          client.appServerSha256 !== installation.appServerSha256 ||
          client.clientInfo.version !== installation.nativeClientInfo?.version,
      ).length
    : 0;
  const running = [
    ...new Set(
      clients.map((client) => client.appServerVersion?.replace(/^codex-cli /, '') ?? '未知版本'),
    ),
  ].sort();
  const agents = new Map<string, number[]>();
  for (const client of clients) {
    const agent = client.userAgent?.trim() || '实例未上报 UA';
    const pids = agents.get(agent);
    if (pids) pids.push(client.pid);
    else agents.set(agent, [client.pid]);
  }
  const preparation = data.jobs.filter((job) => job.kind === 'prepare').at(-1);
  const accepted = data.jobs.find((job) => job.id === acceptedId);
  const waiting = accepted?.state === 'running' || (!!acceptedId && !accepted && data.busy);
  const busy = disabled || submitting || waiting || data.busy || preparation?.state === 'running';
  const failure = error || (!submitting && !waiting ? preparation?.error?.message : '');

  const prepare = async () => {
    if (busy || mode === 'managed') return;
    setSubmitting(true);
    setError('');
    setAcceptedId(null);
    try {
      const result = await api<{ id: string }>(token, '/jobs', {
        kind: 'prepare',
        ...(standalone ? { paths: { appServerExecutable: codexPath.trim() } } : {}),
      });
      setAcceptedId(result.id);
      reload();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '检测未能开始，请重试。');
    } finally {
      setSubmitting(false);
    }
  };

  const validating = submitting || waiting || preparation?.state === 'running';
  return (
    <section className="runtime-settings" aria-labelledby="installation-title">
      <header className="environment-section-heading">
        <span className="environment-section-icon">
          <Terminal size={20} aria-hidden="true" />
        </span>
        <div>
          <h2 id="installation-title">原生运行环境</h2>
          <p>中转站启动原生进程时使用的 Codex 安装。</p>
        </div>
        <div className="runtime-check-actions">
          {installation && (
            <small className="runtime-check-time">
              <span>上次安装校验</span>
              <span>
                {data.installationCheckedAt
                  ? new Date(data.installationCheckedAt).toLocaleString()
                  : '尚未校验'}
              </span>
            </small>
          )}
          {mode !== 'managed' && (
            <button
              className="button primary"
              type="submit"
              form="installation-form"
              disabled={busy || (standalone && !codexPath.trim())}
            >
              {validating ? (
                <LoaderCircle size={16} className="spin" aria-hidden="true" />
              ) : standalone ? (
                <Check size={16} aria-hidden="true" />
              ) : (
                <RefreshCw size={16} aria-hidden="true" />
              )}
              {standalone ? '校验并保存路径' : installation ? '重新检测安装' : '检测安装'}
            </button>
          )}
        </div>
      </header>
      <form
        id="installation-form"
        className="runtime-form"
        onSubmit={(event) => {
          event.preventDefault();
          void prepare();
        }}
      >
        <div className="runtime-mode-row">
          <div className="compact-select">
            <label htmlFor="installation-mode">运行模式</label>
            <select
              id="installation-mode"
              value={mode}
              disabled={busy}
              aria-describedby="installation-mode-help"
              onChange={(event) => {
                setMode(event.target.value as typeof mode);
                setError('');
              }}
            >
              {data.managedCodex.supported ? (
                <option value="managed">托管安装</option>
              ) : (
                <option value="automatic">自动模式</option>
              )}
              <option value="standalone">独立模式</option>
            </select>
          </div>
          <p id="installation-mode-help" className="helper">
            {mode === 'managed'
              ? '自动下载官方 Linux 程序，集中管理、切换和删除版本。'
              : standalone
                ? '使用指定的 Codex 可执行文件，无需安装桌面应用。'
                : '优先使用已校验的安装路径。首次使用或升级后会自动查找 Codex，无需启动官方桌面。'}
          </p>
        </div>
        {mode === 'managed' ? (
          <ManagedCodexSettings
            token={token}
            runtime={data.managedCodex}
            disabled={disabled}
            globalBusy={data.busy}
            reload={reload}
          />
        ) : standalone ? (
          <div className="account-field runtime-path-field">
            <label htmlFor="installation-codex">Codex 路径</label>
            <input
              id="installation-codex"
              value={codexPath}
              onChange={(event) => setCodexPath(event.target.value)}
              required
              disabled={busy}
              spellCheck={false}
              autoComplete="off"
              aria-describedby="installation-path-help"
            />
            <p id="installation-path-help" className="helper">
              填写中转站所在机器上的绝对路径，无需引号。Windows 为 codex.exe，macOS/Linux 为
              codex。校验仅检查版本与协议连接，不发送模型请求。保存后新进程使用该路径，账户需单独登录。
            </p>
          </div>
        ) : null}
        {mode !== 'managed' ? (
          <>
            {validating ? (
              <p className="runtime-feedback helper" role="status">
                正在校验原生安装…
              </p>
            ) : null}
            {accepted?.state === 'completed' ? (
              <p className="runtime-feedback runtime-saved" role="status">
                安装路径已校验并保存。
              </p>
            ) : null}
            {failure ? (
              <p className="field-error" role="alert">
                {failure} 请检查路径或安装状态后重试。
              </p>
            ) : null}
          </>
        ) : null}
        {data.managedCodex.supported && data.managedCodex.downloadUrl ? (
          <div className="runtime-download-source">
            <span>官方 Linux 下载链接 · {data.managedCodex.latestVersion}</span>
            <a href={data.managedCodex.downloadUrl} target="_blank" rel="noreferrer">
              {data.managedCodex.downloadUrl}
            </a>
            <button
              className="button"
              type="button"
              onClick={() =>
                void copyText(data.managedCodex.downloadUrl!).then(
                  () => setCopyStatus('下载链接已复制。'),
                  () => setCopyStatus('复制失败，请手动选择链接复制。'),
                )
              }
            >
              <Copy size={16} aria-hidden="true" />
              复制下载链接
            </button>
            {copyStatus ? <span role="status">{copyStatus}</span> : null}
            <p className="helper">
              也可手动下载并解压到服务器，再选择独立模式填写 Codex
              二进制路径。有代理时下载使用代理，无代理时直连。
            </p>
          </div>
        ) : null}
      </form>
      <div className={`runtime-current ${ready ? 'ready' : 'unconfigured'}`}>
        <div className="runtime-current-heading">
          <span className={`badge ${ready ? 'success' : 'warning'}`}>
            {ready ? (
              <Check size={14} aria-hidden="true" />
            ) : (
              <CircleAlert size={14} aria-hidden="true" />
            )}
            {data.installationError ? '校验失败' : ready ? '已配置' : '待配置'}
          </span>
          <span>
            {installation
              ? `${ready ? '当前生效' : '上次保存'} · ${data.managedCodex.activeVersion ? '托管安装' : installation.manuallyConfigured ? '独立模式' : '自动模式'}`
              : '尚未准备原生环境'}
          </span>
        </div>
        {data.installationError && (
          <p className="field-error" role="alert">
            {data.installationError.message}
          </p>
        )}
        {installation ? (
          <dl className="runtime-paths">
            <InstallationVersions installation={installation} />
            <div>
              <dt>运行中的后端</dt>
              <dd>
                {running.length ? <code>{running.join(' / ')}</code> : '暂无运行实例'}
                {pending > 0 && (
                  <p className="runtime-pending" role="status">
                    {pending} 个旧实例等待退出。现有请求和工具回调结束后会自动回收。
                  </p>
                )}
              </dd>
            </div>
            <div>
              <dt>原生上游 UA</dt>
              <dd>
                {!agents.size && '原生实例启动后显示'}
                {Array.from(agents, ([agent, pids]) => (
                  <div key={agent}>
                    <code>{agent}</code>
                    {clients.length > 1 && <small> · PID {pids.join('、')}</small>}
                  </div>
                ))}
              </dd>
            </div>
            {pathFields
              .filter(
                ([key]) => installation[key] && (!standalone || key === 'appServerExecutable'),
              )
              .map(([key, label]) => (
                <div key={key}>
                  <dt>{label}</dt>
                  <dd>
                    <code>{installation[key]}</code>
                  </dd>
                </div>
              ))}
          </dl>
        ) : (
          <p className="helper">完成安装配置后即可为账户启动原生进程。</p>
        )}
      </div>
    </section>
  );
}
