import { useEffect, useId, useState } from 'react';
import { Save, TriangleAlert } from 'lucide-react';
import { api, type TransportConfig } from './api';
import { useUnsavedChanges } from './navigation';
import { useToast } from './Toast';

type Settings = TransportConfig['settings'];
const endpoint = '/settings/transport';

// The version after the slash belongs to the backend for a desktop UA.
// Only display a separate client version when the trailing product agrees.
function parseUserAgent(value: string) {
  const ua = value.trim();
  const product = /^([A-Za-z0-9][A-Za-z0-9._ -]*)\/([0-9][0-9A-Za-z.+_-]*)(?: |$)/.exec(ua);
  const suffix = /\(([^();]+);\s*([0-9][0-9A-Za-z.+_-]*)\)$/.exec(ua);
  if (!product) return null;
  const name = product[1].trimEnd();
  const desktop = name === 'Codex Desktop';
  const clientVersion = suffix?.[1].trim() === name ? suffix[2] : null;
  return { name, desktop, clientVersion, version: product[2] };
}

function UserAgentDetails({
  name,
  desktop,
  clientVersion,
  version,
}: NonNullable<ReturnType<typeof parseUserAgent>>) {
  return (
    <dl aria-label="UA 解析结果" className="transport-ua-details">
      <dt>来源名称（originator）</dt>
      <dd>{name}</dd>
      <dt>{clientVersion || desktop ? '客户端版本' : 'UA 版本'}</dt>
      <dd>{clientVersion ?? (desktop ? '未提供' : version)}</dd>
      {(clientVersion || desktop) && (
        <>
          <dt>UA 中的后端版本</dt>
          <dd>{version}</dd>
        </>
      )}
    </dl>
  );
}

export function TransportSettings({ token }: { token: string }) {
  const [reload, setReload] = useState(0);
  const [config, setConfig] = useState<TransportConfig>();
  const [error, setError] = useState('');
  useEffect(() => {
    const controller = new AbortController();
    setError('');
    setConfig(undefined);
    api<TransportConfig>(token, endpoint, undefined, controller.signal)
      .then((result) => {
        if (!controller.signal.aborted) setConfig(result);
      })
      .catch((cause) => {
        if (!controller.signal.aborted)
          setError(cause instanceof Error ? cause.message : '读取失败');
      });
    return () => controller.abort();
  }, [token, reload]);
  const refresh = () => setReload((count) => count + 1);
  if (!config)
    return error ? (
      <p role="alert" className="field-error">
        {error}{' '}
        <button type="button" className="text-button" onClick={refresh}>
          重试
        </button>
      </p>
    ) : (
      <p className="helper">正在读取上游传输设置…</p>
    );
  if (!config.coreVersion)
    return (
      <div className="panel connection-setting-card">
        <h2>上游传输</h2>
        <p className="helper">
          当前构建仅支持原有模式。请使用包含 B 方案的便携版或运行 pnpm build:release。
        </p>
      </div>
    );
  return <TransportForm token={token} config={config} onSaved={setConfig} refresh={refresh} />;
}

function TransportForm({
  token,
  config,
  onSaved,
  refresh,
}: {
  token: string;
  config: TransportConfig;
  onSaved: (config: TransportConfig) => void;
  refresh: () => void;
}) {
  const notify = useToast();
  const [draft, setDraft] = useState(config.settings);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const { accounts, settings, coreVersion, automaticUserAgent } = config;
  const { enabled, accountIds, mode, userAgent } = draft;
  const preview = userAgent ?? automaticUserAgent;
  const uaWarningId = useId();
  const validUa = preview !== null && preview.trim() !== '' && /^[ -~]{1,1024}$/.test(preview);
  const details = validUa ? parseUserAgent(preview) : null;
  const warnAboutUa = userAgent !== null && validUa && !details;
  const selected = new Set(accountIds);
  const changed =
    enabled !== settings.enabled ||
    mode !== settings.mode ||
    userAgent !== settings.userAgent ||
    accountIds.length !== settings.accountIds.length ||
    settings.accountIds.some((id) => !selected.has(id));
  useUnsavedChanges(changed);
  const invalid =
    enabled && !selected.size
      ? '请至少选择一个使用 B 方案的账户。'
      : userAgent !== null && !validUa
        ? '请填写完整 UA，限 1–1024 个可打印 ASCII 字符，不能换行。'
        : '';
  const edit = (patch: Partial<Settings>) => {
    setError('');
    setDraft((current) => ({ ...current, ...patch }));
  };
  const save = async () => {
    if (pending || invalid || !changed) return;
    setPending(true);
    setError('');
    try {
      const saved = await api<TransportConfig>(token, endpoint, draft);
      setDraft(saved.settings);
      onSaved(saved);
      if (warnAboutUa) {
        notify('上游传输已保存。无法识别 UA 中的客户端名称，B 方案将省略 originator。', 'warning');
      } else {
        notify('上游传输已保存，对新请求生效。');
      }
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '保存失败，请重试。');
    } finally {
      setPending(false);
    }
  };
  return (
    <form
      className="panel connection-settings"
      onSubmit={(event) => {
        event.preventDefault();
        void save();
      }}
    >
      <header className="settings-panel-header connection-save-bar">
        <div className="connection-heading">
          <h2>上游传输</h2>
          <span className="helper">B 核心 {coreVersion}</span>
        </div>
        <div className="connection-save-actions">
          <span className="helper" aria-live="polite">
            {changed ? '待保存 · ' : ''}B 方案 {enabled ? selected.size : 0} 个账户
          </span>
          <button
            type="button"
            className="text-button"
            disabled={pending}
            onClick={
              changed
                ? () => {
                    setDraft(settings);
                    setError('');
                  }
                : refresh
            }
          >
            {changed ? '撤销更改' : '刷新'}
          </button>
          <button
            type="submit"
            className="button primary"
            disabled={pending || !changed || !!invalid}
          >
            <Save size={15} aria-hidden="true" />
            {pending ? '保存中…' : '保存更改'}
          </button>
        </div>
      </header>
      {error ? (
        <div className="panel-foot" role="alert">
          <span className="field-error">{error}</span>{' '}
          <button type="button" className="text-button" onClick={refresh}>
            放弃更改并重新加载
          </button>
        </div>
      ) : null}
      <fieldset className="connection-settings-sections" disabled={pending}>
        <section className="connection-setting-card">
          <div className="connection-setting-description">
            <h3>按账户选择</h3>
            <p className="helper">
              新建独立 OAuth 账户后，可以先勾选并保存，再登录或导入凭据。B 账户无需安装本机
              Codex，其他账户保持原有设置。
            </p>
            <p className="helper">
              SIWC 账户也可选择 B。仅限个人自托管，固定通过公共 API 使用 HTTP/SSE，不使用下方的桌面
              UA 或 WebSocket 设置。
            </p>
          </div>
          <label className="checkbox-label">
            <input
              type="checkbox"
              checked={enabled}
              disabled={!accounts.length}
              onChange={(e) => edit({ enabled: e.target.checked })}
            />
            启用 B 方案（实验）
          </label>
          {accounts.length ? (
            <>
              {!enabled ? (
                <p className="helper">当前全部使用原有路径，关闭时保留勾选记录。</p>
              ) : null}
              <div className="transport-accounts">
                {accounts.map(({ id, name }) => (
                  <label key={id} className="checkbox-label">
                    <input
                      type="checkbox"
                      aria-label={name + ' 使用 B 方案'}
                      checked={selected.has(id)}
                      disabled={!enabled}
                      onChange={(e) =>
                        edit({
                          accountIds: e.target.checked
                            ? [...accountIds, id]
                            : accountIds.filter((other) => other !== id),
                        })
                      }
                    />
                    <span>{name}</span>
                    <small>{enabled && selected.has(id) ? 'B · 官方传输' : 'A · app-server'}</small>
                  </label>
                ))}
              </div>
              {enabled && !selected.size ? (
                <p className="field-error" role="alert">
                  {invalid}
                </p>
              ) : null}
            </>
          ) : (
            <p className="helper">
              暂无可选账户。
              <a className="text-button" href="?view=accounts">
                管理账户与接入
              </a>
            </p>
          )}
        </section>
        <section className="connection-setting-card transport-options">
          <div className="connection-setting-description">
            <h3>B 方案 · Codex OAuth 设置</h3>
            <p className="helper">
              支持文本、图片、音频、客户端视频读取和工具回传，也支持独立生图与编辑。蒙版与流式输出取决于上游。
            </p>
            <p className="helper">
              B 独立处理登录、托管令牌续期、额度和模型目录。不支持的请求直接报错，不会转交 A。原生
              RPC 仅限 A 账户。
            </p>
            <p className="helper">
              A 和 B 均可通过 /v1/files 上传 PDF、DOCX、XLSX，提取文字后发送。扫描件请先转成图片。
            </p>
          </div>
          <label>
            上游协议
            <select
              value={mode}
              onChange={(e) => edit({ mode: e.target.value as Settings['mode'] })}
            >
              <option value="auto">自动（优先 WebSocket）</option>
              <option value="ws">仅 WebSocket</option>
              <option value="sse">仅 HTTP / SSE</option>
            </select>
          </label>
          <label>
            UA 来源
            <select
              value={userAgent === null ? 'auto' : 'manual'}
              onChange={(e) =>
                edit({ userAgent: e.target.value === 'auto' ? null : (settings.userAgent ?? '') })
              }
            >
              <option value="auto">自动检测桌面版</option>
              <option value="manual">手动填写完整 UA</option>
            </select>
          </label>
          {userAgent === null ? (
            <>
              <p className="helper">
                启用后每 24 小时在线检测一次，失败时沿用缓存。首次无缓存时使用内置版本。
              </p>
              {automaticUserAgent ? <code>{automaticUserAgent}</code> : null}
            </>
          ) : (
            <>
              <label>
                完整 UA
                <input
                  autoComplete="off"
                  spellCheck={false}
                  aria-describedby={warnAboutUa ? uaWarningId : undefined}
                  value={userAgent}
                  onChange={(e) => edit({ userAgent: e.target.value })}
                />
              </label>
              {invalid && (!enabled || selected.size > 0) ? (
                <p className="field-error" role="alert">
                  {invalid}
                </p>
              ) : null}
            </>
          )}
          {warnAboutUa ? (
            <div id={uaWarningId} role="alert" className="transport-ua-warning">
              <TriangleAlert size={17} aria-hidden="true" />
              <div>
                <strong>无法识别 UA 中的客户端名称</strong>
                <p>仍可保存。B 方案会按原值发送 UA，并在请求头和正文中省略 originator。</p>
                <p>
                  请以“名称/版本”开头，例如 <code>Example/2.0</code>。
                </p>
              </div>
            </div>
          ) : null}
          {details && <UserAgentDetails {...details} />}
        </section>
      </fieldset>
      <div className="panel-foot">
        保存后对新请求生效，进行中的请求不受影响。关闭 B 方案并保存即可全部切回。
      </div>
    </form>
  );
}
