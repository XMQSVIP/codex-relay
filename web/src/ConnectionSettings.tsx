import { useId, useState } from 'react';
import { SettingHeading } from './SettingHeading';
import { SettingConflict } from './useSettingDraft';
import { useConnectionDraft, type ConnectionDraft } from './useConnectionDraft';
import { useUnsavedChanges } from './navigation';
import { useToast } from './Toast';
import { RequestRetention } from './RequestRetention';
import { ArrowRight, ChevronDown, Clock3, Gauge, Link2, Save } from 'lucide-react';
import { api, type ConnectionOperations } from './api';
import { RequestBodyLimit } from './RequestBodyLimit';
import { ModelTraceSettings } from './ModelTrace';
import { ModelMappings } from './ModelMappings';

export function ConnectionSettings({
  operations,
  token,
  reload,
}: {
  operations: ConnectionOperations;
  token: string;
  reload: () => void;
}) {
  const notify = useToast();
  const [pending, setPending] = useState<'save' | 'update' | null>(null);
  const [saved, setSaved] = useState<ConnectionOperations | null>(null);
  // Keep the committed values until polling catches up with the POST response.
  const ops = saved && saved.revision > operations.revision ? saved : operations;
  const draft = useConnectionDraft(ops);
  const disabled = !!pending || operations.draining || !operations.storageHealthy;
  const canSave = !disabled && draft.count > 0 && !draft.blocked;
  useUnsavedChanges(draft.count > 0);
  const submit = async () => {
    if (!canSave) return;
    setPending('save');
    try {
      const next = await api<ConnectionOperations>(token, '/settings/connection', {
        revision: ops.revision,
        ...draft.edits,
      });
      setSaved(next);
      draft.reset();
      notify('连接与调度设置已保存。');
      reload();
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '保存失败，请重试。', 'error');
    } finally {
      setPending(null);
    }
  };
  const update = async (action: 'check' | 'update' | 'restore') => {
    if (disabled) return;
    setPending('update');
    try {
      await api(token, '/settings/model-trace/update', { revision: ops.revision, action });
      notify(
        {
          check: '正在检查 ModelTrace 更新。',
          update: '正在获取并验证 ModelTrace 更新。',
          restore: '已恢复内置版本并关闭自动更新。',
        }[action],
      );
      reload();
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : '更新失败，请重试。', 'error');
    } finally {
      setPending(null);
    }
  };
  return (
    <section className="panel connection-settings" aria-labelledby="connection-settings-title">
      <form
        noValidate
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <div className="settings-panel-header connection-save-bar">
          <div className="connection-heading">
            <h2 id="connection-settings-title">连接与调度</h2>
            <a className="text-button" href="?view=keys">
              设置 API Key 并发
              <ArrowRight size={14} aria-hidden="true" />
            </a>
          </div>
          <div className="connection-save-actions">
            <span aria-live="polite" className={draft.blocked ? 'field-error' : 'helper'}>
              {draft.count ? '已修改 ' + draft.count + ' 项' : '暂无更改'}
              {draft.blocked ? '，请检查' : ''}
            </span>
            <button
              type="button"
              className="text-button"
              disabled={!!pending || !draft.count}
              onClick={draft.reset}
            >
              撤销更改
            </button>
            <button type="submit" className="button primary" disabled={!canSave}>
              <Save size={15} aria-hidden="true" />
              {pending === 'save' ? '正在保存…' : '保存更改'}
            </button>
          </div>
        </div>
        <div className="connection-settings-sections">
          <section
            className="connection-setting-card capacity-card"
            aria-labelledby="capacity-title"
          >
            <div className="connection-setting-description">
              <SettingHeading id="capacity-title" icon={Gauge} title="服务总并发">
                <p>自动模式汇总所有账户的并发上限。</p>
                <p>当前账户合计可并发执行 {ops.accountCapacity} 个请求。</p>
                <p>手动模式可设 1–256 个请求，增删账户时保持不变。</p>
              </SettingHeading>
              <div className="connection-setting-status">
                <span>
                  <strong>{ops.active}</strong> / {ops.globalLimit}
                </span>
                <span>执行中</span>
              </div>
              <progress
                className="connection-setting-meter"
                value={Math.min(ops.active, ops.globalLimit)}
                max={Math.max(1, ops.globalLimit)}
                aria-label={`服务总并发：${ops.active} 个执行中，上限 ${ops.globalLimit}`}
              />
            </div>
            <GlobalLimit draft={draft.capacity} disabled={disabled} />
          </section>
          <QueueSettings operations={ops} draft={draft.queue} disabled={disabled} />
          <AffinitySettings draft={draft.affinity} disabled={disabled} />
          <RequestRetention value={ops.retentionDays} draft={draft.retention} disabled={disabled} />
          <RequestBodyLimit draft={draft.body} disabled={disabled} />
          <ModelTraceSettings
            config={ops.modelTrace}
            draft={draft.trace}
            disabled={disabled}
            update={update}
          />
          <ModelMappings draft={draft.mappings} disabled={disabled} />
        </div>
        <details className="connection-settings-rules">
          <summary>
            <ChevronDown size={14} aria-hidden="true" />
            并发与排队如何生效
          </summary>
          <ul>
            <li>
              自动模式按所有账户配置的并发上限求和，添加、删除账户或修改账户并发后自动调整；手动模式保持指定总上限。停用账户仍保留配置容量，但不会接收客户端请求。
            </li>
            <li>
              请求同时受服务总并发、账户并发与 API Key 并发限制；新账户默认 5
              并发，可在账户详情中修改。
            </li>
            <li>
              并发满额后进入队列；有容量时按入队顺序调度，受某个账户或 Key
              限制的请求不会阻塞其他可执行请求。
            </li>
            <li>
              降低并发不打断正在执行的请求，缩短队列不移除已有等待请求；超时设置仅对新入队请求生效。
            </li>
            <li>
              同一原生对话默认绑定账户 24 小时，临时分流也会续期。原账户满载时默认等待 5
              秒，额度耗尽、暂停或冷却时直接尝试其他账户。绑定时长与上游缓存有效期无关。
            </li>
            <li>队列满时返回 429，等待超时返回 504；暂停账户或分组会拒绝新请求并结束对应排队。</li>
          </ul>
        </details>
      </form>
    </section>
  );
}

function AffinitySettings({
  draft,
  disabled,
}: {
  draft: ConnectionDraft['affinity'];
  disabled: boolean;
}) {
  const id = useId();
  const { valid, validHours, validSeconds } = draft;
  const { hours, seconds } = draft.value;
  const feedbackId = draft.conflict || !valid ? id + '-help' : id + '-title-info';
  return (
    <section className="connection-setting-card capacity-card" aria-labelledby={`${id}-title`}>
      <div className="connection-setting-description">
        <SettingHeading id={`${id}-title`} icon={Link2} title="账户亲和">
          <p>原账户满载时优先等待，设为 0 秒立即分流。</p>
          <p>绑定 1–720 小时。等待 0–300 秒，计入排队超时。</p>
        </SettingHeading>
      </div>
      <div className="capacity-form">
        <div className="connection-duration-field">
          <label htmlFor={id}>账户亲和时间</label>
          <div className="connection-number">
            <input
              id={id}
              type="number"
              required
              step={1}
              min={1}
              max={720}
              value={Number.isNaN(hours) ? '' : hours}
              onChange={(event) => draft.edit({ hours: event.target.valueAsNumber, seconds })}
              disabled={disabled}
              aria-invalid={!validHours}
              aria-describedby={feedbackId}
            />
            <span>小时</span>
          </div>
        </div>
        <div className="connection-duration-field">
          <label htmlFor={`${id}-wait`}>账户亲和等待时间</label>
          <div className="connection-number">
            <input
              id={`${id}-wait`}
              type="number"
              required
              step={1}
              min={0}
              max={300}
              value={Number.isNaN(seconds) ? '' : seconds}
              onChange={(event) => draft.edit({ hours, seconds: event.target.valueAsNumber })}
              disabled={disabled}
              aria-invalid={!validSeconds}
              aria-describedby={feedbackId}
            />
            <span>秒</span>
          </div>
        </div>
        {draft.conflict || !valid ? (
          <p id={id + '-help'} className="field-error">
            {draft.conflict ? (
              <SettingConflict name="账户亲和设置" reset={draft.reset} disabled={disabled} />
            ) : (
              '绑定 1–720 小时。等待 0–300 秒，计入排队超时。'
            )}
          </p>
        ) : null}
      </div>
    </section>
  );
}

function GlobalLimit({
  draft,
  disabled,
}: {
  draft: ConnectionDraft['capacity'];
  disabled: boolean;
}) {
  const id = useId();
  const { valid } = draft;
  const { automatic, limit } = draft.value;
  const feedbackId = draft.conflict || !valid ? id + '-help' : 'capacity-title-info';
  return (
    <div className="capacity-form">
      <div className="capacity-mode">
        <label htmlFor={`${id}-mode`}>总并发模式</label>
        <select
          id={`${id}-mode`}
          value={automatic ? 'auto' : 'manual'}
          onChange={(event) => draft.edit({ automatic: event.target.value === 'auto', limit })}
          disabled={disabled}
          aria-describedby={feedbackId}
        >
          <option value="auto">自动</option>
          <option value="manual">手动</option>
        </select>
      </div>
      {!automatic ? (
        <div>
          <label htmlFor={id}>同时执行上限</label>
          <div className="connection-number">
            <input
              id={id}
              type="number"
              min={1}
              max={256}
              step={1}
              required
              value={Number.isNaN(limit) ? '' : limit}
              onChange={(event) => draft.edit({ automatic, limit: event.target.valueAsNumber })}
              disabled={disabled}
              aria-describedby={feedbackId}
            />
            <span>个请求</span>
          </div>
        </div>
      ) : null}
      {draft.conflict || !valid ? (
        <p id={id + '-help'} className="field-error">
          {draft.conflict ? (
            <SettingConflict name="服务总并发" reset={draft.reset} disabled={disabled} />
          ) : (
            '请输入 1–256 之间的整数。'
          )}
        </p>
      ) : null}
    </div>
  );
}

function QueueSettings({
  draft,
  disabled,
  operations: ops,
}: {
  draft: ConnectionDraft['queue'];
  disabled: boolean;
  operations: ConnectionOperations;
}) {
  const id = useId();
  const { valid } = draft;
  const { length, seconds } = draft.value;
  const feedbackId = draft.conflict || !valid ? id + '-help' : 'queue-settings-title-info';
  return (
    <section
      className="connection-setting-card capacity-card"
      aria-labelledby="queue-settings-title"
    >
      <div className="connection-setting-description">
        <SettingHeading id="queue-settings-title" icon={Clock3} title="等待队列">
          <p>并发满时排队，排队正文总量上限为 256 MiB。</p>
          <p>队列长度 1–4096，超时 1–300 秒。</p>
        </SettingHeading>
        <div className="connection-setting-status">
          <span>
            <strong>{ops.queued}</strong> / {ops.queueLimit}
          </span>
          <span>排队中</span>
        </div>
        <progress
          className="connection-setting-meter"
          value={Math.min(ops.queued, ops.queueLimit)}
          max={Math.max(1, ops.queueLimit)}
          aria-label={`等待队列：${ops.queued} 个排队中，上限 ${ops.queueLimit}`}
        />
      </div>
      <div className="capacity-form">
        <div>
          <label htmlFor={`${id}-length`}>最多等待请求数</label>
          <input
            id={`${id}-length`}
            type="number"
            min={1}
            max={4096}
            step={1}
            required
            value={Number.isNaN(length) ? '' : length}
            onChange={(event) => draft.edit({ length: event.target.valueAsNumber, seconds })}
            disabled={disabled}
            aria-describedby={feedbackId}
          />
        </div>
        <div>
          <label htmlFor={`${id}-seconds`}>等待超时（秒）</label>
          <input
            id={`${id}-seconds`}
            type="number"
            min={1}
            max={300}
            step={1}
            required
            value={Number.isNaN(seconds) ? '' : seconds}
            onChange={(event) => draft.edit({ length, seconds: event.target.valueAsNumber })}
            disabled={disabled}
            aria-describedby={feedbackId}
          />
        </div>
        {draft.conflict || !valid ? (
          <p id={id + '-help'} className="field-error">
            {draft.conflict ? (
              <SettingConflict name="等待队列" reset={draft.reset} disabled={disabled} />
            ) : (
              '队列长度 1–4096，超时 1–300 秒。'
            )}
          </p>
        ) : null}
      </div>
    </section>
  );
}
