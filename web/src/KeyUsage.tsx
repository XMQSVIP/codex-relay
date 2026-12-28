import { useCallback, useEffect, useId, useRef, useState } from 'react';
import { Check, Copy, LoaderCircle, Monitor, Terminal, X } from 'lucide-react';
import type { ClientKey, ClientKeys, KeyOperations } from './api';
import { useKeyResource } from './useApiKeyList';
import { clientEndpoints } from './clientEndpoints';
import {
  buildCodexConfig,
  DEFAULT_RELAY_ONLY,
  keyModelChoices,
  keyModelScope,
  keyUsageBlock,
  validCodexModel,
} from './codexConfig';
import { copyText } from './clipboard';
import { useToast } from './Toast';
import { ModelCatalogDownload } from './ModelCatalogDownload';
import './key-usage.css';

type UsageProps = {
  token: string;
  value: ClientKey | undefined;
  data: ClientKeys;
  allowPublicAccess: boolean;
  close: () => void;
};

export function KeyUsage(props: UsageProps) {
  const { data, loadError } = useKeyResource<{ operations: KeyOperations }>(
    props.token,
    '/overview?view=keys',
    0,
    4000,
  );
  const notify = useToast();
  const { close } = props;
  useEffect(() => {
    if (loadError) {
      close();
      notify(loadError, 'error');
    }
  }, [loadError, close, notify]);
  return data ? (
    <UsageDialog {...props} operations={data.operations} />
  ) : (
    <span role="status" className="visually-hidden">
      正在读取接入配置…
    </span>
  );
}

function UsageDialog({
  token,
  value,
  data,
  operations,
  allowPublicAccess,
  close,
}: UsageProps & { operations: KeyOperations }) {
  const id = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const addressField = useRef<HTMLSelectElement>(null);
  const preview = useRef<HTMLTextAreaElement>(null);
  const copyAttempt = useRef(0);
  const notify = useToast();
  const [platform, setPlatform] = useState(() =>
    /Windows/i.test(navigator.userAgent) ? 'windows' : 'unix',
  );
  const [selectedAddress, setSelectedAddress] = useState('');
  const [selectedModel, setSelectedModel] = useState<string | null>(null);
  const [websocketEnabled, setWebsocketEnabled] = useState(false);
  const [relayOnly, setRelayOnly] = useState<boolean>(DEFAULT_RELAY_ONLY);
  const [copyState, setCopyState] = useState<'idle' | 'copying' | 'copied' | 'error'>('idle');
  const { choices: addresses, preferred: preferredAddress } = clientEndpoints(
    data,
    allowPublicAccess,
    location.origin,
  );
  const baseUrl = addresses.has(selectedAddress) ? selectedAddress : preferredAddress;
  const scope = value && keyModelScope(value, operations);
  const {
    choices: models,
    preferred: preferredModel,
    audioModels,
  } = value
    ? keyModelChoices(value, operations, scope)
    : { choices: [], preferred: '', audioModels: [] };
  const restricted = Boolean(scope?.whitelist);
  const model = restricted
    ? selectedModel !== null && models.includes(selectedModel)
      ? selectedModel
      : preferredModel
    : (selectedModel ?? preferredModel);
  const validModel = validCodexModel(model.trim()) && scope?.allows(model.trim());
  const blockMessage = keyUsageBlock(value)?.message;
  const config =
    blockMessage === undefined && validModel && baseUrl && value?.secret
      ? buildCodexConfig({
          secret: value.secret,
          baseUrl,
          model: model.trim(),
          websocketEnabled,
          relayOnly,
        })
      : '';
  const configPath =
    platform === 'windows' ? '%USERPROFILE%\\.codex\\config.toml' : '~/.codex/config.toml';
  const copying = copyState === 'copying';
  const dismiss = useCallback(() => {
    dialog.current?.close();
    close();
  }, [close]);

  useEffect(() => {
    const previous = document.body.style.overflow;
    const element = dialog.current;
    document.body.style.overflow = 'hidden';
    element?.showModal();
    addressField.current?.focus();
    return () => {
      copyAttempt.current++;
      element?.close();
      document.body.style.overflow = previous;
    };
  }, []);

  useEffect(() => {
    if (blockMessage !== undefined) {
      dismiss();
      if (blockMessage) notify(blockMessage, 'error');
      return;
    }
    if (value?.expiresAt == null) return;
    // Recheck long lifetimes without overflowing the browser's signed 32-bit timeout.
    let timer: ReturnType<typeof setTimeout>;
    const checkExpiry = () => {
      const remaining = value.expiresAt! - Date.now();
      if (remaining <= 0) {
        dismiss();
        notify('密钥已过期，请创建新密钥。', 'error');
      } else timer = setTimeout(checkExpiry, Math.min(remaining, 2_147_483_647));
    };
    checkExpiry();
    return () => clearTimeout(timer);
  }, [blockMessage, value?.expiresAt, dismiss, notify]);

  useEffect(() => {
    copyAttempt.current++;
    setCopyState('idle');
  }, [config]);

  const copy = async () => {
    const reason = keyUsageBlock(value);
    if (reason) {
      dismiss();
      if (reason.message) notify(reason.message, 'error');
      return;
    }
    if (!config || copying) return;
    const attempt = ++copyAttempt.current;
    setCopyState('copying');
    try {
      await copyText(config);
      if (copyAttempt.current !== attempt) return;
      setCopyState('copied');
      notify('Codex 配置已复制。');
    } catch {
      if (copyAttempt.current !== attempt) return;
      setCopyState('error');
      notify('复制失败，请在配置框中手动选择并复制。', 'error');
      preview.current?.focus();
      preview.current?.select();
    }
  };

  return (
    <dialog
      ref={dialog}
      className="key-usage-dialog"
      aria-labelledby={`${id}-heading`}
      aria-describedby={`${id}-description`}
      onCancel={(event) => {
        event.preventDefault();
        dismiss();
      }}
      onKeyDown={(event) => {
        if (event.key !== 'Tab') return;
        const controls = [
          ...event.currentTarget.querySelectorAll<HTMLElement>(
            'button, input, select, textarea, a[href], [tabindex]',
          ),
        ].filter(
          (element) =>
            element.tabIndex >= 0 &&
            !element.matches(':disabled') &&
            element.getClientRects().length > 0,
        );
        const first = controls[0],
          last = controls.at(-1);
        if (event.shiftKey && document.activeElement === first) {
          event.preventDefault();
          last?.focus();
        } else if (!event.shiftKey && document.activeElement === last) {
          event.preventDefault();
          first?.focus();
        }
      }}
    >
      <div className="section-heading">
        <div>
          <h2 id={`${id}-heading`}>使用密钥</h2>
          <p id={`${id}-description`}>{value?.name} · 配置 Codex CLI / 桌面端</p>
        </div>
        <button
          type="button"
          className="button secondary key-dialog-close"
          aria-label="关闭使用密钥窗口"
          onClick={dismiss}
        >
          <X size={18} aria-hidden="true" />
        </button>
      </div>
      <div className="dialog-body">
        <div className="key-usage-fields">
          <div>
            <label htmlFor={`${id}-address`}>接入地址</label>
            <select
              ref={addressField}
              id={`${id}-address`}
              value={baseUrl}
              onChange={(event) => setSelectedAddress(event.target.value)}
              disabled={copying}
              aria-describedby={`${id}-address-help`}
            >
              {[...addresses].map(([url, label]) => (
                <option key={url} value={url}>
                  {label} · {url}
                </option>
              ))}
            </select>
            <p id={`${id}-address-help`} className="helper">
              {allowPublicAccess
                ? '其他设备请选择可达的 IP 或域名；监听地址不代表网络已连通。'
                : '其他设备接入前，请在“系统设置 → 访问安全”中开启外部访问。'}
            </p>
          </div>
          <div>
            <label htmlFor={`${id}-model`}>模型 ID</label>
            {restricted ? (
              <select
                id={`${id}-model`}
                value={model}
                onChange={(event) => setSelectedModel(event.target.value)}
                disabled={copying}
                aria-describedby={`${id}-model-help`}
              >
                {models.map((candidate) => (
                  <option key={candidate} value={candidate}>
                    {candidate}
                  </option>
                ))}
              </select>
            ) : (
              <>
                <input
                  id={`${id}-model`}
                  list={`${id}-models`}
                  value={model}
                  onChange={(event) => setSelectedModel(event.target.value)}
                  disabled={copying}
                  maxLength={128}
                  placeholder="输入客户端要使用的模型 ID"
                  aria-invalid={!validModel}
                  aria-describedby={`${id}-model-help`}
                />
                <datalist id={`${id}-models`}>
                  {models.map((candidate) => (
                    <option key={candidate} value={candidate} />
                  ))}
                </datalist>
              </>
            )}
            {audioModels.length > 0 ? (
              <button
                type="button"
                className="text-button"
                disabled={copying}
                onClick={() =>
                  setSelectedModel(audioModels.find((m) => m === 'gpt-6.3-astra') ?? audioModels[0])
                }
              >
                选用支持音频的模型
              </button>
            ) : null}
            <p id={`${id}-model-help`} className="helper">
              {restricted && !models.length
                ? '分组和密钥没有共同允许的模型，请检查白名单和黑名单。'
                : !validCodexModel(model.trim())
                  ? '请输入有效模型 ID（字母、数字或 . _ : / -，最多 128 个字符）。'
                  : !validModel
                    ? '分组或密钥已禁止该模型或其映射目标。'
                    : restricted
                      ? '仅可选择此密钥允许的模型，实际支持情况由上游决定。'
                      : '可选择同分组的路由模型，或输入其他允许的模型 ID。'}
            </p>
          </div>
        </div>
        <ModelCatalogDownload token={token} allows={scope?.filtered ? scope.allows : undefined} />
        <div className="key-usage-options">
          <div role="group" aria-label="客户端操作系统" className="example-switch">
            <button
              type="button"
              aria-pressed={platform === 'windows'}
              onClick={() => setPlatform('windows')}
            >
              <Monitor size={16} aria-hidden="true" />
              Windows
            </button>
            <button
              type="button"
              aria-pressed={platform === 'unix'}
              onClick={() => setPlatform('unix')}
            >
              <Terminal size={16} aria-hidden="true" />
              macOS / Linux
            </button>
          </div>
          <label className="checkbox-label">
            <input
              type="checkbox"
              checked={websocketEnabled}
              onChange={(event) => setWebsocketEnabled(event.target.checked)}
              disabled={copying}
            />
            启用 WebSocket
          </label>
          <label className="checkbox-label">
            <input
              type="checkbox"
              checked={relayOnly}
              onChange={(event) => setRelayOnly(event.target.checked)}
              disabled={copying}
              aria-describedby={`${id}-relay-only-help`}
            />
            加速新会话（中转专用）
          </label>
        </div>
        <p className="helper key-usage-login-help" id={`${id}-relay-only-help`}>
          {relayOnly ? (
            <>
              加速影响整个客户端，跳过已保存的 ChatGPT 登录及其 Git
              署名偏好。需要本机登录时请取消勾选。 请勿与中转站上游账户共用 <code>CODEX_HOME</code>
              。模板不覆盖客户端的上下文窗口和压缩阈值。原生账户的 app-server 仍可能先触发压缩。
              {websocketEnabled && '支持的客户端会在停止时发送中断请求，便于续聊时复用原生线程。'}
            </>
          ) : (
            '沿用客户端原有登录设置。若已配置过中转专用模式，请移除或还原 config.toml 中的 cli_auth_credentials_store 和 interrupt_on_cancel。'
          )}
        </p>
        <section className="key-usage-preview" aria-label="Codex 配置">
          <div className="key-usage-preview-heading">
            <code>{configPath}</code>
            <span>{websocketEnabled ? 'WebSocket' : 'HTTP / SSE'}</span>
          </div>
          <label className="visually-hidden" htmlFor={`${id}-config`}>
            Codex 配置内容
          </label>
          <textarea
            ref={preview}
            id={`${id}-config`}
            readOnly
            spellCheck={false}
            value={config}
            rows={16}
            aria-describedby={`${id}-config-help`}
            placeholder="填写有效模型 ID 后生成配置"
          />
        </section>
        <p id={`${id}-config-help`} className="helper">
          配置框可滚动查看，复制时包含全部内容。
        </p>
        {copyState === 'error' ? (
          <p className="field-error" role="status">
            自动复制不可用，已选中配置内容，请手动复制。
          </p>
        ) : null}
        <div className="key-usage-instructions">
          <p>
            将以上内容合并到{relayOnly ? '中转专用客户端' : '客户端'}的用户级{' '}
            <code>config.toml</code>
            ，保留原有其他配置，然后完全退出并重启 Codex。已设置 <code>CODEX_HOME</code>{' '}
            时，使用该目录下的 <code>config.toml</code>。
          </p>
          <p>
            配置包含完整密钥，无需修改 <code>auth.json</code>
            。客户端与中转站同机部署时，请让服务端使用指向真实上游的独立账户配置，避免请求回到中转站自身。
          </p>
        </div>
        <div className="key-usage-actions">
          <button type="button" className="button secondary" onClick={dismiss}>
            关闭
          </button>
          <button
            type="button"
            className="button primary"
            disabled={!config || copying}
            onClick={() => void copy()}
          >
            {copying ? (
              <LoaderCircle className="spin" size={16} aria-hidden="true" />
            ) : copyState === 'copied' ? (
              <Check size={16} aria-hidden="true" />
            ) : (
              <Copy size={16} aria-hidden="true" />
            )}
            {copying ? '正在复制' : copyState === 'copied' ? '已复制配置' : '复制配置'}
          </button>
        </div>
      </div>
    </dialog>
  );
}
