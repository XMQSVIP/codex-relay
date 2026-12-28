import { useRef, useState } from 'react';
import { LogOut, Unplug } from 'lucide-react';
import { api, ApiError } from './api';
import type { Account, AccountExit } from './api';
import { Modal } from './ui';
import { useToast } from './Toast';

const actions = {
  clear: {
    label: '清除本地凭据',
    hint: '只移除此实例的凭据，不撤销上游授权。',
    detail: '重新使用时需要登录或导入凭据。迁移账户前请先导出凭据。',
  },
  unlink: {
    label: '解除桌面绑定',
    hint: '本机 Codex 的登录状态不变。',
    detail: '中转站将停止使用此桌面登录。',
  },
  key: {
    label: '清除本地密钥',
    hint: '保留上游地址和传输方式，不撤销服务商处的密钥。',
    detail: '再次启用或导出此账户前需要补填密钥。',
  },
  logout: {
    label: '登出账户',
    hint: '通过 Codex 尝试撤销当前会话的授权，并清除本地凭据。',
    detail:
      '共用这份凭据的其他实例和备份可能无法续期。迁移账户请选“清除本地凭据”。即使远程撤销未确认，本地凭据也会清除。',
  },
  siwc: {
    label: '退出 SIWC',
    hint: '尝试撤销 SIWC 会话，保留本机注册。',
    detail: '即使远程撤销未确认，本地会话也会清除。原生 Codex 登录不受影响。',
  },
};
type Action = keyof typeof actions;
function availableActions(account: Account): Action[] {
  if (account.source === 'api-key') return account.upstream?.hasApiKey ? ['key'] : [];
  if (account.source === 'siwc') return account.credentialSource === 'siwc' ? ['siwc'] : [];
  switch (account.credentialSource) {
    case 'managed':
    case 'native-login':
      return ['clear', 'logout'];
    case 'desktop':
      return ['unlink'];
    case 'external':
      return ['clear'];
    default:
      return [];
  }
}

const outcomes = {
  nativeAccepted: ['已在本地退出。Codex 已执行登出，未提供远程撤销结果。', 'info'],
  nativeUnavailable: ['本地凭据已清除。无法启动 Codex，未发起远程登出。', 'warning'],
  nativeFailed: ['本地凭据已清除。原生登出请求失败，远程撤销未确认。', 'warning'],
  siwcRevoked: ['已退出 SIWC，上游已接受撤销请求。', 'success'],
  siwcUnconfirmed: ['本地已退出 SIWC，远程撤销未确认。请在 ChatGPT 设置中断开应用。', 'warning'],
} as const;

export function AccountCredentialExit({
  account,
  revision,
  token,
  disabled,
  onChange,
  onCleared,
}: {
  account: Account;
  revision: number;
  token: string;
  disabled: boolean;
  onChange: () => void;
  onCleared: () => void;
}) {
  const notify = useToast();
  const [confirm, setConfirm] = useState<{ action: Action; revision: number; id: string } | null>(
    null,
  );
  const [pending, setPending] = useState(false);
  const inFlight = useRef(false);
  const choices = availableActions(account);
  const selected = confirm && actions[confirm.action];
  const changed =
    confirm &&
    (confirm.id !== account.id ||
      confirm.revision !== revision ||
      !choices.includes(confirm.action));
  const run = async () => {
    if (!confirm || changed || disabled || inFlight.current) return;
    inFlight.current = true;
    setPending(true);
    const remote = confirm.action === 'logout' || confirm.action === 'siwc';
    try {
      const result = await api<AccountExit>(
        token,
        `/accounts/${confirm.id}/${remote ? 'logout' : 'credentials'}`,
        { revision: confirm.revision },
        undefined,
        remote ? 'POST' : 'DELETE',
      );
      onCleared();
      if (result.remote === 'notRequested') {
        notify(
          confirm.action === 'unlink'
            ? '已解除桌面绑定。'
            : confirm.action === 'key'
              ? '本地上游密钥已清除。'
              : '本地凭据已清除，未撤销上游授权。',
        );
      } else {
        const [message, tone] = outcomes[result.remote];
        notify(message, tone);
      }
      if (result.warning) notify(result.warning, 'warning');
    } catch (error) {
      notify(
        error instanceof ApiError ? error.message : '操作结果未知，请刷新后核对账户状态。',
        'error',
      );
    } finally {
      inFlight.current = false;
      setPending(false);
      setConfirm(null);
      onChange();
    }
  };
  return (
    <>
      {choices.map((action) => {
        const Icon = action === 'logout' || action === 'siwc' ? LogOut : Unplug;
        return (
          <div key={action} className="account-credential-exit">
            <button
              type="button"
              className="text-button"
              aria-haspopup="dialog"
              disabled={disabled || pending}
              onClick={() => setConfirm({ action, revision, id: account.id })}
            >
              <Icon size={15} aria-hidden="true" />
              {actions[action].label}
            </button>
            <p className="helper">{actions[action].hint}</p>
          </div>
        );
      })}
      {selected && (
        <Modal title={selected.label} busy={pending} close={() => setConfirm(null)} trapFocus>
          <div className="account-transfer-form">
            <p>将停止“{account.name}”的接入，保留账户、分组、并发设置和历史统计。</p>
            <p>
              {selected.hint}
              {selected.detail}
            </p>
            {changed && !pending && (
              <p role="alert" className="field-error">
                配置已更新，请关闭窗口后重新确认。
              </p>
            )}
            <div className="row-actions">
              <button
                type="button"
                className="button secondary"
                disabled={pending}
                onClick={() => setConfirm(null)}
              >
                取消
              </button>
              <button
                type="button"
                className="button danger"
                disabled={disabled || pending || !!changed}
                onClick={() => void run()}
              >
                {pending ? '正在处理…' : '确认' + selected.label}
              </button>
            </div>
          </div>
        </Modal>
      )}
    </>
  );
}
