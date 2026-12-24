import { Copy, Pencil, Trash2, Terminal, Zap } from 'lucide-react';
import { ActivationSwitch } from './ActivationSwitch';
import type { ClientKey, KeyOperations } from './api';
import { modelSummary } from './KeyModels';
import { keyUsageBlock } from './codexConfig';

export const keyStateLabels = {
  active: '已启用',
  paused: '已暂停',
  expired: '已过期',
  revoked: '已撤销',
};
const time = (value: number | null) =>
  value === null ? '尚未验证' : new Date(value).toLocaleString();

function KeyPreview({ value }: { value: string }) {
  const [head, tail] = value.split('…');
  return (
    <code title={value}>
      <span className="key-value-start">{head}…</span>
      <span className="key-value-end">{tail}</span>
    </code>
  );
}

export function ApiKeyRow({
  value: key,
  groups,
  busy,
  switching,
  confirmedRevision,
  onUse,
  scoped,
  onEdit,
  onConfirm,
  change,
  remove,
  copy,
}: {
  value: ClientKey;
  groups: (KeyOperations['groups'][number] | undefined)[];
  busy: boolean;
  switching: boolean;
  confirmedRevision?: number;
  scoped: boolean;
  onUse: (button: HTMLButtonElement) => void;
  onEdit: (button: HTMLButtonElement) => void;
  onConfirm: (open: boolean) => void;
  change: (key: ClientKey, state: 'active' | 'paused') => Promise<void>;
  remove: (key: ClientKey) => Promise<void>;
  copy: (key: ClientKey) => Promise<void>;
}) {
  const scope = modelSummary(
    key,
    groups.find((g) => g && (g.models.length || g.deniedModels.length)),
  );
  const order = groups
    .map((g) => (g ? g.name + (g.enabled ? '' : '（已暂停）') : '分组已删除'))
    .join(' → ');
  const stale = confirmedRevision !== undefined && confirmedRevision !== key.revision;
  const block = keyUsageBlock(key, Date.now(), scoped);
  const state = key.state;
  const editable = state === 'active' || state === 'paused';
  const usageUnavailable = block?.message;
  return (
    <>
      <tr>
        <td data-label="名称" className="key-name-cell">
          <strong className="key-table-name">
            {key.name}
            {key.fastMode ? (
              <span
                className="key-fast-mode-icon"
                role="img"
                aria-label="已开启强制快速模式"
                title="已开启强制快速模式"
              >
                <Zap size={14} aria-hidden="true" />
              </span>
            ) : null}
          </strong>
          <small title={scope}>{scope || '不限制模型 ID'}</small>
          {scoped && groups.length > 1 && <small className="key-group-order">{order}</small>}
          {key.expiresAt !== null ? <small>到期：{time(key.expiresAt)}</small> : null}
        </td>
        <td data-label="API Key" className="key-secret-cell">
          <div className="key-table-secret">
            <KeyPreview value={key.prefix} />
            <button
              className="icon-action"
              aria-label={`复制${key.name}完整密钥`}
              title={scoped || key.secret ? '复制完整密钥' : '密钥内容不可用'}
              disabled={busy || (!scoped && !key.secret)}
              onClick={() => void copy(key)}
            >
              <Copy size={16} aria-hidden="true" />
            </button>
          </div>
          {!scoped && !key.secret ? <small>密钥内容不可用</small> : null}
        </td>
        <td data-label="状态" className="key-state-cell">
          {editable ? (
            <ActivationSwitch
              label={`启用密钥：${key.name}`}
              title={state === 'active' ? '暂停密钥' : '启用密钥'}
              enabled={state === 'active'}
              disabled={busy}
              pending={switching}
              onChange={(enabled) => void change(key, enabled ? 'active' : 'paused')}
            >
              {scoped && <span className="group-key-label">{keyStateLabels[state]}</span>}
            </ActivationSwitch>
          ) : (
            <span className={`key-state ${state}`}>{keyStateLabels[state]}</span>
          )}
        </td>
        {!scoped && (
          <td data-label="分组">
            <span className="key-group-badge key-group-order">{order}</span>
          </td>
        )}
        <td data-label="调用方并发">
          <span className="key-limit-value">{key.maxConcurrency || '∞'}</span>
          <small>{key.maxConcurrency ? '个执行请求' : '不单独限制'}</small>
        </td>
        <td data-label="创建时间" className="key-table-date">
          {time(key.createdAt)}
        </td>
        <td data-label="最近鉴权" className="key-table-date">
          {time(key.lastAuthenticatedAt)}
        </td>
        <td data-label="操作" className="key-actions-cell">
          <div className="key-table-actions">
            <button
              type="button"
              className="icon-action key-use-button"
              aria-label={`使用密钥：${key.name}`}
              aria-haspopup="dialog"
              aria-describedby={usageUnavailable ? `key-usage-reason-${key.id}` : undefined}
              title={usageUnavailable || '使用密钥'}
              disabled={busy || !!block}
              onClick={(event) => {
                onUse(event.currentTarget);
              }}
            >
              <Terminal size={16} aria-hidden="true" />
            </button>
            {editable ? (
              <button
                className="icon-action"
                title="编辑密钥"
                aria-label={`编辑${key.name}`}
                aria-haspopup="dialog"
                disabled={busy}
                onClick={(event) => {
                  onEdit(event.currentTarget);
                }}
              >
                <Pencil size={16} aria-hidden="true" />
              </button>
            ) : null}
            <button
              className="icon-action destructive"
              title="删除密钥"
              aria-label={`删除${key.name}`}
              disabled={busy}
              onClick={() => {
                onConfirm(true);
              }}
            >
              <Trash2 size={16} aria-hidden="true" />
            </button>
          </div>
          {usageUnavailable ? (
            <small id={`key-usage-reason-${key.id}`} className="key-usage-unavailable">
              {usageUnavailable}
            </small>
          ) : null}
        </td>
      </tr>
      {confirmedRevision !== undefined ? (
        <tr className="key-expanded-row">
          <td colSpan={scoped ? 7 : 8}>
            <div className="key-delete-confirm" role="alert">
              <p>
                删除“{key.name}
                ”后无法恢复，{groups.length > 1 && '所有关联分组都会失去此密钥，'}
                使用它的客户端需要换用新密钥。历史请求统计保留。
              </p>
              {stale && <p className="field-error">密钥设置已变化，请重新确认删除。</p>}
              <div className="key-actions">
                <button
                  className="button secondary"
                  disabled={busy}
                  onClick={() => onConfirm(false)}
                >
                  保留密钥
                </button>
                <button
                  className="button danger"
                  disabled={busy || stale}
                  onClick={() => void remove(key)}
                >
                  确认删除
                </button>
              </div>
            </div>
          </td>
        </tr>
      ) : null}
    </>
  );
}
