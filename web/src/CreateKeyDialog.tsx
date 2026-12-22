import { useState, type RefObject } from 'react';
import { X } from 'lucide-react';
import { api, type CreatedClientKey, type KeyOperations } from './api';
import { useToast } from './Toast';
import { validKeyConcurrency } from './KeyEditor';
import { KeyFastMode } from './KeyFastMode';
import { KeyModels, useModelLists } from './KeyModels';

// Remains mounted so canceling or refreshing the list preserves the draft.
export function CreateKeyDialog({
  token,
  groups,
  createDialog,
  nameInput,
  busy,
  creating,
  ready,
  onClose,
  onCreating,
  onCreated,
}: {
  token: string;
  groups: KeyOperations['groups'];
  createDialog: RefObject<HTMLDialogElement | null>;
  nameInput: RefObject<HTMLInputElement | null>;
  busy: boolean;
  creating: boolean;
  ready: boolean;
  onClose: () => void;
  onCreating: (value: boolean) => void;
  onCreated: (result: CreatedClientKey) => void;
}) {
  const notify = useToast();
  const [name, setName] = useState('');
  const [group, setGroup] = useState(() => new URLSearchParams(location.search).get('group') ?? '');
  const draft = useModelLists();
  const [maxConcurrency, setMaxConcurrency] = useState(0);
  const [fastMode, setFastMode] = useState(false);
  const availableGroups = groups.filter((item) => item.enabled);
  const selectedGroup = group || availableGroups[0]?.id || '';
  const valid =
    name.trim().length > 0 &&
    availableGroups.some((item) => item.id === selectedGroup) &&
    draft.valid &&
    validKeyConcurrency(maxConcurrency);
  const create = async () => {
    if (!valid || busy) return;
    onCreating(true);
    try {
      const result = await api<CreatedClientKey>(token, '/api-keys', {
        name: name.trim(),
        groupId: selectedGroup,
        ...draft.values,
        maxConcurrency,
        fastMode,
      });
      createDialog.current?.close();
      onCreated(result);
      setName('');
      draft.clear();
      setGroup('');
      setMaxConcurrency(0);
      setFastMode(false);
    } catch (cause) {
      notify(
        `${cause instanceof Error ? cause.message : '创建失败'} 若连接在提交后中断，请刷新列表核对。`,
        'error',
      );
    } finally {
      onCreating(false);
    }
  };
  return (
    <dialog
      className="key-create-dialog"
      ref={createDialog}
      aria-labelledby="create-key-heading"
      aria-describedby="create-key-description"
      onClose={onClose}
      onCancel={(event) => {
        if (creating) event.preventDefault();
      }}
    >
      <div className="section-heading">
        <div>
          <h2 id="create-key-heading">创建 API Key</h2>
          <p id="create-key-description">新密钥长期有效，可随时暂停或删除。</p>
        </div>
        <button
          type="button"
          className="button secondary key-dialog-close"
          aria-label="关闭创建窗口"
          disabled={creating}
          onClick={() => createDialog.current?.close()}
        >
          <X size={18} aria-hidden="true" />
        </button>
      </div>
      <div className="dialog-body">
        <form
          id="create-key-form"
          className="key-form"
          aria-busy={creating}
          onSubmit={(e) => {
            e.preventDefault();
            void create();
          }}
        >
          <div className="key-create-fields">
            <div className="key-edit-field">
              <label htmlFor="key-name">密钥名称</label>
              <input
                id="key-name"
                ref={nameInput}
                required
                maxLength={60}
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="例如：开发客户端"
                disabled={busy}
              />
            </div>
            <div className="key-edit-field">
              <label htmlFor="key-group">授权分组</label>
              <select
                id="key-group"
                value={selectedGroup}
                onChange={(e) => setGroup(e.target.value)}
                disabled={busy || !availableGroups.length}
              >
                {!availableGroups.length ? (
                  <option value="">请先启用一个分组</option>
                ) : (
                  availableGroups.map((item) => (
                    <option key={item.id} value={item.id}>
                      {item.name}
                    </option>
                  ))
                )}
              </select>
            </div>
            <div className="key-edit-field">
              <label htmlFor="key-concurrency">调用方并发上限</label>
              <input
                id="key-concurrency"
                type="number"
                min={0}
                max={256}
                step={1}
                required
                value={Number.isNaN(maxConcurrency) ? '' : maxConcurrency}
                onChange={(e) => setMaxConcurrency(e.target.valueAsNumber)}
                aria-invalid={!validKeyConcurrency(maxConcurrency)}
                aria-describedby="key-concurrency-help"
                disabled={busy}
              />
            </div>
            <p id="key-concurrency-help" className="helper">
              并发按密钥独立计数，0 表示不单独限制，最高
              256。超限后进入有界等待队列，实际并发仍受服务和实例容量限制。
            </p>
          </div>
          <KeyModels
            id="key-models"
            draft={draft}
            group={groups.find((item) => item.id === selectedGroup)}
            disabled={busy}
          />
          <KeyFastMode value={fastMode} disabled={busy} onChange={setFastMode} />
        </form>
      </div>
      <div className="key-dialog-actions">
        <button
          type="button"
          className="button secondary"
          disabled={creating}
          onClick={() => createDialog.current?.close()}
        >
          取消
        </button>
        <button
          type="submit"
          form="create-key-form"
          className="button primary"
          disabled={!valid || busy || !ready}
        >
          {creating ? '正在创建…' : '创建密钥'}
        </button>
      </div>
    </dialog>
  );
}
