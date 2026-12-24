import { useState } from 'react';
import { Download, LoaderCircle, Play, RefreshCw, Trash2, X } from 'lucide-react';
import { api, type ManagedCodex } from './api';
import { ActivationSwitch } from './ActivationSwitch';

type Action = NonNullable<ManagedCodex['operation']>['action'];
const systemNames = { windows: 'Windows', macos: 'macOS', linux: 'Linux' };
const cancellable = new Set([
  'checking',
  'downloading',
  'verifying',
  'extracting',
  'starting',
  'waiting',
]);
const mib = (bytes: number) => `${(bytes / 1024 / 1024).toFixed(1)} MB`;

// The server accepts canonical numeric major.minor.patch components up to u64.
function olderThan(candidate: string, active: string) {
  const parts = candidate.split('.');
  const current = active.split('.');
  for (let i = 0; i < 3; i++) {
    if (parts[i] !== current[i]) return BigInt(parts[i]) < BigInt(current[i]);
  }
  return false;
}

export function ManagedCodexSettings({
  token,
  runtime,
  progressOnly,
  disabled,
  globalBusy,
  reload,
}: {
  token: string;
  runtime: ManagedCodex;
  progressOnly: boolean;
  disabled: boolean;
  globalBusy: boolean;
  reload: () => void;
}) {
  const [submitting, setSubmitting] = useState(false);
  const [savingUpgrade, setSavingUpgrade] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [error, setError] = useState('');
  const [deleteVersion, setDeleteVersion] = useState<string | null>(null);
  const operation = runtime.operation;
  const running = !!operation && operation.finishedAt === null;
  const busy = disabled || globalBusy || submitting || running || savingUpgrade;
  const current = !!runtime.latestVersion && runtime.latestVersion === runtime.activeVersion;
  const behind =
    !!runtime.latestVersion &&
    !!runtime.activeVersion &&
    olderThan(runtime.latestVersion, runtime.activeVersion);
  const downloaded = runtime.versions.find((item) => item.version === runtime.latestVersion);

  async function saveAutoUpgrade(autoUpgrade: boolean) {
    if (busy) return;
    setSavingUpgrade(true);
    setError('');
    try {
      await api(token, '/native-runtime/settings', { autoUpgrade });
      reload();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '自动升级设置未能保存，请重试。');
    } finally {
      setSavingUpgrade(false);
    }
  }

  async function perform(action: Action, version?: string) {
    if (busy) return;
    setSubmitting(true);
    setError('');
    try {
      await api<{ id: string }>(token, '/native-runtime/actions', {
        action,
        ...(version ? { version } : {}),
      });
      setDeleteVersion(null);
      reload();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '操作未能开始，请重试。');
    } finally {
      setSubmitting(false);
    }
  }

  async function cancel() {
    if (!operation || cancelling) return;
    setCancelling(true);
    setError('');
    try {
      await api(token, '/native-runtime/cancel', { id: operation.id });
      reload();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '取消失败，请重试。');
    } finally {
      setCancelling(false);
    }
  }

  const feedback = (
    <>
      {submitting || running ? (
        <div className="managed-codex-progress">
          <div className="managed-codex-progress-heading">
            <p role="status">
              <LoaderCircle size={16} className="spin" aria-hidden="true" />
              {operation?.message || '正在提交操作…'}
            </p>
            {running && cancellable.has(operation.phase) ? (
              <button
                className="button"
                type="button"
                disabled={disabled || cancelling}
                onClick={() => void cancel()}
              >
                <X size={16} aria-hidden="true" />
                {cancelling ? '正在取消…' : '取消操作'}
              </button>
            ) : null}
          </div>
          {operation?.phase === 'downloading' ? (
            <>
              <progress
                aria-label="Codex 下载进度"
                max={operation.totalBytes || 1}
                value={
                  operation.totalBytes
                    ? Math.min(operation.downloadedBytes, operation.totalBytes)
                    : undefined
                }
              />
              <p className="helper">
                已下载 {mib(operation.downloadedBytes)}
                {operation.totalBytes ? ` / ${mib(operation.totalBytes)}` : ''}
              </p>
            </>
          ) : null}
        </div>
      ) : operation?.message &&
        !runtime.error &&
        !(operation.action === 'check' && operation.phase === 'completed') ? (
        <p className="runtime-feedback runtime-saved" role="status">
          {operation.message}
        </p>
      ) : null}
      {error || runtime.error ? (
        <p className="field-error" role="alert">
          {error || runtime.error?.message}
        </p>
      ) : null}
    </>
  );
  if (progressOnly) return <div className="managed-codex">{feedback}</div>;

  const needsRepair = runtime.versions.some((item) => item.needsRepair);
  const canSwitch = !current && !behind && !downloaded?.needsRepair;
  const interruption = (
    <p className="helper">手动切换版本会中断原生请求、待处理的工具回调和登录。</p>
  );
  return (
    <section className="managed-codex" aria-label="Codex 版本管理">
      <div className="managed-codex-heading">
        <h3>
          官方 Codex · {systemNames[runtime.platform]}{' '}
          {runtime.architecture === 'arm64' ? 'ARM64' : 'x64'}
        </h3>
        {runtime.activeVersion && (
          <span className={current && !downloaded?.needsRepair ? 'badge success' : 'badge'}>
            当前 {runtime.activeVersion}
            {current && !downloaded?.needsRepair && ' · 已是最新版本'}
          </span>
        )}
      </div>
      {!runtime.activeVersion && <p className="helper">首次安装需手动确认，检查更新不会安装。</p>}
      {canSwitch && interruption}
      <div className="managed-codex-controls">
        <div className="managed-codex-toolbar">
          <button
            className="button"
            type="button"
            disabled={busy}
            onClick={() => void perform('check')}
          >
            <RefreshCw size={16} aria-hidden="true" />
            检查更新
          </button>
          {behind && <span className="helper">当前版本高于更新源版本 {runtime.latestVersion}</span>}
          {canSwitch && (
            <button
              className="button primary"
              type="button"
              disabled={busy}
              onClick={() => void perform('install', runtime.latestVersion ?? undefined)}
            >
              {downloaded ? (
                <Play size={16} aria-hidden="true" />
              ) : (
                <Download size={16} aria-hidden="true" />
              )}
              {downloaded
                ? '启用最新版本'
                : runtime.activeVersion
                  ? '下载并启用新版'
                  : '安装并启用 Codex'}
              {runtime.latestVersion && ' ' + runtime.latestVersion}
            </button>
          )}
          <span className="helper">
            {runtime.checkedAt
              ? `上次检查：${new Date(runtime.checkedAt).toLocaleString()}`
              : '尚无成功检查记录'}
          </span>
        </div>
        <div className="managed-codex-toolbar">
          <ActivationSwitch
            label="自动升级"
            enabled={runtime.autoUpgrade}
            pending={savingUpgrade}
            disabled={busy}
            describedBy="managed-auto-upgrade-help"
            onChange={(enabled) => void saveAutoUpgrade(enabled)}
          >
            自动升级
          </ActivationSwitch>
          <p className="helper" id="managed-auto-upgrade-help">
            {runtime.autoUpgrade
              ? '每日检查并下载新版，原生账户空闲时启用。'
              : '仅检查更新，需手动升级。'}
          </p>
        </div>
      </div>
      {feedback}
      {needsRepair || runtime.versions.some((item) => item.version !== runtime.activeVersion) ? (
        <details className="managed-codex-versions" open={needsRepair}>
          <summary>已安装版本（{runtime.versions.length}）</summary>
          {!canSwitch && interruption}
          {needsRepair && (
            <p className="helper">
              修复会重新下载同版本程序，保留当前选择和回退记录。请先停止使用该版本的账户实例，并在原生账户空闲时修复。
            </p>
          )}
          <p className="helper">
            切换成功后只保留当前版和上一版。点击上一版的“启用”即可回退。仍在使用的更早版本会在空闲后清理。
            {runtime.autoUpgrade && '回退后，自动升级会跳过刚退掉的版本。'}
          </p>
          <ul>
            {runtime.versions.map((item) => {
              const active = item.version === runtime.activeVersion;
              return (
                <li key={item.version}>
                  <div className="managed-codex-version-label">
                    <code>{item.version}</code>
                    {item.needsRepair && <span className="badge warning">需要修复</span>}
                    {active ? (
                      <span className="badge success">当前启用</span>
                    ) : item.inUse ? (
                      <span className="badge warning">进程使用中</span>
                    ) : (
                      <span className="badge">已安装</span>
                    )}
                  </div>
                  <div className="managed-codex-version-actions">
                    {item.needsRepair ? (
                      <button
                        className="button"
                        type="button"
                        disabled={busy || item.inUse}
                        aria-label={`修复 Codex ${item.version}`}
                        onClick={() => void perform('repair', item.version)}
                      >
                        <Download size={15} aria-hidden="true" />
                        修复
                      </button>
                    ) : (
                      <button
                        className="button"
                        type="button"
                        disabled={busy || active}
                        aria-label={`启用 Codex ${item.version}`}
                        onClick={() => void perform('activate', item.version)}
                      >
                        <Play size={15} aria-hidden="true" />
                        启用
                      </button>
                    )}
                    {deleteVersion === item.version ? (
                      <>
                        <span className="helper">删除此版本的程序文件？</span>
                        <button
                          className="button danger"
                          type="button"
                          disabled={busy}
                          aria-label={`确认删除 Codex ${item.version}`}
                          onClick={() => void perform('remove', item.version)}
                        >
                          确认删除
                        </button>
                        <button
                          className="button"
                          type="button"
                          disabled={busy}
                          onClick={() => setDeleteVersion(null)}
                        >
                          取消
                        </button>
                      </>
                    ) : (
                      <button
                        className="button"
                        type="button"
                        disabled={busy || active || item.inUse}
                        aria-label={`删除 Codex ${item.version}`}
                        title={
                          active
                            ? '当前启用的版本不能删除'
                            : item.inUse
                              ? '请先停止使用此版本的账户实例'
                              : undefined
                        }
                        onClick={() => {
                          setDeleteVersion(item.version);
                          setError('');
                        }}
                      >
                        <Trash2 size={15} aria-hidden="true" />
                        删除
                      </button>
                    )}
                  </div>
                </li>
              );
            })}
          </ul>
        </details>
      ) : null}
    </section>
  );
}
