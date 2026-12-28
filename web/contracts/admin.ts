import { z } from 'zod';
import { validAccountConcurrency } from './accountConcurrency';
import { effortLabels, traceEffortLabels } from './reasoning';

export const accessConfigSchema = z.strictObject({
  passwordEnabled: z.boolean(),
  allowPublicAccess: z.boolean(),
  userAgentAllowlist: z.strictObject({
    regex: z.boolean(),
    rules: z.array(z.string().min(1).max(512)).max(32),
  }),
});
export type AccessConfig = z.infer<typeof accessConfigSchema>;

export const transportConfigSchema = z.strictObject({
  coreVersion: z.string().min(1).nullable(),
  automaticUserAgent: z.string().nullable(),
  accounts: z.array(z.strictObject({ id: z.uuid(), name: z.string() })),
  settings: z.strictObject({
    revision: z.number().int().nonnegative(),
    enabled: z.boolean(),
    accountIds: z.array(z.uuid()),
    mode: z.enum(['auto', 'ws', 'sse']),
    userAgent: z.string().min(1).max(1024).nullable(),
  }),
});
export type TransportConfig = z.infer<typeof transportConfigSchema>;

const baseLevel = z.enum(['OFF', 'ERROR', 'WARN', 'INFO']);
export const serviceLogSchema = z.strictObject({
  level: baseLevel.or(z.literal('DEBUG')),
  baseLevel,
  debugUntil: z.number().int().positive().nullable(),
  fileLogging: z.boolean(),
  retentionDays: z.number().int().min(1).max(90),
  fileMiB: z.number().int().min(1).max(50),
  backups: z.number().int().min(0).max(2),
  revision: z.number().int().nonnegative(),
});
export type ServiceLogSettings = z.infer<typeof serviceLogSchema>;
export const debugSettingsSchema = z.object({
  enabled: z.boolean(),
  revision: z.number().int().nonnegative(),
});
export type DebugSettings = z.infer<typeof debugSettingsSchema>;
const contentBodySchema = z.object({
  body: z.unknown(),
  truncated: z.boolean(),
  debug: z.boolean().optional(),
  debugRevision: z.number().int().nonnegative().optional(),
  encoding: z.enum(['utf8', 'base64']).optional(),
  complete: z.boolean().optional(),
});
export const requestContentSchema = z.object({
  id: z.string(),
  request: contentBodySchema.extend({ textOmitted: z.boolean() }).nullable(),
  response: contentBodySchema
    .extend({ transport: z.string(), statusCode: z.number().nullable() })
    .nullable(),
});
export type RequestContent = z.infer<typeof requestContentSchema>;

const modelId = z
  .string()
  .min(1)
  .max(128)
  .regex(/^[A-Za-z0-9._:/-]+$/);
const modelLists = {
  models: z.array(modelId).max(32),
  deniedModels: z.array(modelId).max(32),
};
export const clientKeySchema = z.strictObject({
  id: z.string().uuid(),
  name: z.string(),
  prefix: z.string(),
  secret: z.string().nullable().optional(),
  groupId: z.string().uuid(),
  groupIds: z
    .array(z.string().uuid())
    .min(1)
    .max(64)
    .refine((ids) => new Set(ids).size === ids.length),
  ...modelLists,
  state: z.enum(['active', 'paused', 'expired', 'revoked']),
  createdAt: z.number(),
  expiresAt: z.number().nullable(),
  lastAuthenticatedAt: z.number().nullable(),
  revision: z.number().int().positive(),
  maxConcurrency: z.number().int().min(0).max(256),
  fastMode: z.boolean(),
});
export type ClientKey = z.infer<typeof clientKeySchema>;
export const copiedGroupKeySchema = z.strictObject({ secret: z.string().min(1) });
export type CopiedGroupKey = z.infer<typeof copiedGroupKeySchema>;
export const groupKeysSchema = z.strictObject({
  keys: z.array(clientKeySchema.omit({ secret: true })),
});
export type GroupKeys = z.infer<typeof groupKeysSchema>;
export const groupMembersUpdatedSchema = z.strictObject({ ok: z.literal(true) });
export const accountOrderSchema = z.strictObject({
  revision: z.number().int().positive(),
  accountOrder: z
    .array(z.uuid())
    .max(32)
    .refine((ids) => new Set(ids).size === ids.length),
});
export type AccountOrder = z.infer<typeof accountOrderSchema>;

export const modelMappingsSchema = z
  .array(
    z
      .strictObject({ source: modelId, target: modelId })
      .refine((rule) => rule.source !== rule.target),
  )
  .max(64)
  .refine((rules) => new Set(rules.map((rule) => rule.source)).size === rules.length);

export const nativeAffinitySettingsSchema = z.object({
  nativeAffinityTtlHours: z.number().int().min(1).max(720),
  nativeAffinityWaitSeconds: z.number().int().min(0).max(300),
});
export type NativeAffinitySettings = z.infer<typeof nativeAffinitySettingsSchema>;

// Codex owns the remaining model fields. Preserve them across client versions.
export const modelCatalogSchema = z.strictObject({
  models: z
    .array(
      z.looseObject({
        slug: z.string().trim().min(1),
        display_name: z.string().trim().min(1),
        base_instructions: z.string().min(1),
      }),
    )
    .min(1)
    .max(512),
});
export type ModelCatalog = z.infer<typeof modelCatalogSchema>;

export const nativeFeatureSchema = z.enum([
  'imageInput',
  'audioInput',
  'namespacedTools',
  'webSearch',
  'imageGeneration',
]);
export type NativeFeature = z.infer<typeof nativeFeatureSchema>;

export const testChatAttachmentSchema = z.discriminatedUnion('type', [
  z.strictObject({
    type: z.literal('input_audio'),
    audio_url: z.string().startsWith('data:audio/'),
  }),
  z.strictObject({
    type: z.literal('input_image'),
    image_url: z.string().startsWith('data:image/'),
  }),
]);
export type TestChatAttachment = z.infer<typeof testChatAttachmentSchema>;

export const nativeCapabilitiesSchema = z.object({
  installation: z.string(),
  provider: z.string(),
  checkedAt: z.number(),
  stale: z.boolean(),
  models: z.array(
    z.object({
      id: z.string(),
      model: z.string(),
      inputModalities: z.array(z.string()).nullable(),
      supportedReasoningEfforts: z
        .array(z.object({ reasoningEffort: z.string(), description: z.string() }))
        .nullable(),
      serviceTiers: z
        .array(z.object({ id: z.string(), name: z.string(), description: z.string() }))
        .nullable(),
      defaultReasoningEffort: z.string().nullable().optional(),
      defaultServiceTier: z.string().nullable(),
    }),
  ),
  webSearch: z.boolean().nullable(),
  imageGeneration: z.boolean().nullable(),
  errorCode: z.string().nullable(),
  verifiedFeatures: z.array(nativeFeatureSchema).optional(),
  verifiedModel: z.string().nullable().optional(),
  verificationErrors: z.record(z.string(), z.string()).optional(),
});
export type NativeCapabilities = z.infer<typeof nativeCapabilitiesSchema>;

export const accountMembershipSchema = z.object({
  groupIds: z.array(z.string().uuid()).min(1).max(64),
  groupId: z.never().optional(),
});
export type AccountMembership = Pick<z.infer<typeof accountMembershipSchema>, 'groupIds'>;

// This is the source of the console types for these responses. Only tests load
// the validators; production code imports their inferred types through api.ts.
export const accountSubscriptionSchema = z.object({
  status: z.enum(['unknown', 'unsupported', 'current', 'stale', 'error']),
  planType: z.string().nullable().optional(),
  startsAt: z.number().nullable().optional(),
  expiresAt: z.number().nullable().optional(),
  willRenew: z.boolean().nullable().optional(),
  checkedAt: z.number().optional(),
  lastAttemptAt: z.number().optional(),
  nextAttemptAt: z.number().optional(),
  errorCode: z.string().nullable().optional(),
});

export const runtimeClientSchema = z.object({
  pid: z.number(),
  clientInfo: z.object({ name: z.string(), title: z.string(), version: z.string() }),
  userAgent: z.string().nullable(),
  appServerVersion: z.string().nullable(),
  appServerSha256: z.string().min(1),
});

export const accountSchema = z.object({
  id: z.string(),
  name: z.string(),
  note: z.string(),
  email: z.string().nullable(),
  autoName: z.boolean(),
  metadataRevision: z.number().int().nonnegative(),
  createdAt: z.number(),
  state: z.string(),
  pid: z.number().nullable(),
  account: z
    .object({
      type: z.string(),
      email: z.string().nullable(),
      planType: z.string().nullable(),
    })
    .nullable(),
  subscription: accountSubscriptionSchema.nullable().optional(),
  source: z.enum(['isolated', 'native-config', 'shared-desktop', 'api-key', 'siwc']).optional(),
  upstream: z
    .object({
      baseUrl: z.string(),
      transport: z.enum(['http-sse', 'ws-first']),
      hasApiKey: z.boolean(),
    })
    .nullable()
    .optional(),
  credentialSource: z
    .enum(['managed', 'external', 'desktop', 'native-login', 'api-key', 'siwc'])
    .nullable()
    .optional(),
  planType: z.string().nullable().optional(),
  clients: z.array(runtimeClientSchema).optional(),
});

export const accountExitSchema = z.strictObject({
  ok: z.literal(true),
  recorded: z.boolean(),
  warning: z.string().nullable(),
  remote: z.enum([
    'notRequested',
    'nativeUnavailable',
    'nativeAccepted',
    'nativeFailed',
    'siwcRevoked',
    'siwcUnconfirmed',
  ]),
});
export type AccountExit = z.infer<typeof accountExitSchema>;

export const accountQuotaSchema = z.object({
  status: z.enum(['unknown', 'supported', 'unsupported', 'error']),
  checkedAt: z.number().nullable().optional(),
  lastAttemptAt: z.number().optional(),
  stale: z.boolean(),
  blocked: z.boolean(),
  retryAt: z.number().nullable().optional(),
  errorCode: z.string().nullable().optional(),
  resetContext: z.string().nullable().optional(),
  credits: z
    .object({
      balance: z.string().nullable(),
      hasCredits: z.boolean().nullable(),
      unlimited: z.boolean(),
      checkedAt: z.number(),
    })
    .nullable()
    .optional(),
  resetCredits: z
    .object({
      availableCount: z.number(),
      checkedAt: z.number(),
      credits: z
        .array(
          z.object({
            id: z.string(),
            resetType: z.string().nullable(),
            status: z.string().nullable(),
            expiresAt: z.number().nullable(),
          }),
        )
        .nullable(),
    })
    .nullable()
    .optional(),
  windows: z.array(
    z.object({
      bucket: z.string(),
      window: z.string(),
      usedPercent: z.number().nullable(),
      durationMins: z.number().nullable(),
      resetsAt: z.number().nullable(),
      reached: z.boolean(),
      usage: z
        .object({
          from: z.number(),
          to: z.number(),
          requestCount: z.number(),
          usageKnownRequests: z.number(),
          totalTokens: z.number().nullable(),
        })
        .nullable()
        .optional(),
    }),
  ),
});

export const schedulingDecisionSchema = z.object({
  version: z.string(),
  mode: z.string(),
  candidateCount: z.number(),
  score: z.number().nullable(),
  components: z
    .object({
      load: z.number(),
      quota: z.number(),
      health: z.number(),
      latency: z.number(),
    })
    .nullable(),
  affinity: z.string(),
});

export const requestRecordSchema = z.object({
  endpoint: z.string().nullable(),
  clientTransport: z.enum(['ws', 'sse', 'http']).nullable(),
  upstreamTransport: z.enum(['ws', 'sse', 'http', 'native']).nullable(),
  directReason: z.string().min(1).nullable(),
  compactionTrigger: z.enum(['auto', 'manual']).nullable(),
  id: z.string(),
  startedAt: z.number(),
  kind: z.string(),
  action: z.string(),
  accountId: z.string().nullable(),
  accountName: z.string().nullable(),
  groupId: z.string().nullable(),
  groupName: z.string().nullable(),
  status: z.string(),
  durationMs: z.number().nullable(),
  waitMs: z.number().nullable(),
  errorCode: z.string().nullable(),
  serviceTier: z.string().nullable().optional(),
  responseServiceTier: z.string().nullable(),
  subagentKind: z.string().nullable().optional(),
  scheduling: schedulingDecisionSchema.nullable().optional(),
  parameterHandling: z
    .array(z.object({ path: z.string(), action: z.string(), reason: z.string() }))
    .optional(),
  streaming: z.boolean().nullable().optional(),
  reasoningEffort: z.string().nullable().optional(),
  userAgent: z.string().nullable().optional(),
  keyName: z.string().nullable().optional(),
  totalMs: z.number().nullable().optional(),
  firstResponseMs: z.number().nullable().optional(),
  keyId: z.string().nullable().optional(),
  model: z.string().nullable().optional(),
  originalModel: modelId.nullable(),
  originalReasoningEffort: z.string().nullable(),
  responseModel: z.string().nullable().optional(),
  inputTokens: z.number().nullable().optional(),
  outputTokens: z.number().nullable().optional(),
  reasoningOutputTokens: z.number().nullable(),
  cachedInputTokens: z.number().nullable().optional(),
  nativeExecution: z
    .object({
      thread: z.enum(['new', 'reused', 'rebuilt']),
      reason: z.string(),
      autoCompaction: z.boolean(),
      compactionUnfinished: z.literal(true).optional(),
      rebuild: z
        .object({
          historyItems: z.number().int().nonnegative(),
          injectedItems: z.number().int().nonnegative(),
          hasAudio: z.boolean(),
          hasImages: z.boolean(),
        })
        .optional(),
    })
    .nullable(),
  nativeThreadId: z.string().nullable().optional(),
  nativeTurnId: z.string().nullable().optional(),
  modelOutcome: z.string().nullable().optional(),
  failureStage: z.string().nullable().optional(),
  cleanupErrorCode: z.string().nullable().optional(),
  // Model submission to first effective output; excludes local queue/preparation.
  firstDeltaMs: z.number().nullable().optional(),
  deliveryStatus: z.string().nullable().optional(),
});

export const usageRankingSchema = z.object({
  id: z.string(),
  name: z.string().nullable(),
  requestCount: z.number(),
  failedRequests: z.number(),
  averageFirstResponseMs: z.number().nullable(),
  averageModelFirstResponseMs: z.number().nullable(),
  averageTotalMs: z.number().nullable(),
  cachedInputTokens: z.number().nullable(),
  cacheKnownInputTokens: z.number().nullable(),
  cacheKnownRequests: z.number(),
  cacheHitRate: z.number().nullable(),
  inputTokens: z.number().nullable(),
  outputTokens: z.number().nullable(),
  reasoningOutputTokens: z.number().nullable(),
  reasoningKnownRequests: z.number(),
  totalTokens: z.number().nullable(),
  usageKnownRequests: z.number(),
});

const accountMetricSchema = z.object({
  id: z.string().nullable(),
  requestCount: z.number(),
  succeeded: z.number(),
  failed: z.number(),
  successRate: z.number().min(0).max(1).nullable(),
  inputTokens: z.number().nullable(),
  outputTokens: z.number().nullable(),
  reasoningOutputTokens: z.number().nullable(),
  reasoningKnownRequests: z.number(),
  cachedInputTokens: z.number().nullable(),
  totalTokens: z.number().nullable(),
  usageKnownRequests: z.number(),
  lastUsedAt: z.number().nullable().optional(),
});
export const accountMetricsSchema = z.object({
  from: z.number(),
  to: z.number(),
  updatedAt: z.number(),
  accounts: z.array(accountMetricSchema),
  models: z.array(accountMetricSchema),
  recent24h: z
    .object({
      rateLimited: z.number().int().nonnegative(),
      successRate: z.number().min(0).max(1).nullable(),
      averageModelFirstResponseMs: z.number().nonnegative().nullable(),
    })
    .nullable(),
});
export type AccountMetrics = z.infer<typeof accountMetricsSchema>;

export const statisticsSchema = z.object({
  from: z.number(),
  to: z.number(),
  hours: z.number(),
  page: z.number(),
  pageSize: z.number(),
  summary: z.object({
    total: z.number(),
    succeeded: z.number(),
    failed: z.number(),
    rejected: z.number(),
    cancelled: z.number(),
    running: z.number(),
    queued: z.number(),
    timedOut: z.number(),
    queueFull: z.number(),
    averageWaitMs: z.number().nullable(),
    averageMs: z.number().nullable(),
    averageFirstResponseMs: z.number().nullable(),
    averageModelFirstResponseMs: z.number().nullable(),
    averageTotalMs: z.number().nullable(),
    inferenceRequests: z.number(),
    inferenceSucceeded: z.number(),
    inferenceFailed: z.number(),
    totalTokens: z.number().nullable(),
    inputTokens: z.number().nullable(),
    outputTokens: z.number().nullable(),
    reasoningOutputTokens: z.number().nullable(),
    reasoningKnownRequests: z.number(),
    usageKnownRequests: z.number(),
    cachedInputTokens: z.number().nullable(),
    cacheKnownInputTokens: z.number().nullable(),
    cacheKnownRequests: z.number(),
    cacheHitRate: z.number().nullable(),
  }),
  trend: z.array(
    z.object({
      startedAt: z.number(),
      count: z.number(),
      succeeded: z.number(),
      rejected: z.number(),
      inferenceRequests: z.number(),
      inputTokens: z.number().nullable(),
      outputTokens: z.number().nullable(),
      reasoningOutputTokens: z.number().nullable(),
      reasoningKnownRequests: z.number(),
      totalTokens: z.number().nullable(),
      usageKnownRequests: z.number(),
      cachedInputTokens: z.number().nullable(),
      cacheKnownInputTokens: z.number().nullable(),
      cacheKnownRequests: z.number(),
      cacheHitRate: z.number().nullable(),
    }),
  ),
  records: z.array(requestRecordSchema),
  accountUsage: z.array(usageRankingSchema),
  keyUsage: z.array(usageRankingSchema),
  modelUsage: z.array(usageRankingSchema),
});

export type AccountSubscriptionInfo = z.infer<typeof accountSubscriptionSchema>;
export type Account = z.infer<typeof accountSchema>;
export type AccountQuota = z.infer<typeof accountQuotaSchema>;
export type SchedulingDecision = z.infer<typeof schedulingDecisionSchema>;
export type RequestRecord = z.infer<typeof requestRecordSchema>;
export type UsageRanking = z.infer<typeof usageRankingSchema>;
export type Statistics = z.infer<typeof statisticsSchema>;
export const requestPageSchema = statisticsSchema
  .pick({ from: true, to: true, hours: true, page: true, pageSize: true, records: true })
  .extend({ summary: statisticsSchema.shape.summary.pick({ total: true }) });
export type RequestPage = z.infer<typeof requestPageSchema>;

const accountConcurrency = z.number().refine(validAccountConcurrency);
export const accountBackupSchema = z.object({
  format: z.literal('codex-relay-accounts'),
  version: z.literal(1),
  items: z.array(
    z
      .object({
        name: z.string(),
        note: z.string(),
        email: z.string().nullable(),
        autoName: z.boolean(),
        source: z.string(),
        groupIds: z.array(z.string()).min(1).max(64),
        groupNames: z.array(z.string()),
        maxConcurrency: accountConcurrency,
        requiresReconnect: z.boolean(),
        document: z.record(z.string(), z.unknown()).nullable(),
        upstream: z
          .object({
            baseUrl: z.string(),
            apiKey: z.string().min(1).max(8192),
            transport: z.enum(['http-sse', 'ws-first']),
          })
          .optional(),
      })
      .refine((item) => item.source !== 'api-key' || item.upstream !== undefined, {
        path: ['upstream'],
        message: 'API Key 备份必须包含上游配置',
      }),
  ),
});
export const accountBatchResultSchema = z.object({
  action: z.enum(['configure', 'delete', 'import']),
  status: z.enum(['completed', 'partial', 'conflict']),
  items: z.array(
    z.object({
      accountId: z.string().optional(),
      status: z.enum(['succeeded', 'failed', 'skipped']),
      code: z.string().optional(),
    }),
  ),
});
export type AccountBackup = z.infer<typeof accountBackupSchema>;
export type AccountBatchResult = z.infer<typeof accountBatchResultSchema>;
export const installationPathsSchema = z.object({
  appServerExecutable: z.string().min(1),
});
export const installationSchema = installationPathsSchema.extend({
  desktopExecutable: z.string().min(1).nullable(),
  archive: z.string().min(1).nullable(),
  manuallyConfigured: z.boolean(),
  nativeClientInfo: z
    .object({ name: z.string(), title: z.string(), version: z.string().min(1) })
    .nullable(),
  appServerVersion: z.string().nullable(),
  appServerSha256: z.string(),
});
export type InstallationPaths = z.infer<typeof installationPathsSchema>;
export type Installation = z.infer<typeof installationSchema>;
export const installationCheckedAtSchema = z.number().int().nonnegative().nullable();
export type InstallationCheckedAt = z.infer<typeof installationCheckedAtSchema>;
export const installationErrorSchema = z
  .object({ code: z.string(), message: z.string() })
  .nullable();
export type InstallationError = z.infer<typeof installationErrorSchema>;

export const managedCodexSchema = z.object({
  supported: z.boolean(),
  autoUpgrade: z.boolean(),
  platform: z.enum(['windows', 'macos', 'linux']),
  architecture: z.enum(['x64', 'arm64']).nullable(),
  activeVersion: z.string().nullable(),
  latestVersion: z.string().nullable(),
  downloadUrl: z.string().nullable(),
  checkedAt: z.number().nullable(),
  lastAttemptAt: z.number().nullable(),
  versions: z.array(
    z.object({
      version: z.string(),
      installedAt: z.number(),
      inUse: z.boolean(),
      needsRepair: z.boolean(),
    }),
  ),
  operation: z
    .object({
      id: z.string(),
      action: z.enum(['check', 'install', 'activate', 'repair', 'remove']),
      phase: z.enum([
        'checking',
        'downloading',
        'verifying',
        'extracting',
        'starting',
        'waiting',
        'activating',
        'removing',
        'completed',
        'failed',
        'cancelled',
      ]),
      downloadedBytes: z.number().nonnegative(),
      totalBytes: z.number().nonnegative().nullable(),
      startedAt: z.number(),
      finishedAt: z.number().nullable(),
      message: z.string(),
    })
    .nullable(),
  error: z.object({ code: z.string(), message: z.string() }).nullable(),
});
export type ManagedCodex = z.infer<typeof managedCodexSchema>;

// Each menu receives its own projection, plus the same service status fields.
const label = z.strictObject({ id: z.string(), name: z.string() });
const group = label.extend({ enabled: z.boolean(), ...modelLists });
const members = group.extend({ active: z.number(), queued: z.number(), memberCount: z.number() });
const status = z.strictObject({
  revision: z.number(),
  queued: z.number(),
  hasEnabledDegradedAccount: z.boolean(),
  storageHealthy: z.boolean(),
  draining: z.boolean(),
});
const capacity = status.extend({
  globalLimit: z.number(),
  globalLimitAuto: z.boolean(),
  manualGlobalLimit: z.number(),
  accountCapacity: z.number(),
  queueLimit: z.number(),
  queueTimeoutSeconds: z.number(),
  ...nativeAffinitySettingsSchema.shape,
  requestBodyLimitMiB: z.number().int().min(0).max(0xffffffff),
  active: z.number(),
  retentionDays: z.number(),
});
const base = z.strictObject({ version: z.string(), accountCount: z.number().int().nonnegative() });
const membership = { groupIds: accountMembershipSchema.shape.groupIds };
const probability = z.number().min(0).max(1);
const traceRevision = z.string().regex(/^[a-f0-9]{40}$/);
const traceEffort = z.enum(traceEffortLabels.map(([value]) => value)).nullable();
export const modelTraceSchema = z.object({
  revision: traceRevision,
  autoUpdate: z.boolean(),
  skipDegraded: z.boolean().default(false),
  builtin: z.boolean(),
  builtinHasTarget: z.boolean(),
  builtAt: z.number().int(),
  checkedAt: z.number().int().nullable(),
  availableRevision: traceRevision.nullable(),
  updating: z.enum(['check', 'update']).nullable(),
  updateError: z.string().nullable(),
  models: z.array(z.string()).nonempty(),
  schedule: z.object({
    enabled: z.boolean(),
    intervalHours: z.number().int().min(1).max(720),
    reasoningEffort: traceEffort,
    model: z.string(),
  }),
});
const traceReport = z.object({
  model: z.string(),
  reasoningEffort: z.enum(effortLabels.map(([value]) => value)).nullable(),
  checkedAt: z.number(),
  automatic: z.boolean(),
  revision: traceRevision,
  errorCode: z.string().nullable(),
  score: z
    .object({
      accepted: z.string().nullable(),
      probability,
      targetProbability: probability,
      unknownProbability: probability,
      valid: z.number().int().min(0).max(3),
    })
    .nullable(),
});
export const accountModelTraceSchema = z.object({
  running: z
    .object({
      model: z.string(),
      revision: traceRevision,
      reasoningEffort: traceEffort,
      automatic: z.boolean(),
      round: z.number().int().min(1).max(3),
    })
    .nullable(),
  report: z.object({ latest: traceReport, warnings: z.array(traceReport) }).nullable(),
});
export type AccountModelTrace = z.infer<typeof accountModelTraceSchema>;
const nativeHealthSchema = z.object({
  state: z.enum(['available', 'cooling', 'halfOpen']),
  consecutiveFailures: z.number().int().nonnegative(),
  retryAt: z.number().nullable(),
  reason: z.string().nullable(),
  sharedUpstream: z.boolean(),
  referenceScore: z.number().min(0).max(1).nullable(),
  blockedModels: z.array(z.object({ model: z.string(), retryAt: z.number() })),
  rateLimitFailures: z.number().int().nonnegative(),
  recoveryConcurrency: accountConcurrency.nullable(),
  lastVerifiedAt: z.number().nullable(),
});
export type NativeHealth = z.infer<typeof nativeHealthSchema>;
export const connectionOperationsSchema = capacity.extend({
  modelMappings: modelMappingsSchema,
  modelTrace: modelTraceSchema,
});
const bindingLookups = z
  .object({
    checked: z.number().int().nonnegative(),
    matched: z.number().int().nonnegative(),
  })
  .refine(({ checked, matched }) => matched <= checked);
export const consoleOverviewSchema = z.discriminatedUnion('view', [
  base.extend({
    view: z.literal('accounts'),
    accounts: z.array(accountSchema),
    installationReady: z.boolean(),
    automaticProxy: z.object({
      state: z.enum(['proxy', 'direct', 'error']),
      http: z.string().nullable(),
      https: z.string().nullable(),
    }),
    operations: capacity.extend({
      accountOrder: accountOrderSchema.shape.accountOrder,
      modelMappings: modelMappingsSchema,
      modelTrace: modelTraceSchema,
      groups: z.array(members),
      accounts: z.array(
        accountMembershipSchema.extend({
          health: nativeHealthSchema,
          modelTrace: accountModelTraceSchema,
          id: z.string(),
          name: z.string(),
          active: z.number(),
          queued: z.number(),
          enabled: z.boolean(),
          maxConcurrency: accountConcurrency,
        }),
      ),
    }),
  }),
  base.extend({
    view: z.literal('groups'),
    operations: status.extend({
      groups: z.array(members),
      accounts: z.array(
        label.extend({
          ...membership,
          enabled: z.boolean(),
          configured: z.boolean(),
          queued: z.number(),
          deleting: z.boolean(),
          active: z.number(),
          maxConcurrency: accountConcurrency,
        }),
      ),
    }),
  }),
  base.extend({
    view: z.literal('keys'),
    operations: status.extend({
      groups: z.array(group),
      modelMappings: modelMappingsSchema,
      accounts: z.array(
        z.strictObject({
          ...membership,
          enabled: z.boolean(),
          deleting: z.boolean(),
          model: z.string().nullable(),
          audioModels: z.array(z.string()).optional(),
        }),
      ),
    }),
  }),
  base.extend({ view: z.literal('queue'), operations: status.extend({ groups: z.array(label) }) }),
  base.extend({
    view: z.literal('history'),
    operations: capacity.extend({
      groups: z.array(label),
      accounts: z.array(label.extend(membership)),
      responseBindings: z
        .object({ persistent: z.literal(true), bodiesStored: z.literal(false) })
        .and(
          z.union([
            z.object({ error: z.string() }),
            z.object({
              count: z.number().int().nonnegative(),
              sessionCount: z.number().int().nonnegative(),
              historyCount: z.number().int().nonnegative(),
              lookups: z.object({
                encrypted: bindingLookups,
                itemId: bindingLookups,
                reference: bindingLookups,
              }),
              bytes: z.number().int().nonnegative(),
              maxBytes: z.number(),
              ttlSeconds: z.number(),
            }),
          ]),
        ),
    }),
  }),
  base.extend({
    view: z.literal('connection'),
    operations: connectionOperationsSchema,
  }),
  base.extend({ view: z.literal('guide'), operations: status }),
  base.extend({ view: z.literal('security'), operations: status }),
  base.extend({
    view: z.literal('diagnostics'),
    operations: status,
    clients: z.array(runtimeClientSchema),
    busy: z.boolean(),
    installation: installationSchema.nullable(),
    installationCheckedAt: installationCheckedAtSchema,
    installationError: installationErrorSchema,
    managedCodex: managedCodexSchema,
    desktop: z.object({ state: z.string() }),
    reports: z.record(z.string(), z.unknown()),
    jobs: z.array(z.object({ id: z.string(), kind: z.string(), state: z.string() })),
  }),
]);
export type ConsoleSnapshot = z.infer<typeof consoleOverviewSchema>;
