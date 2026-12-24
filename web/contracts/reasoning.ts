export const traceEffortLabels = [
  ['low', '低'],
  ['medium', '中'],
  ['high', '高'],
  ['xhigh', '更高'],
  ['max', '最大'],
] as const;

export const effortLabels = [
  ['none', '不推理'],
  ['minimal', '最低'],
  ...traceEffortLabels,
  ['ultra', '极致'],
  ['persistent', '持续'],
] as const;
