import { useState } from 'react';
import { traceEffortLabels } from '../contracts/reasoning';
import { SettingHeading } from './SettingHeading';
import { Fingerprint, LoaderCircle, TriangleAlert } from 'lucide-react';
import { api, type AccountPolicy, type ConnectionOperations } from './api';
import { timestamp } from './dateRange';
import { Modal } from './ui';
import type { ConnectionDraft } from './useConnectionDraft';
import { SettingConflict } from './useSettingDraft';
import './model-trace.css';

type Config = ConnectionOperations['modelTrace'];
type Report = NonNullable<import('../contracts/admin').AccountModelTrace['report']>['latest'];
const percent = (value: number) => (value * 100).toFixed(1) + '%';

export function ModelTraceSettings({
  config,
  disabled,
  draft,
  update,
}: {
  config: Config;
  disabled: boolean;
  draft: ConnectionDraft['trace'];
  update: (action: 'check' | 'update' | 'restore') => Promise<void>;
}) {
  const { missing, valid } = draft;
  const { autoUpdate, enabled, model, reasoningEffort, intervalHours, skipDegraded } = draft.value;
  const busy = disabled || !!config.updating;
  return (
    <section className="connection-setting-card trace-settings" aria-labelledby="trace-title">
      <div className="connection-setting-description">
        <SettingHeading id="trace-title" icon={Fingerprint} title="模型降智检测">
          <p>每轮依次发送 3 个请求，消耗上游额度。</p>
          <p>
            启动、定时和手动检测默认使用低（low）。选择“跟随上游”时不指定等级。请确认目标模型支持所选等级，否则检测可能失败。
          </p>
          <p>
            开启后，每次账户启动成功会自动检测一次，之后按设定间隔检测。检测不占用账户或全局推理并发名额，满载时也可运行。勾选“自动跳过降智账户”后，指纹不符时会跳过该账户的
            API Key
            请求。已绑定账户的续聊保留原账户和完整上下文，有其他未告警账户时请重新开始会话。同组只有该账户时仍可继续。
          </p>
          <p>
            检测间隔可设 1–720 小时。自动更新每天从 GitHub
            检查一次，通过本地验证后生效，不消耗模型额度。
          </p>
        </SettingHeading>
      </div>
      <div className="trace-form">
        <div className="trace-toggles">
          <label>
            <input
              type="checkbox"
              checked={enabled}
              disabled={disabled}
              onChange={(e) => draft.edit({ ...draft.value, enabled: e.target.checked })}
            />
            定时自动检测
          </label>
          <label>
            <input
              type="checkbox"
              checked={autoUpdate}
              disabled={disabled}
              onChange={(e) => draft.edit({ ...draft.value, autoUpdate: e.target.checked })}
            />
            自动更新算法、题目和指纹库
          </label>
          <label>
            <input
              type="checkbox"
              checked={skipDegraded}
              disabled={disabled}
              onChange={(e) => draft.edit({ ...draft.value, skipDegraded: e.target.checked })}
            />
            自动跳过降智账户
          </label>
        </div>
        <label>
          定时检测模型
          <select
            value={model}
            disabled={disabled}
            onChange={(e) => draft.edit({ ...draft.value, model: e.target.value })}
          >
            {missing ? (
              <option disabled value={model}>
                {model}（未收录）
              </option>
            ) : null}
            {config.models.map((id) => (
              <option key={id}>{id}</option>
            ))}
          </select>
        </label>
        <label>
          推理等级
          <select
            value={reasoningEffort ?? ''}
            disabled={disabled}
            onChange={(e) =>
              draft.edit({
                ...draft.value,
                reasoningEffort:
                  traceEffortLabels.find(([id]) => id === e.target.value)?.[0] ?? null,
              })
            }
          >
            <option value="">跟随上游</option>
            {traceEffortLabels.map(([value, label]) => (
              <option key={value} value={value}>
                {label}（{value}）
              </option>
            ))}
          </select>
        </label>
        <label>
          检测间隔（小时）
          <input
            type="number"
            required
            min={1}
            max={720}
            value={Number.isNaN(intervalHours) ? '' : intervalHours}
            disabled={disabled}
            onChange={(e) => draft.edit({ ...draft.value, intervalHours: e.target.valueAsNumber })}
          />
        </label>
        {!valid && !missing ? (
          <span className="field-error" role="alert">
            检测间隔应为 1–720 个整数小时。
          </span>
        ) : null}
        {missing ? (
          <span className="field-error" role="alert">
            当前指纹库不含此模型，请重新选择。保存前不会启动该定时检测。
          </span>
        ) : null}
        {draft.conflict ? (
          <SettingConflict name="检测设置" reset={draft.reset} disabled={disabled} />
        ) : null}
      </div>
      <section className="trace-update" aria-label="ModelTrace 更新">
        <div className="trace-version">
          <p>
            <strong>ModelTrace v6</strong> · {config.builtin ? '内置版本' : '在线版本'}{' '}
            <a
              href={'https://github.com/xqy2006/ModelTrace/tree/' + config.revision}
              target="_blank"
              rel="noreferrer"
            >
              {config.revision.slice(0, 8)}
            </a>{' '}
            ·{' '}
            <a href="/modeltrace-LICENSE.txt" target="_blank" rel="noreferrer">
              MIT 许可
            </a>
          </p>
          <p className="helper">
            指纹库 {timestamp(config.builtAt)} · {config.models.length} 个模型
          </p>
        </div>
        <div className="trace-update-controls">
          <p className="helper" role="status">
            {config.updating ? (
              config.updating === 'check' ? (
                '正在检查更新…'
              ) : (
                '正在获取并验证更新…'
              )
            ) : (
              <>
                {config.checkedAt ? '上次检查 ' + timestamp(config.checkedAt) : '尚未检查更新'}
                {config.availableRevision
                  ? ' · 发现新版本 ' + config.availableRevision.slice(0, 8)
                  : config.checkedAt && !config.updateError
                    ? ' · 已是最新版本'
                    : null}
              </>
            )}
          </p>
          {!config.updating && config.updateError ? (
            <p role="alert" className="field-error">
              {config.updateError} 当前版本继续可用。
            </p>
          ) : null}
          <div className="trace-update-actions">
            <button
              type="button"
              className="button secondary"
              disabled={busy}
              onClick={() => void update('check')}
            >
              检查更新
            </button>
            <button
              type="button"
              className="button secondary"
              disabled={busy}
              onClick={() => void update('update')}
            >
              立即更新
            </button>
            <button
              type="button"
              className="text-button"
              disabled={busy || config.builtin || draft.dirty}
              onClick={() => void update('restore')}
            >
              恢复内置版本
            </button>
          </div>
          {!config.builtin ? (
            <p className="helper">
              恢复内置版本会关闭自动更新。
              {!config.builtinHasTarget ? '内置版缺少当前模型，定时检测也将关闭并重置。' : ''}
            </p>
          ) : null}
        </div>
      </section>
    </section>
  );
}

function verdict(report: Report) {
  if (!report.score) return '检测失败';
  if (report.score.valid < 3) return '样本不足';
  if (!report.score.accepted) return '无法判定';
  return report.score.accepted === report.model ? '未降智' : '疑似降智';
}

export function ModelTraceButton({ policy, open }: { policy: AccountPolicy; open: () => void }) {
  const { running, report } = policy.modelTrace ?? {};
  const warning = report?.warnings.at(-1);
  const Icon = warning ? TriangleAlert : running ? LoaderCircle : Fingerprint;
  const result = warning ? '疑似降智' : report ? verdict(report.latest) : null;
  const label = running
    ? (warning ? '疑似降智 · ' : '') + '检测中 ' + running.round + '/3'
    : result;
  const tone = warning ? ' trace-warning' : label === '未降智' ? ' trace-match' : '';
  return (
    <button
      type="button"
      className={'trace-button' + tone}
      onClick={open}
      aria-label={'降智检测：' + policy.name + (label ? '，' + label : '')}
      title={warning ? warning.model + ' → ' + warning.score?.accepted : '查看或手动检测模型指纹'}
    >
      <Icon size={14} aria-hidden="true" className={running && !warning ? 'spin' : undefined} />
      {label ?? '降智检测'}
    </button>
  );
}

export function ModelTraceDialog({
  policy,
  config,
  disabled,
  token,
  close,
  reload,
}: {
  policy: AccountPolicy;
  config: Config;
  disabled: boolean;
  token: string;
  close: () => void;
  reload: () => Promise<void>;
}) {
  const { running, report } = policy.modelTrace ?? {};
  const latest = report?.latest;
  const score = latest?.score;
  const [selected, setModel] = useState(
    report?.warnings.at(-1)?.model ?? running?.model ?? config.schedule.model,
  );
  const model = config.models.includes(selected) ? selected : '';
  const target = running?.model ?? model;
  const effort = running ? running.reasoningEffort : config.schedule.reasoningEffort;
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const change = async () => {
    setPending(true);
    setError('');
    try {
      await api(
        token,
        '/accounts/' + policy.id + '/model-trace' + (running ? '/cancel' : ''),
        running ? {} : { model },
      );
      await reload();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '请刷新账户状态后重试。');
    } finally {
      setPending(false);
    }
  };
  const unconfigured = !policy.enabled || !policy.route;
  return (
    <Modal title="GPT 降智检测" close={close} trapFocus>
      <div className="trace-dialog">
        <div>
          <strong>{policy.name}</strong>
          <p className="helper">
            ModelTrace v6 · {running ? '本轮版本' : config.models.length + ' 个模型'} ·{' '}
            {(running?.revision ?? config.revision).slice(0, 8)}
          </p>
        </div>
        <label>
          目标模型
          <select
            value={target}
            onChange={(e) => setModel(e.target.value)}
            disabled={pending || !!running}
          >
            {!config.models.includes(target) ? (
              <option disabled value={target}>
                {target || '请重新选择模型'}
              </option>
            ) : null}
            {config.models.map((id) => (
              <option key={id}>{id}</option>
            ))}
          </select>
        </label>
        <p className="helper">
          推理等级：{effort ?? '跟随上游'}。使用该账户和已配置的代理发送 3
          道选数题，消耗上游额度。检测不占用推理并发名额，关闭窗口后仍会继续。
        </p>
        {unconfigured ? <p className="helper">请先配置并启用账户。</p> : null}
        {running ? (
          <p role="status">
            {running.automatic ? '自动' : '手动'}检测中 · 第 {running.round} / 3 题
          </p>
        ) : null}
        <button
          className={running ? 'button secondary' : 'button primary'}
          disabled={
            pending || (!running && (disabled || unconfigured || !config.models.includes(model)))
          }
          onClick={() => void change()}
        >
          {running ? '取消检测' : latest ? '重新检测' : '开始检测'}
        </button>
        {error ? (
          <p className="field-error" role="alert">
            {error}
          </p>
        ) : null}
        {latest ? (
          <section className="trace-result" aria-live="polite">
            <strong>最近结果 · {verdict(latest)}</strong>
            <p className="helper">
              {timestamp(latest.checkedAt)} · {latest.automatic ? '自动' : '手动'} ·{' '}
              {latest.revision.slice(0, 8)}
            </p>
            <p>
              请求模型 {latest.model} · 推理等级 {latest.reasoningEffort ?? '跟随上游'}
            </p>
            {score ? (
              <>
                <p>有效样本 {score.valid}/3</p>
                {score.accepted ? (
                  <p>
                    匹配模型 {score.accepted}（{percent(score.probability)}）
                  </p>
                ) : null}
                {score.valid === 3 ? (
                  <p>
                    目标模型概率 {percent(score.targetProbability)} · 未知来源{' '}
                    {percent(score.unknownProbability)}
                  </p>
                ) : null}
              </>
            ) : (
              <p className="field-error">{latest.errorCode} · 请查看请求记录或稍后重试。</p>
            )}
          </section>
        ) : null}
        {report?.warnings.length ? (
          <section className="trace-result trace-warning">
            <strong>
              {config.skipDegraded ? '疑似降智 · API Key 请求已跳过' : '疑似降智 · 仍可调度'}
            </strong>
            {report.warnings.map((w) => (
              <p key={w.model}>
                {w.model} → {w.score?.accepted} · {timestamp(w.checkedAt)}
              </p>
            ))}
            <p>同一目标模型复测匹配后解除对应警告。</p>
          </section>
        ) : null}
        <p className="helper">
          指纹只反映选数行为的相似程度。提示词和推理设置可能影响结果，无法据此确认上游换模或能力下降。
        </p>
      </div>
    </Modal>
  );
}
