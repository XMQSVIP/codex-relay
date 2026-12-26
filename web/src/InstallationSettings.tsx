import { useState } from 'react';
import { Check, CircleAlert, Copy, LoaderCircle, RefreshCw, Terminal } from 'lucide-react';
import { useToast } from './Toast';
import { copyText } from './clipboard';
import { api } from './api';
import type { DiagnosticOverview } from './api';
import { ManagedCodexSettings } from './ManagedCodexSettings';
import { InstallationVersions } from './InstallationVersions';

function RuntimeValue({ label, value }: { label: string; value: string }) {
  const notify = useToast();
  return (
    <div className="runtime-value">
      <code>{value}</code>
      <button
        type="button"
        className="text-button"
        aria-label={'复制' + label}
        title={'复制' + label}
        onClick={() =>
          void copyText(value).then(
            () => notify(label + '已复制', 'success'),
            () => notify('复制失败，请手动选择文本复制。', 'error'),
          )
        }
      >
        <Copy size={15} aria-hidden="true" />
      </button>
    </div>
  );
}

const pathFields = [
  ['appServerExecutable', 'Codex 路径'],
  ['desktopExecutable', '桌面程序路径'],
  ['archive', '应用归档路径（app.asar）'],
] as const;

const modeNames = { automatic: '自动模式', standalone: '独立模式', managed: '托管安装' };
type RuntimeMode = keyof typeof modeNames;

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
  const { managedCodex, installation } = data;
  const automatic = managedCodex.platform !== 'linux';
  const savedMode = !installation
    ? null
    : managedCodex.activeVersion
      ? 'managed'
      : installation.manuallyConfigured
        ? 'standalone'
        : 'automatic';
  const [mode, setMode] = useState<RuntimeMode>(() => {
    const operation = managedCodex.operation;
    if (
      managedCodex.supported &&
      ((!automatic && !installation) ||
        (operation?.finishedAt === null && operation.action !== 'check'))
    )
      return 'managed';
    return savedMode ?? (automatic ? 'automatic' : 'standalone');
  });
  const switching = savedMode !== null && mode !== savedMode;
  const standalone = mode === 'standalone';
  // Saving the managed executable again would still select the managed version.
  const [pathDraft, setPathDraft] = useState<string | null>(null);
  const codexPath =
    pathDraft ?? (managedCodex.activeVersion ? '' : (installation?.appServerExecutable ?? ''));
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const [copyStatus, setCopyStatus] = useState('');
  const [acceptedId, setAcceptedId] = useState<string | null>(null);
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
  const agents = new Map<string | null, number[]>();
  for (const client of clients) {
    const agent = client.userAgent?.trim() || null;
    const pids = agents.get(agent);
    if (pids) pids.push(client.pid);
    else agents.set(agent, [client.pid]);
  }
  const preparation = data.jobs.filter((job) => job.kind === 'prepare').at(-1);
  const accepted = data.jobs.find((job) => job.id === acceptedId);
  const waiting = accepted?.state === 'running' || (!!acceptedId && !accepted && data.busy);
  const busy = disabled || submitting || waiting || data.busy || preparation?.state === 'running';
  const failure = error || (!submitting && !waiting ? accepted?.error?.message : '');

  function selectMode(next: RuntimeMode) {
    setMode(next);
    setError('');
    setAcceptedId(null);
  }

  const prepare = async () => {
    if (busy || mode === 'managed' || (standalone && !codexPath.trim())) return;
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
  const submit = (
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
      {standalone
        ? '校验并保存路径'
        : switching
          ? '检测并启用'
          : installation
            ? '重新检测安装'
            : '检测安装'}
    </button>
  );
  return (
    <section className="panel runtime-settings" aria-labelledby="installation-title">
      <header className="environment-section-heading">
        <span className="environment-section-icon">
          <Terminal size={20} aria-hidden="true" />
        </span>
        <div>
          <h2 id="installation-title">原生运行环境</h2>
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
          {mode === 'automatic' && !switching && submit}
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
              onChange={(event) => selectMode(event.target.value as RuntimeMode)}
            >
              {automatic && <option value="automatic">自动模式</option>}
              {managedCodex.supported && <option value="managed">托管安装</option>}
              <option value="standalone">独立模式</option>
            </select>
          </div>
          {switching ? (
            <div className="runtime-mode-change">
              <span id="installation-mode-help" aria-live="polite">
                <span className="badge warning">待启用</span>
                {ready ? '当前仍为' : '上次保存为'}
                {modeNames[savedMode]}
              </span>
              {mode === 'automatic' && submit}
              <button
                type="button"
                className="text-button"
                disabled={busy}
                onClick={() => {
                  setPathDraft(null);
                  selectMode(savedMode);
                }}
              >
                取消切换
              </button>
            </div>
          ) : (
            <p id="installation-mode-help" className="helper">
              {mode === 'managed'
                ? '仅供中转站使用，不影响桌面应用或系统命令。'
                : standalone
                  ? '使用指定的 Codex 可执行文件，无需安装桌面应用。'
                  : '优先使用已校验的安装路径。首次使用或升级后会自动查找 Codex，无需启动官方桌面。'}
            </p>
          )}
        </div>
        {mode === 'managed' || managedCodex.operation?.finishedAt === null ? (
          <ManagedCodexSettings
            token={token}
            runtime={managedCodex}
            progressOnly={mode !== 'managed'}
            disabled={disabled}
            globalBusy={data.busy}
            reload={reload}
          />
        ) : null}
        {standalone ? (
          <div className="account-field runtime-path-field">
            <label htmlFor="installation-codex">Codex 路径</label>
            <div className="runtime-path-controls">
              <input
                id="installation-codex"
                value={codexPath}
                onChange={(event) => {
                  setPathDraft(event.target.value);
                  setAcceptedId(null);
                  setError('');
                }}
                required
                disabled={busy}
                spellCheck={false}
                autoComplete="off"
                aria-describedby="installation-path-help"
              />
              {submit}
            </div>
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
            {accepted?.state === 'completed' && ready && !switching ? (
              <p className="runtime-feedback runtime-saved" role="status">
                安装路径已校验并保存。
              </p>
            ) : null}
            {accepted?.state === 'completed' && standalone && savedMode === 'managed' ? (
              <p className="field-error" role="alert">
                该路径属于托管版本。要启用独立模式，请选择其他 Codex 可执行文件。
              </p>
            ) : null}
            {failure ? (
              <p className="field-error" role="alert">
                {failure} 请检查路径或安装状态后重试。
              </p>
            ) : null}
          </>
        ) : null}
        {managedCodex.supported && managedCodex.downloadUrl && mode !== 'automatic' ? (
          <details open={mode === 'standalone'}>
            <summary>手动下载 Codex</summary>
            <div className="runtime-download-source">
              <span>
                {managedCodex.downloadUrl.startsWith(
                  'https://github.com/openai/codex/releases/download/',
                )
                  ? 'GitHub 单文件压缩包'
                  : '官方 npm 平台包'}{' '}
                · {managedCodex.latestVersion}
              </span>
              <a href={managedCodex.downloadUrl} target="_blank" rel="noreferrer">
                {managedCodex.downloadUrl}
              </a>
              <button
                className="button"
                type="button"
                onClick={() =>
                  void copyText(managedCodex.downloadUrl!).then(
                    () => setCopyStatus('下载链接已复制。'),
                    () => setCopyStatus('复制失败，请手动选择链接复制。'),
                  )
                }
              >
                <Copy size={16} aria-hidden="true" />
                复制下载链接
              </button>
              {copyStatus ? <span role="status">{copyStatus}</span> : null}
              <p className="helper">也可手动解压到中转站所在电脑，在独立模式填写可执行文件路径。</p>
            </div>
          </details>
        ) : null}
      </form>
      <div className="runtime-current">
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
            {savedMode
              ? `${ready ? '当前生效' : '上次保存'} · ${modeNames[savedMode]}`
              : '尚未准备原生环境'}
          </span>
          <a className="text-button" href="?view=accounts">
            管理账户与接入
          </a>
        </div>
        {data.installationError && (
          <p className="field-error" role="alert">
            {data.installationError.message}
          </p>
        )}
        {installation ? (
          <>
            <dl className="runtime-versions">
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
            </dl>
            <dl className="runtime-paths">
              <div>
                <dt>原生上游 UA</dt>
                <dd>
                  {!agents.size && '原生实例启动后显示'}
                  {Array.from(agents, ([agent, pids]) => (
                    <div key={agent}>
                      {agent ? (
                        <RuntimeValue
                          label={
                            agents.size > 1
                              ? '原生上游 UA（PID ' + pids.join('、') + '）'
                              : '原生上游 UA'
                          }
                          value={agent}
                        />
                      ) : (
                        '实例未上报 UA'
                      )}
                      {clients.length > 1 && <small> · PID {pids.join('、')}</small>}
                    </div>
                  ))}
                </dd>
              </div>
              {pathFields
                .filter(
                  ([key]) =>
                    installation[key] &&
                    (savedMode === 'automatic' || key === 'appServerExecutable'),
                )
                .map(([key, label]) => (
                  <div key={key}>
                    <dt>{label}</dt>
                    <dd>
                      <RuntimeValue label={label} value={installation[key]!} />
                    </dd>
                  </div>
                ))}
            </dl>
          </>
        ) : (
          <p className="helper">完成安装配置后即可为账户启动原生进程。</p>
        )}
      </div>
    </section>
  );
}
