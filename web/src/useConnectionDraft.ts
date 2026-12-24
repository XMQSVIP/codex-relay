import type { ConnectionEdits, ConnectionOperations } from './api';
import { validCodexModel } from './codexConfig';
import { useSettingDraft } from './useSettingDraft';

type Rules = ConnectionOperations['modelMappings'];

function validationError(rules: Rules) {
  const sources = new Set<string>();
  for (const [index, { source, target }] of rules.entries()) {
    const prefix = `第 ${index + 1} 条映射`;
    if (!source || !target) return `${prefix}需要填写两个模型 ID。`;
    if (!validCodexModel(source) || !validCodexModel(target)) {
      return `${prefix}的模型 ID 只能包含英文字母、数字和 -_.:/。`;
    }
    if (source === target) return `${prefix}的请求模型与目标模型不能相同。`;
    if (sources.has(source)) return `${prefix}的请求模型与前面的规则重复。`;
    sources.add(source);
  }
}

function inRange(value: number, min: number, max: number) {
  return Number.isInteger(value) && value >= min && value <= max;
}

export function useConnectionDraft(ops: ConnectionOperations) {
  const capacity = useSettingDraft(
    { automatic: ops.globalLimitAuto, limit: ops.manualGlobalLimit },
    (a, b) => a.automatic === b.automatic && (a.automatic || a.limit === b.limit),
  );
  const queue = useSettingDraft({ length: ops.queueLimit, seconds: ops.queueTimeoutSeconds });
  const affinity = useSettingDraft({
    hours: ops.nativeAffinityTtlHours,
    seconds: ops.nativeAffinityWaitSeconds,
  });
  const retention = useSettingDraft({ days: ops.retentionDays });
  const body = useSettingDraft(
    {
      mode: ops.requestBodyLimitMiB === 0 ? 'adaptive' : 'custom',
      custom: String(ops.requestBodyLimitMiB || 128),
    },
    (a, b) => a.mode === b.mode && (a.mode === 'adaptive' || Number(a.custom) === Number(b.custom)),
  );
  const trace = useSettingDraft({
    ...ops.modelTrace.schedule,
    autoUpdate: ops.modelTrace.autoUpdate,
    skipDegraded: ops.modelTrace.skipDegraded,
  });
  const mappings = useSettingDraft(
    ops.modelMappings,
    (a, b) =>
      a.length === b.length &&
      a.every((rule, i) => rule.source === b[i].source && rule.target === b[i].target),
  );
  const { automatic, limit } = capacity.value;
  const { hours, seconds } = affinity.value;
  const validHours = inRange(hours, 1, 720);
  const validSeconds = inRange(seconds, 0, 300);
  const adaptive = body.value.mode === 'adaptive';
  const size = adaptive ? 0 : Number(body.value.custom);
  const { autoUpdate, skipDegraded, ...schedule } = trace.value;
  const missing = !ops.modelTrace.models.includes(schedule.model);
  const mappingError = validationError(mappings.value);
  const sections = {
    capacity: { ...capacity, valid: automatic || inRange(limit, 1, 256) },
    queue: {
      ...queue,
      valid: inRange(queue.value.length, 1, 4096) && inRange(queue.value.seconds, 1, 300),
    },
    affinity: { ...affinity, valid: validHours && validSeconds, validHours, validSeconds },
    retention: { ...retention, valid: inRange(retention.value.days, 1, 365) },
    body: { ...body, valid: adaptive || inRange(size, 1, 0xffffffff) },
    trace: { ...trace, missing, valid: !missing && inRange(schedule.intervalHours, 1, 720) },
    mappings: { ...mappings, error: mappingError, valid: !mappingError },
  };
  const changed = Object.values(sections).filter((section) => section.dirty);
  const edits: ConnectionEdits = {
    ...(capacity.dirty &&
      (automatic ? { globalLimitAuto: true } : { globalLimitAuto: false, globalLimit: limit })),
    ...(queue.dirty && {
      queueLimit: queue.value.length,
      queueTimeoutSeconds: queue.value.seconds,
    }),
    ...(affinity.dirty && { nativeAffinityTtlHours: hours, nativeAffinityWaitSeconds: seconds }),
    ...(retention.dirty && { retentionDays: retention.value.days }),
    ...(body.dirty && { requestBodyLimitMiB: size }),
    ...(trace.dirty && {
      schedule,
      autoUpdate,
      ...(skipDegraded !== ops.modelTrace.skipDegraded ? { skipDegraded } : {}),
    }),
    ...(mappings.dirty && { modelMappings: mappings.value }),
  };
  return {
    ...sections,
    edits,
    count: changed.length,
    blocked: changed.some((section) => section.conflict || !section.valid),
    reset: () => changed.forEach((section) => section.reset()),
  };
}
export type ConnectionDraft = ReturnType<typeof useConnectionDraft>;
