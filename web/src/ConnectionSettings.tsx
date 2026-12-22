import { useId, useState } from 'react';
import { SettingConflict, useSettingDraft } from './useSettingDraft';
import type { ReactNode } from 'react';
import { ArrowRight, ChevronDown, Clock3, Gauge, Link2, Save } from 'lucide-react';
import type { ConnectionOperations } from './api';
import { RequestBodyLimit } from './RequestBodyLimit';
import { ModelMappings } from './ModelMappings';

export function ConnectionSettings({
  operations: ops,
  disabled,
  save,
  children,
}: {
  operations: ConnectionOperations;
  disabled: boolean;
  save: (path: string, body: object, message: string) => Promise<boolean>;
  children: ReactNode;
}) {
  return (
    <section className="panel connection-settings" aria-labelledby="connection-settings-title">
      <div className="settings-panel-header">
        <h2 id="connection-settings-title">连接与调度</h2>
        <a className="text-button" href="?view=keys">
          设置 API Key 并发
          <ArrowRight size={14} aria-hidden="true" />
        </a>
      </div>
      <div className="connection-settings-sections">
        <section className="connection-setting-card capacity-card" aria-labelledby="capacity-title">
          <div className="connection-setting-description">
            <h3 id="capacity-title">
              <Gauge size={17} aria-hidden="true" />
              服务总并发
            </h3>
            <p className="helper">自动汇总账户并发，或手动设置服务上限。</p>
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
          <GlobalLimit
            operations={ops}
            disabled={disabled}
            save={(values) =>
              save('/settings/concurrency', values, '服务总并发已保存，新请求将按新上限调度。')
            }
          />
        </section>
        <QueueSettings
          operations={ops}
          disabled={disabled}
          save={(queueLimit, queueTimeoutSeconds) =>
            save(
              '/settings/queue',
              { queueLimit, queueTimeoutSeconds },
              '等待队列已保存，新入队请求将使用新设置。',
            )
          }
        />
        <AffinitySettings
          operations={ops}
          disabled={disabled}
          save={(nativeAffinityTtlHours, nativeAffinityWaitSeconds) =>
            save(
              '/settings/native-affinity',
              { nativeAffinityTtlHours, nativeAffinityWaitSeconds },
              '账户亲和设置已保存，等待时间对新请求生效。',
            )
          }
        />
        {children}
        <RequestBodyLimit
          value={ops.requestBodyLimitMiB}
          disabled={disabled}
          save={(requestBodyLimitMiB) =>
            save(
              '/settings/request-body-limit',
              { requestBodyLimitMiB },
              '请求体大小上限已保存，对新请求立即生效。',
            )
          }
        />
        <ModelMappings
          rules={ops.modelMappings}
          disabled={disabled}
          save={(modelMappings) =>
            save('/settings/model-mappings', { modelMappings }, '模型映射已保存，对新请求生效。')
          }
        />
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
    </section>
  );
}

function AffinitySettings({
  operations: ops,
  disabled,
  save,
}: {
  operations: ConnectionOperations;
  disabled: boolean;
  save: (hours: number, seconds: number) => Promise<boolean>;
}) {
  const draft = useSettingDraft({
    hours: ops.nativeAffinityTtlHours,
    seconds: ops.nativeAffinityWaitSeconds,
  });
  const { hours, seconds } = draft.value;
  const validHours = Number.isInteger(hours) && hours >= 1 && hours <= 720;
  const validSeconds = Number.isInteger(seconds) && seconds >= 0 && seconds <= 300;
  const valid = validHours && validSeconds;
  const id = useId();
  const [pending, setPending] = useState(false);
  const submit = async () => {
    if (disabled || pending || !valid || !draft.dirty || draft.conflict) return;
    setPending(true);
    try {
      if (await save(hours, seconds)) draft.reset();
    } finally {
      setPending(false);
    }
  };
  return (
    <section className="connection-setting-card capacity-card" aria-labelledby={`${id}-title`}>
      <div className="connection-setting-description">
        <h3 id={`${id}-title`}>
          <Link2 size={17} aria-hidden="true" />
          账户亲和
        </h3>
        <p className="helper">原账户满载时优先等待，设为 0 秒立即分流。</p>
      </div>
      <form
        className="capacity-form"
        aria-busy={pending}
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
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
              disabled={disabled || pending}
              aria-invalid={!validHours}
              aria-describedby={`${id}-help`}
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
              disabled={disabled || pending}
              aria-invalid={!validSeconds}
              aria-describedby={`${id}-help`}
            />
            <span>秒</span>
          </div>
        </div>
        <button
          type="submit"
          className="button secondary"
          disabled={disabled || pending || !valid || !draft.dirty || draft.conflict}
        >
          <Save size={15} aria-hidden="true" />
          {pending ? '正在保存…' : '保存亲和时间'}
        </button>
        <p id={`${id}-help`} className={valid ? 'helper' : 'field-error'}>
          {draft.conflict ? (
            <SettingConflict
              name="账户亲和设置"
              reset={draft.reset}
              disabled={disabled || pending}
            />
          ) : (
            '绑定 1–720 小时。等待 0–300 秒，计入排队超时。'
          )}
        </p>
      </form>
    </section>
  );
}

function GlobalLimit({
  operations: ops,
  disabled,
  save,
}: {
  operations: ConnectionOperations;
  disabled: boolean;
  save: (value: { globalLimitAuto: boolean; globalLimit?: number }) => Promise<boolean>;
}) {
  const draft = useSettingDraft({ automatic: ops.globalLimitAuto, limit: ops.manualGlobalLimit });
  const { automatic, limit } = draft.value;
  const id = useId();
  const valid = automatic || (Number.isInteger(limit) && limit >= 1 && limit <= 256);
  const dirty =
    automatic !== ops.globalLimitAuto || (!automatic && limit !== ops.manualGlobalLimit);
  const submit = async () => {
    if (!valid || !dirty || disabled || draft.conflict) return;
    if (
      await save(
        automatic ? { globalLimitAuto: true } : { globalLimitAuto: false, globalLimit: limit },
      )
    )
      draft.reset();
  };
  return (
    <form
      className="capacity-form"
      onSubmit={(event) => {
        event.preventDefault();
        void submit();
      }}
    >
      <div className="capacity-mode">
        <label htmlFor={`${id}-mode`}>总并发模式</label>
        <select
          id={`${id}-mode`}
          value={automatic ? 'auto' : 'manual'}
          onChange={(event) => draft.edit({ automatic: event.target.value === 'auto', limit })}
          disabled={disabled}
          aria-describedby={`${id}-help`}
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
              aria-describedby={`${id}-help`}
            />
            <span>个请求</span>
          </div>
        </div>
      ) : null}
      <button
        className="button secondary"
        disabled={disabled || !valid || !dirty || draft.conflict}
      >
        <Save size={15} aria-hidden="true" />
        保存并发
      </button>
      <p id={`${id}-help`} className="helper">
        {draft.conflict ? (
          <SettingConflict name="服务总并发" reset={draft.reset} disabled={disabled} />
        ) : automatic ? (
          `当前账户合计可并发执行 ${ops.accountCapacity} 个请求。`
        ) : (
          '可设 1–256 个请求，增删账户时保持不变。'
        )}
      </p>
    </form>
  );
}

function QueueSettings({
  operations: ops,
  disabled,
  save,
}: {
  operations: ConnectionOperations;
  disabled: boolean;
  save: (length: number, seconds: number) => Promise<boolean>;
}) {
  const draft = useSettingDraft({ length: ops.queueLimit, seconds: ops.queueTimeoutSeconds });
  const { length, seconds } = draft.value;
  const id = useId();
  const valid =
    Number.isInteger(length) &&
    length >= 1 &&
    length <= 4096 &&
    Number.isInteger(seconds) &&
    seconds >= 1 &&
    seconds <= 300;
  return (
    <section
      className="connection-setting-card capacity-card"
      aria-labelledby="queue-settings-title"
    >
      <div className="connection-setting-description">
        <h3 id="queue-settings-title">
          <Clock3 size={17} aria-hidden="true" />
          等待队列
        </h3>
        <p className="helper">并发满时排队，排队正文总量上限为 256 MiB。</p>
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
      <form
        className="capacity-form"
        onSubmit={async (event) => {
          event.preventDefault();
          if (valid && !disabled && draft.dirty && !draft.conflict && (await save(length, seconds)))
            draft.reset();
        }}
      >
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
            aria-describedby={`${id}-help`}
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
            aria-describedby={`${id}-help`}
          />
        </div>
        <button
          className="button secondary"
          disabled={disabled || !valid || !draft.dirty || draft.conflict}
        >
          <Save size={15} aria-hidden="true" />
          保存队列
        </button>
        <p id={`${id}-help`} className="helper">
          {draft.conflict ? (
            <SettingConflict name="等待队列" reset={draft.reset} disabled={disabled} />
          ) : (
            '队列长度 1–4096，超时 1–300 秒。'
          )}
        </p>
      </form>
    </section>
  );
}
