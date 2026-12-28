import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import type { Page } from '@playwright/test';
import type {
  AccessConfig,
  TransportConfig,
  Account,
  AccountPolicy,
  ClientKey,
  ConsoleView,
  KeyOperations,
  ModelCatalog,
  NativeCapabilities,
  Overview,
  RequestRecord,
  Statistics,
  UsageRanking,
} from '../src/api';

const modelSucceeded = (r: RequestRecord) =>
  r.status === 'succeeded' && r.modelOutcome !== 'queued' && r.modelOutcome !== 'in_progress';

// Browser-only CI does not build or start the Rust service.
const manifest = readFileSync(new URL('../../crates/relay/Cargo.toml', import.meta.url), 'utf8');
const relayVersion = /^version\s*=\s*"([^"]+)"/m.exec(manifest)?.[1] ?? '';
if (!relayVersion) throw new Error('Missing Codex Relay package version');

export const responseBindings = () => ({
  count: 5,
  sessionCount: 2,
  historyCount: 3,
  bytes: 1048576,
  maxBytes: 1073741824,
  ttlSeconds: 15 * 86400,
  persistent: true as const,
  bodiesStored: false as const,
  lookups: {
    encrypted: { checked: 4, matched: 3 },
    itemId: { checked: 2, matched: 0 },
    reference: { checked: 0, matched: 0 },
  },
});

export const modelCatalog = (): ModelCatalog => ({
  models: ['test-model', 'second-model'].map((slug) => ({
    slug,
    display_name: slug,
    base_instructions: 'Example',
    context_window: 123456,
    supported_reasoning_levels: [{ effort: 'high', description: 'High' }],
    tool_mode: 'code_mode_only',
    experimental_supported_tools: ['clock'],
  })),
});

export const nativeCapabilities = (): NativeCapabilities => ({
  installation: 'fixture',
  provider: 'fixture',
  checkedAt: Date.now(),
  stale: false,
  models: [
    {
      id: 'test-model',
      model: 'test-model',
      inputModalities: ['text', 'image', 'audio'],
      supportedReasoningEfforts: [{ reasoningEffort: 'high', description: 'High' }],
      serviceTiers: [{ id: 'ultrafast', name: 'Ultrafast', description: 'Synthetic tier' }],
      defaultServiceTier: null,
    },
  ],
  webSearch: null,
  imageGeneration: null,
  errorCode: null,
});

export const groupId = '00000000-0000-0000-0000-000000000000';
export const nativeId = '10000000-0000-0000-0000-000000000001';
export const oauthId = '10000000-0000-0000-0000-000000000002';
const availableHealth = () => ({
  state: 'available' as const,
  retryAt: null,
  consecutiveFailures: 0,
  reason: null,
  referenceScore: 0.805,
  blockedModels: [],
  sharedUpstream: false,
  rateLimitFailures: 0,
  recoveryConcurrency: null,
  lastVerifiedAt: null,
});
export function overview(count = 3): Overview {
  const accounts: Account[] = Array.from({ length: count }, (_, i) => ({
    id: `10000000-0000-0000-0000-${String(i + 1).padStart(12, '0')}`,
    name: i === 0 ? '本机 Codex' : i === 1 ? '独立测试账户' : `生产账户 ${i + 1} / 长名称回归验证`,
    note: '',
    email: i === 0 ? null : `operator-${i}@example.test`,
    autoName: false,
    metadataRevision: 0,
    source: i === 0 ? 'native-config' : 'isolated',
    credentialSource: i === 0 ? null : 'managed',
    createdAt: Date.now(),
    state: 'stopped',
    pid: null,
    account:
      i === 0 ? null : { type: 'chatgpt', email: `operator-${i}@example.test`, planType: 'plus' },
  }));
  const policies: AccountPolicy[] = accounts.map((a) => ({
    modelTrace: { running: null, report: null },
    health: availableHealth(),
    id: a.id,
    name: a.name,
    groupIds: [groupId],
    enabled: true,
    maxConcurrency: 5,
    active: 0,
    queued: 0,
    route: {
      id: 'openai',
      model: 'test-model',
      baseUrl: 'https://model.example.test',
      auth: 'chatgpt',
    },
  }));
  return {
    implementation: 'rust',
    version: relayVersion,
    inferenceEnabled: !!count,
    busy: false,
    managedCodex: {
      supported: true,
      autoUpgrade: false,
      platform: 'windows',
      architecture: 'x64',
      activeVersion: null,
      latestVersion: null,
      downloadUrl: null,
      checkedAt: null,
      lastAttemptAt: null,
      versions: [],
      operation: null,
      error: null,
    },
    automaticProxy: { state: 'direct', http: null, https: null },
    installationError: null,
    installationCheckedAt: Date.now(),
    installation: {
      manuallyConfigured: false,
      desktopExecutable: 'C:\\Program Files\\Codex\\Codex.exe',
      archive: 'C:\\Program Files\\Codex\\resources\\app.asar',
      nativeClientInfo: { name: 'codex_desktop', title: 'Codex Desktop', version: '26.1209.22210' },
      appServerVersion: 'codex-cli 0.177.1',
      appServerExecutable: 'C:\\Program Files\\Codex\\resources\\codex.exe',
      appServerSha256: 'fixture',
    },
    desktop: { state: 'stopped' },
    accounts,
    jobs: [],
    reports: {},
    operations: {
      revision: 1,
      accountOrder: [],
      globalLimit: count * 5,
      globalLimitAuto: true,
      manualGlobalLimit: 5,
      accountCapacity: count * 5,
      active: 0,
      queued: 1,
      queueLimit: 64,
      queueTimeoutSeconds: 30,
      nativeAffinityTtlHours: 24,
      nativeAffinityWaitSeconds: 5,
      requestBodyLimitMiB: 128,
      modelMappings: [],
      modelTrace: {
        revision: 'a'.repeat(40),
        autoUpdate: true,
        skipDegraded: false,
        builtin: true,
        builtinHasTarget: true,
        builtAt: 1798008808000,
        checkedAt: null,
        availableRevision: null,
        updating: null,
        updateError: null,
        models: ['gpt-5.4', 'gpt-5.6-luna', 'gpt-6.3-astra'],
        schedule: {
          enabled: true,
          intervalHours: 24,
          model: 'gpt-6.3-astra',
          reasoningEffort: 'low',
        },
      },
      storageHealthy: true,
      get hasEnabledDegradedAccount() {
        return this.accounts.some((a) => a.enabled && a.route && a.modelTrace?.report?.warnings.length);
      },
      draining: false,
      retentionDays: 30,
      groups: [
        {
          id: groupId,
          name: '默认分组',
          enabled: true,
          models: [],
          deniedModels: [],
          active: 0,
          queued: 1,
          memberCount: count,
        },
        {
          id: '20000000-0000-0000-0000-000000000001',
          name: '开发测试',
          enabled: true,
          models: [],
          deniedModels: [],
          active: 0,
          queued: 0,
          memberCount: 0,
        },
      ],
      accounts: policies,
    },
  };
}

function usageRankings(
  records: RequestRecord[],
  dimension: 'account' | 'key' | 'model',
): UsageRanking[] {
  const rows = new Map<string, UsageRanking>();
  for (const record of [...records].sort((a, b) => a.startedAt - b.startedAt)) {
    if (dimension === 'model' && record.kind !== 'inference') continue;
    const id =
      dimension === 'model'
        ? (record.model ?? '')
        : dimension === 'account'
          ? record.accountId
          : record.keyId;
    if (id == null) continue;
    const name =
      dimension === 'model'
        ? record.model
        : dimension === 'account'
          ? record.accountName
          : record.keyName;
    const row = rows.get(id) ?? {
      id,
      name: null,
      requestCount: 0,
      inputTokens: null,
      outputTokens: null,
      reasoningOutputTokens: null,
      reasoningKnownRequests: 0,
      totalTokens: null,
      usageKnownRequests: 0,
      failedRequests: 0,
      averageFirstResponseMs: null,
      averageModelFirstResponseMs: null,
      averageTotalMs: null,
      cachedInputTokens: null,
      cacheKnownInputTokens: null,
      cacheKnownRequests: 0,
      cacheHitRate: null,
    };
    if (name != null) row.name = name;
    row.requestCount++;
    if (record.status === 'failed') row.failedRequests++;
    if (record.kind === 'inference' && record.reasoningOutputTokens != null) {
      row.reasoningOutputTokens = (row.reasoningOutputTokens ?? 0) + record.reasoningOutputTokens;
      row.reasoningKnownRequests++;
    }
    if (record.kind === 'inference' && record.cachedInputTokens != null) {
      row.cachedInputTokens = (row.cachedInputTokens ?? 0) + record.cachedInputTokens;
      if (record.inputTokens != null)
        row.cacheKnownInputTokens = (row.cacheKnownInputTokens ?? 0) + record.inputTokens;
      row.cacheKnownRequests++;
    }
    if (record.inputTokens != null) row.inputTokens = (row.inputTokens ?? 0) + record.inputTokens;
    if (record.outputTokens != null)
      row.outputTokens = (row.outputTokens ?? 0) + record.outputTokens;
    if (record.inputTokens != null && record.outputTokens != null) {
      row.totalTokens = (row.totalTokens ?? 0) + record.inputTokens + record.outputTokens;
      row.usageKnownRequests++;
    }
    rows.set(id, row);
  }
  return [...rows.values()]
    .map((row) => {
      const samples = records.filter(
        (record) =>
          record.kind === 'inference' &&
          (dimension === 'model'
            ? (record.model ?? '')
            : dimension === 'account'
              ? record.accountId
              : record.keyId) === row.id,
      );
      const first = samples
        .filter((record) => record.firstResponseMs != null)
        .map((record) => record.firstResponseMs!);
      const modelFirst = samples
        .filter((record) => record.firstDeltaMs != null)
        .map((record) => record.firstDeltaMs!);
      const total = samples
        .filter((record) => record.totalMs != null)
        .map((record) => record.totalMs!);
      row.averageFirstResponseMs = first.length
        ? first.reduce((sum, value) => sum + value, 0) / first.length
        : null;
      row.averageModelFirstResponseMs = modelFirst.length
        ? modelFirst.reduce((sum, value) => sum + value, 0) / modelFirst.length
        : null;
      row.averageTotalMs = total.length
        ? total.reduce((sum, value) => sum + value, 0) / total.length
        : null;
      row.cacheHitRate =
        row.cachedInputTokens != null && row.cacheKnownInputTokens
          ? row.cachedInputTokens / row.cacheKnownInputTokens
          : null;
      return row;
    })
    .sort((a, b) => (b.totalTokens ?? -1) - (a.totalTokens ?? -1) || a.id.localeCompare(b.id));
}

function statisticsSummary(records: RequestRecord[]): Statistics['summary'] {
  const models = records.filter((r) => r.kind === 'inference');
  const known = models.filter((r) => r.inputTokens != null && r.outputTokens != null);
  const cacheKnown = models.filter((r) => r.cachedInputTokens != null);
  const sum = (
    items: RequestRecord[],
    field: 'inputTokens' | 'outputTokens' | 'reasoningOutputTokens' | 'cachedInputTokens',
  ) =>
    items.some((r) => r[field] != null) ? items.reduce((n, r) => n + (r[field] ?? 0), 0) : null;
  const average = (values: (number | null | undefined)[]) => {
    const known = values.filter((v): v is number => v != null);
    return known.length ? known.reduce((n, v) => n + v, 0) / known.length : null;
  };
  const cachedInputTokens = sum(cacheKnown, 'cachedInputTokens'),
    cacheKnownInputTokens = sum(cacheKnown, 'inputTokens');
  const count = (status: string) => records.filter((r) => r.status === status).length;
  return {
    total: records.length,
    succeeded: count('succeeded'),
    failed: count('failed'),
    rejected: count('rejected'),
    cancelled: count('cancelled') + count('interrupted'),
    running: count('running'),
    queued: count('queued'),
    timedOut: count('timed_out'),
    queueFull: records.filter((r) => r.errorCode === 'QUEUE_FULL' || r.errorCode === 'RPC_QUEUE_FULL').length,
    averageWaitMs: average(records.map((r) => r.waitMs)),
    averageMs: average(
      records.filter((r) => ['succeeded', 'failed'].includes(r.status)).map((r) => r.durationMs),
    ),
    averageFirstResponseMs: average(models.map((r) => r.firstResponseMs)),
    averageModelFirstResponseMs: average(models.map((r) => r.firstDeltaMs)),
    averageTotalMs: average(models.map((r) => r.totalMs)),
    inferenceRequests: models.length,
    inferenceSucceeded: models.filter(modelSucceeded).length,
    inferenceFailed: models.filter((r) => r.status === 'failed').length,
    inputTokens: sum(models, 'inputTokens'),
    outputTokens: sum(models, 'outputTokens'),
    usageKnownRequests: known.length,
    totalTokens: known.length
      ? known.reduce((n, r) => n + r.inputTokens! + r.outputTokens!, 0)
      : null,
    reasoningOutputTokens: sum(models, 'reasoningOutputTokens'),
    reasoningKnownRequests: models.filter((r) => r.reasoningOutputTokens != null).length,
    cachedInputTokens,
    cacheKnownInputTokens,
    cacheKnownRequests: cacheKnown.length,
    cacheHitRate:
      cachedInputTokens != null && cacheKnownInputTokens
        ? cachedInputTokens / cacheKnownInputTokens
        : null,
  };
}

export function keyOperations(ops: Overview['operations']): KeyOperations {
  const { revision, queued, storageHealthy, draining } = ops;
  return {
    revision,
    queued,
    storageHealthy,
    hasEnabledDegradedAccount: ops.hasEnabledDegradedAccount,
    draining,
    modelMappings: ops.modelMappings,
    groups: ops.groups.map(({ id, name, enabled, models, deniedModels }) => ({
      id,
      name,
      enabled,
      models,
      deniedModels,
    })),
    accounts: ops.accounts.map(
      ({ groupIds, enabled, deleting, route, capabilities, disabledFeatures }) => ({
        groupIds,
        enabled,
        deleting: !!deleting,
        model: route?.model ?? null,
        audioModels:
          capabilities && !capabilities.stale && !disabledFeatures?.includes('audioInput')
            ? capabilities.models
                .filter((m) => m.inputModalities?.includes('audio'))
                .map((m) => m.id)
            : [],
      }),
    ),
  };
}

function menuSnapshot(data: Overview, view: ConsoleView, selected: string | null) {
  const base = { view, version: data.version, accountCount: data.accounts.length };
  const { groups, accounts, accountOrder, responseBindings, modelMappings, modelTrace, ...capacity } =
    data.operations;
  const { revision, queued, storageHealthy, draining, hasEnabledDegradedAccount } = capacity;
  const status = { revision, queued, storageHealthy, draining, hasEnabledDegradedAccount };
  const labels = groups.map(({ id, name }) => ({ id, name }));
  switch (view) {
    case 'accounts':
      return {
        ...base,
        accounts: data.accounts.filter((a) => !selected || selected === a.id),
        automaticProxy: data.automaticProxy,
        installationReady: !!data.installation,
        operations: {
          ...capacity,
          accountOrder,
          groups,
          accounts: accounts.filter((a) => !selected || selected === a.id),
          modelMappings,
          modelTrace,
        },
      };
    case 'groups':
      return {
        ...base,
        operations: {
          ...status,
          groups,
          accounts: accounts.map(
            ({ id, name, groupIds, enabled, route, maxConcurrency, active, queued, deleting }) => ({
              id,
              name,
              groupIds,
              enabled,
              configured: !!route,
              maxConcurrency,
              active,
              queued,
              deleting: !!deleting,
            }),
          ),
        },
      };
    case 'keys':
      return { ...base, operations: keyOperations(data.operations) };
    case 'history':
      return {
        ...base,
        operations: {
          ...capacity,
          groups: labels,
          accounts: accounts.map(({ id, name, groupIds }) => ({ id, name, groupIds })),
          responseBindings,
        },
      };
    case 'queue':
      return { ...base, operations: { ...status, groups: labels } };
    case 'connection':
      return { ...base, operations: { ...capacity, modelMappings, modelTrace } };
    case 'guide':
    case 'security':
      return { ...base, operations: status };
    case 'diagnostics': {
      const {
        desktop,
        installation,
        installationError,
        installationCheckedAt,
        managedCodex,
        busy,
        jobs,
        reports,
      } = data;
      return {
        ...base,
        operations: status,
        clients: data.accounts.flatMap((a) => a.clients ?? []),
        desktop,
        installation,
        installationError,
        installationCheckedAt,
        managedCodex,
        busy,
        jobs,
        reports,
      };
    }
  }
}

export async function mockConsole(
  page: Page,
  options: {
    count?: number;
    emptyRecords?: boolean;
    emptyKeys?: boolean;
    longNames?: boolean;
  } = {},
) {
  const logins = new Map<string, unknown>();
  const data = overview(options.count ?? 3);
  if (options.longNames) data.accounts[0].name = '超长账户名称'.repeat(8);
  const key: ClientKey = {
    id: '30000000-0000-0000-0000-000000000001',
    name: '开发客户端',
    prefix: 'cr_test_sec…ture',
    secret: 'cr_test_secret_only_for_fixture',
    groupId,
    groupIds: [groupId],
    models: [],
    deniedModels: [],
    state: 'active',
    createdAt: Date.now(),
    expiresAt: null,
    lastAuthenticatedAt: null,
    revision: 1,
    maxConcurrency: 0,
    fastMode: false,
  };
  const keys = options.emptyKeys ? [] : [key];
  const resetAutomation = new Map<
    string,
    { enabled: boolean; revision: number; pendingRequest: null }
  >();
  const records: RequestRecord[] = options.emptyRecords
    ? []
    : [
        {
          id: '40000000-0000-0000-0000-000000000001',
          startedAt: Date.now(),
          kind: 'inference',
          action: 'responses',
          accountId: nativeId,
          accountName: '本机 Codex',
          groupId,
          groupName: '默认分组',
          status: 'succeeded',
          durationMs: 1500,
          totalMs: 1500,
          waitMs: 50,
          errorCode: null,
          responseServiceTier: null,
          endpoint: '/v1/responses',
          clientTransport: 'sse',
          upstreamTransport: 'native',
          directReason: null,
          compactionTrigger: null,
          model: 'test-model',
          inputTokens: 100,
          outputTokens: 25,
          reasoningOutputTokens: null,
          cachedInputTokens: 50,
          firstResponseMs: 250,
          firstDeltaMs: 200,
          streaming: true,
          keyId: key.id,
          keyName: key.name,
          reasoningEffort: 'default',
          userAgent: 'fixture-sdk/1.0',
          originalModel: null,
          originalReasoningEffort: null,
          nativeExecution: null,
        },
      ];
  const access: AccessConfig = {
    passwordEnabled: false,
    allowPublicAccess: true,
    userAgentAllowlist: { regex: false, rules: [] },
  };
  const transport: TransportConfig = {
    coreVersion: '0.180.0-alpha.5.1', automaticUserAgent: null,
    accounts: [
      { id: 'f28c23ea-1415-4e13-981f-d93cab0bab01', name: '测试账户甲' },
      { id: 'f28c23ea-1415-4e13-981f-d93cab0bab02', name: '测试账户乙' },
    ],
    settings: { enabled: false, accountIds: [], revision: 0, mode: 'auto', userAgent: null },
  };
  const state = {
    transport,
    access,
    logs: {level:'INFO',baseLevel:'INFO',debugUntil:null,fileLogging:true,retentionDays:3,fileMiB:5,backups:1,revision:0} as import('../contracts/admin').ServiceLogSettings,
    debug: { enabled: false, revision: 0 },
    data,
    keys,
    records,
    queue: true,
    writes: [] as { path: string; body: any }[],
    offline: false,
    overviewCalls: 0,
    statisticsQueries: [] as URLSearchParams[],
    expired: false,
    conflict: false,
  };
  await page.route('**/api/**', async (route) => {
    const request = route.request(),
      url = new URL(request.url()),
      path = url.pathname.slice(4),
      method = request.method();
    const body = request.postDataJSON();
    const reply = (json: unknown, status = 200) => {
      data.operations.accountCapacity = data.operations.accounts.reduce(
        (sum, account) => sum + account.maxConcurrency,
        0,
      );
      data.operations.globalLimit = data.operations.globalLimitAuto
        ? data.operations.accountCapacity
        : data.operations.manualGlobalLimit;
      if (json === data && path === '/overview' && url.searchParams.has('view')) {
        json = menuSnapshot(
          data,
          url.searchParams.get('view') as ConsoleView,
          url.searchParams.get('accountId'),
        );
      }
      if (
        method === 'GET' &&
        status === 200 &&
        ['/overview', '/api-keys', '/statistics'].includes(path)
      ) {
        const etag = 'W/"' + createHash('sha256').update(JSON.stringify(json)).digest('hex') + '"';
        return request.headers()['if-none-match'] === etag
          ? route.fulfill({ status: 304, headers: { etag } })
          : route.fulfill({ json, status, headers: { etag } });
      }
      return route.fulfill({ json, status });
    };
    if (path === '/session')
      return reply({
        requiresToken: false,
        passwordEnabled: state.expired,
        allowPublicAccess: true,
        authenticated: !state.expired,
      });
    if (path === '/session/login') {
      state.expired = false;
      return reply({ ok: true });
    }
    if (state.expired)
      return reply(
        { error: { code: 'ADMIN_LOGIN_REQUIRED', message: '请重新登录管理后台。' } },
        401,
      );
    if (path === '/overview') {
      state.overviewCalls++;
      if (state.offline) return route.abort('failed');
      return reply(data);
    }
    if (path.endsWith('/quota'))
      return reply({ status: 'unknown', stale: true, blocked: false, windows: [] });
    if (path === '/accounts/metrics') {
      const from = Number(url.searchParams.get('from')),
        to = Number(url.searchParams.get('to')),
        id = url.searchParams.get('accountId');
      const inference = records.filter(
        (r) => r.kind === 'inference' && (!id || r.accountId === id),
      );
      const list = inference.filter((r) => r.startedAt >= from && r.startedAt <= to);
      const aggregate = (items: RequestRecord[], id: string | null) => {
        const succeeded = items.filter(modelSucceeded).length,
          failed = items.filter((r) => r.status === 'failed').length;
        const sum = (
          key: 'inputTokens' | 'outputTokens' | 'reasoningOutputTokens' | 'cachedInputTokens',
        ) =>
          items.some((r) => r[key] != null) ? items.reduce((n, r) => n + (r[key] ?? 0), 0) : null;
        const known = items.filter((r) => r.inputTokens != null && r.outputTokens != null);
        return {
          id,
          requestCount: items.length,
          succeeded,
          failed,
          successRate: succeeded + failed ? succeeded / (succeeded + failed) : null,
          inputTokens: sum('inputTokens'),
          outputTokens: sum('outputTokens'),
          reasoningOutputTokens: sum('reasoningOutputTokens'),
          reasoningKnownRequests: items.filter((r) => r.reasoningOutputTokens != null).length,
          cachedInputTokens: sum('cachedInputTokens'),
          totalTokens: known.length
            ? known.reduce((n, r) => n + r.inputTokens! + r.outputTokens!, 0)
            : null,
          usageKnownRequests: known.length,
        };
      };
      const accounts = [...new Set(inference.map((r) => r.accountId))].map((id) => ({
        ...aggregate(
          list.filter((r) => r.accountId === id),
          id,
        ),
        lastUsedAt: Math.max(
          ...inference.filter((r) => r.accountId === id).map((r) => r.startedAt),
        ),
      }));
      const models = id
        ? [...new Set(list.map((r) => r.model ?? null))].map((id) =>
            aggregate(
              list.filter((r) => (r.model ?? null) === id),
              id,
            ),
          )
        : [];
      const now = Date.now();
      const recent = inference.filter((r) => r.startedAt > now - 86_400_000 && r.startedAt <= now);
      const deltas = recent.flatMap((r) => (r.firstDeltaMs == null ? [] : [r.firstDeltaMs]));
      const recent24h = id
        ? {
            rateLimited: recent.filter((r) => r.errorCode === 'UPSTREAM_RATE_LIMITED').length,
            successRate: aggregate(recent, id).successRate,
            averageModelFirstResponseMs: deltas.length
              ? deltas.reduce((sum, n) => sum + n, 0) / deltas.length
              : null,
          }
        : null;
      return reply({ from, to, updatedAt: now, accounts, models, recent24h });
    }
    if (method !== 'GET') state.writes.push({ path, body });
    if (path.endsWith('/quota/refresh'))
      return reply(
        data.operations.accounts.find((account) => account.id === path.split('/')[2])?.quota ?? {
          status: 'unknown',
          stale: true,
          blocked: false,
          windows: [],
        },
      );
    if (path.endsWith('/quota/reset/automation')) {
      const current = resetAutomation.get(path) ?? {
        enabled: false,
        revision: 1,
        pendingRequest: null,
      };
      if (method === 'POST') {
        current.enabled = body.enabled;
        current.revision++;
      }
      resetAutomation.set(path, current);
      return reply(current);
    }
    if (path === '/model-catalog' && method === 'GET') return reply(modelCatalog());
    if (path === '/api-keys' && method === 'GET')
      return reply({
        keys: url.searchParams.get('connectionOnly') === 'true' ? [] : keys,
        baseUrl: 'http://127.0.0.1:4317/v1',
        localBaseUrl: 'http://127.0.0.1:4317/v1',
        networkEndpoints: [],
        inferenceEnabled: !!data.accounts.length,
      });
    if (path === '/api-keys' && method === 'POST') {
      if ('groupId' in body || !Array.isArray(body.groupIds)) return reply({}, 422);
      const groupIds = body.groupIds;
      const created = { ...key, ...body, groupIds, groupId: groupIds[0], id: crypto.randomUUID() };
      keys.unshift(created);
      return reply({ key: created, secret: created.secret }, 201);
    }
    if (path.startsWith('/api-keys/')) {
      const item = keys.find((item) => path.endsWith(item.id));
      if (!item) return reply({}, 404);
      if (body.revision !== item.revision)
        return reply(
          { error: { code: 'CONFIG_CONFLICT', message: '密钥设置已变化，请重新打开编辑窗口。' } },
          409,
        );
      if (method === 'DELETE') {
        keys.splice(keys.indexOf(item), 1);
        return reply({ deleted: true });
      }
      if ('groupId' in body || ('groupIds' in body && !Array.isArray(body.groupIds)))
        return reply({}, 422);
      Object.assign(item, body, { revision: item.revision + 1 });
      if (body.groupIds) item.groupId = body.groupIds[0];
      return reply({ ...item, secret: undefined });
    }
    if (path === '/statistics') {
      state.statisticsQueries.push(url.searchParams);
      const from = Number(url.searchParams.get('from') ?? Date.now() - 86400000),
        to = Number(url.searchParams.get('to') ?? Date.now());
      const list = records.filter(
        (record) =>
          record.startedAt >= from &&
          record.startedAt <= to &&
          (['keyName', 'accountName', 'groupName'] as const).every(
            (field) =>
              !url.searchParams.get(field) || record[field]?.includes(url.searchParams.get(field)!),
          ) &&
          (
            ['groupId', 'accountId', 'kind', 'status', 'keyId', 'model', 'errorCode'] as const
          ).every(
            (field) =>
              !url.searchParams.get(field) || record[field] === url.searchParams.get(field),
          ),
      );
      const pageSize = Number(url.searchParams.get('pageSize') ?? 20);
      const pageNumber = Math.min(
        Number(url.searchParams.get('page') ?? 1),
        Math.max(1, Math.ceil(list.length / pageSize)),
      );
      if (url.searchParams.get('recordsOnly') === 'true') {
        return reply({
          from,
          to,
          hours: Math.ceil((to - from + 1) / 3600000),
          page: pageNumber,
          pageSize,
          summary: { total: list.length },
          records: list.slice((pageNumber - 1) * pageSize, pageNumber * pageSize),
        });
      }
      const summary = statisticsSummary(list);
      const bucketMs = Math.ceil((to - from + 1) / 24);
      const trend = Array.from({ length: 24 }, (_, i) => {
        const items = list.filter(
          (r) => Math.min(23, Math.floor((r.startedAt - from) / bucketMs)) === i,
        );
        const bucket = statisticsSummary(items);
        return {
          startedAt: Math.min(to, from + bucketMs * i),
          count: items.length,
          succeeded: bucket.succeeded,
          rejected: bucket.rejected,
          inferenceRequests: bucket.inferenceRequests,
          inputTokens: bucket.inputTokens,
          outputTokens: bucket.outputTokens,
          totalTokens: bucket.totalTokens,
          usageKnownRequests: bucket.usageKnownRequests,
          reasoningOutputTokens: bucket.reasoningOutputTokens,
          reasoningKnownRequests: bucket.reasoningKnownRequests,
          cachedInputTokens: bucket.cachedInputTokens,
          cacheKnownInputTokens: bucket.cacheKnownInputTokens,
          cacheKnownRequests: bucket.cacheKnownRequests,
          cacheHitRate: bucket.cacheHitRate,
        };
      });
      return reply({
        from,
        to,
        hours: (to - from + 1) / 3600000,
        page: pageNumber,
        pageSize,
        summary,
        trend,
        records:
          url.searchParams.get('summaryOnly') === 'true'
            ? []
            : list.slice((pageNumber - 1) * pageSize, pageNumber * pageSize),
        accountUsage: usageRankings(list, 'account'),
        keyUsage: usageRankings(list, 'key'),
        modelUsage: usageRankings(list, 'model'),
      });
    }
    if (path === '/queue')
      return reply({
        page: 1,
        pageSize: 50,
        total: state.queue ? 1 : 0,
        totalQueued: state.queue ? 1 : 0,
        records: state.queue
          ? [
              {
                id: 'queue-fixture',
                position: 1,
                startedAt: Date.now(),
                kind: 'inference',
                action: 'responses',
                accountId: null,
                accountName: null,
                groupId,
                groupName: '默认分组',
                waitMs: 1000,
                remainingMs: 29000,
              },
            ]
          : [],
      });
    if (path === '/accounts/order' && method === 'POST') {
      if (body.revision !== data.operations.revision)
        return reply({ error: { code: 'CONFIG_CONFLICT', message: '账户配置已更新，请核对最新顺序后重试。' } }, 409);
      data.operations.accountOrder = body.accountIds;
      return reply({ revision: ++data.operations.revision, accountOrder: body.accountIds });
    }
    if (path.startsWith('/accounts/') && path.includes('/model-trace')) {
      const policy = data.operations.accounts.find((a) => a.id === path.split('/')[2])!;
      policy.modelTrace!.running = path.endsWith('/cancel')
        ? null
        : {
            automatic: false,
            model: body.model,
            reasoningEffort: data.operations.modelTrace.schedule.reasoningEffort,
            revision: data.operations.modelTrace.revision,
            round: 1,
          };
      return reply({ state: policy.modelTrace!.running ? 'running' : 'stopping' }, 202);
    }
    if (path.endsWith('/cancel')) {
      state.queue = false;
      data.operations.queued = 0;
      return reply({ ok: true });
    }
    if (path === '/local-connection/inspect')
      return reply({
        id: 'inspection-fixture',
        provider: 'openai',
        auth: 'chatgpt',
        model: 'test-model',
        endpoint: null,
      });
    if (path === '/local-connection/connect') {
      const account: Account = {
        id: body.requestId,
        name: body.note || (body.autoName ? '未命名账户' : body.name),
        note: body.note ?? '',
        email: null,
        autoName: body.autoName ?? false,
        metadataRevision: 0,
        source: 'native-config',
        createdAt: Date.now(),
        state: 'stopped',
        pid: null,
        account: null,
      };
      data.accounts.push(account);
      data.operations.accounts.push({
        ...data.operations.accounts[0],
        id: account.id,
        name: account.name,
        groupIds: [body.groupId],
      });
      return reply({ status: 'enabled', account });
    }
    if (path === '/accounts' && method === 'POST') {
      const account: Account = {
        id: crypto.randomUUID(),
        name: body.note || (body.autoName ? '未命名账户' : body.name),
        note: body.note ?? '',
        email: null,
        autoName: body.autoName ?? false,
        metadataRevision: 0,
        source: body.source === 'siwc' ? 'siwc' : body.source === 'api-key' ? 'api-key' : 'isolated',
        ...(body.source === 'api-key'
          ? {
              credentialSource: 'api-key',
              upstream: {
                baseUrl: body.upstream.baseUrl,
                transport: body.upstream.transport,
                hasApiKey: true,
              },
            }
          : {}),
        createdAt: Date.now(),
        state: 'stopped',
        pid: null,
        account: null,
      };
      data.accounts.push(account);
      data.operations.accounts.push({
        health: availableHealth(),
        id: account.id,
        name: account.name,
        groupIds: [groupId],
        enabled: body.source !== 'api-key',
        maxConcurrency: 5,
        active: 0,
        queued: 0,
      });
      return reply(account, 201);
    }
    if (path.startsWith('/accounts/')) {
      const id = path.split('/')[2],
        account = data.accounts.find((a) => a.id === id),
        policy = data.operations.accounts.find((a) => a.id === id);
      if (!account || !policy) return reply({}, 404);
      if (path.endsWith('/metadata')) {
        if (state.conflict || body.metadataRevision !== account.metadataRevision) {
          state.conflict = false;
          return reply(
            { error: { code: 'CONFIG_CONFLICT', message: '账户备注已更新，请刷新后重试。' } },
            409,
          );
        }
        const note = body.note.trim() || account.email?.split('@')[0] || '';
        const fallback =
          account.source === 'native-config'
            ? '本机 Codex'
            : account.source === 'api-key'
              ? 'API Key 账户'
              : '未命名账户';
        Object.assign(account, {
          name: note || fallback,
          note,
          autoName: !body.note.trim(),
          metadataRevision: account.metadataRevision + 1,
        });
        policy.name = account.name;
        return reply(account);
      }
      if (path.endsWith('/upstream')) {
        account.credentialSource = 'api-key';
        account.upstream = { baseUrl: body.baseUrl, transport: body.transport, hasApiKey: true };
        data.operations.revision++;
        return reply(account.upstream);
      }
      if (path.endsWith('/features/verify'))
        return reply({ verified: true, enabled: !policy.disabledFeatures?.includes(body.feature) });
      if (path.endsWith('/features')) policy.disabledFeatures = body.disabledFeatures;
      if (path.endsWith('/activation')) {
        policy.enabled = body.enabled;
        if (body.enabled && !policy.route)
          policy.route = {
            id: 'openai',
            model: 'test-model',
            baseUrl: 'https://model.example.test',
          };
        if (!body.enabled && !policy.active) {
          account.pid = null;
          account.state = 'stopped';
        }
      }
      if (path.endsWith('/start') || path.endsWith('/restart')) {
        account.pid = 12345;
        account.state = 'ready';
      }
      if (path.endsWith('/stop')) {
        account.pid = null;
        account.state = 'stopped';
        policy.active = 0;
      }
      if (path.endsWith('/route')) {
        policy.route = body.enabled
          ? { id: 'openai', model: 'test-model', baseUrl: 'https://model.example.test' }
          : undefined;
      }
      if (path.endsWith('/policy')) {
        Object.assign(policy, body);
        for (const group of data.operations.groups)
          group.memberCount = data.operations.accounts.filter((account) =>
            account.groupIds.includes(group.id),
          ).length;
      }
      if (path.endsWith('/proxy') && state.conflict) {
        state.conflict = false;
        return reply(
          { error: { code: 'CONFIG_CONFLICT', message: '配置已更新，请刷新后重试。' } },
          409,
        );
      }
      if (path.endsWith('/proxy')) {
        policy.proxy = body.config;
        policy.proxyStatus = { state: policy.active ? 'switching' : 'applied' };
      }
      if (path.endsWith('/logout') || (path.endsWith('/credentials') && method === 'DELETE')) {
        if (body.revision !== data.operations.revision)
          return reply(
            { error: { code: 'CONFIG_CONFLICT', message: '配置已更新，请刷新后重试。' } },
            409,
          );
        if (
          path.endsWith('/logout') &&
          !['managed', 'native-login', 'siwc'].includes(account.credentialSource ?? '')
        )
          return reply(
            { error: { code: 'INVALID_INPUT', message: '此账户不支持远程登出。' } },
            400,
          );
        const remote =
          method === 'DELETE'
            ? 'notRequested'
            : account.source === 'siwc'
              ? 'siwcRevoked'
              : 'nativeAccepted';
        logins.delete(id);
        account.credentialSource = null;
        account.account = null;
        account.planType = null;
        account.subscription = null;
        account.pid = null;
        account.state = 'stopped';
        if (account.upstream) account.upstream.hasApiKey = false;
        policy.route = undefined;
        data.operations.revision++;
        return reply({
          ok: true,
          recorded: true,
          warning: null,
          remote,
        } satisfies import('../contracts/admin').AccountExit);
      }
      if (path.endsWith('/credentials')) account.credentialSource = 'managed';
      if (path.endsWith('/login')) {
        if (method !== 'GET')
          logins.set(id, {
            type: body.kind,
            loginId: 'login-fixture',
            status: 'waiting',
            startedAt: Date.now(),
            expiresAt: Date.now() + 600000,
            manualCallbackAvailable: body.kind === 'chatgpt',
            ...(body.kind === 'chatgpt' || body.kind === 'siwc'
              ? { authUrl: 'https://auth.example.test' }
              : { verificationUrl: 'https://auth.example.test/device', userCode: 'TEST-1234' }),
          });
        return reply(logins.get(id) ?? null);
      }
      data.operations.revision++;
      return reply(data.operations);
    }
    if (path.startsWith('/groups/') && path.endsWith('/copy')) {
      const [, , group, , id] = path.split('/');
      const key = keys.find(
        (k) =>
          k.id === id &&
          k.groupIds.includes(group) &&
          k.state !== 'revoked' &&
          k.revision === body.revision,
      );
      return key
        ? reply({ secret: key.secret })
        : reply({ error: { code: 'CONFIG_CONFLICT', message: '密钥已变化' } }, 409);
    }
    if (path.startsWith('/groups/') && path.endsWith('/keys')) {
      return reply({
        keys: keys
          .filter((k) => k.groupIds.includes(path.split('/')[2]) && k.state !== 'revoked')
          .map(({ secret, ...summary }) => summary),
      });
    }
    if (path === '/groups' || path.startsWith('/groups/')) {
      if (state.conflict) {
        state.conflict = false;
        return reply(
          { error: { code: 'CONFIG_CONFLICT', message: '配置已更新，请重新打开编辑后重试。' } },
          409,
        );
      }
      const id = path.split('/')[2];
      if (path === '/groups') {
        const created = {
          id: crypto.randomUUID(),
          name: body.name,
          enabled: body.enabled,
          models: body.models ?? [],
          deniedModels: body.deniedModels ?? [],
          active: 0,
          queued: 0,
          memberCount: 0,
        };
        data.operations.groups.push(created);
        data.operations.revision++;
        return reply({ id: created.id }, 201);
      }
      if (path.endsWith('/members')) {
        if (body.revision !== data.operations.revision)
          return reply({ error: { code: 'CONFIG_CONFLICT', message: '配置已更新' } }, 409);
        for (const account of data.operations.accounts) {
          if (body.add.includes(account.id)) account.groupIds.push(id);
          if (body.remove.includes(account.id))
            account.groupIds = account.groupIds.filter((value) => value !== id);
        }
        for (const group of data.operations.groups)
          group.memberCount = data.operations.accounts.filter((account) =>
            account.groupIds.includes(group.id),
          ).length;
        data.operations.revision++;
        return reply({ ok: true });
      }
      if (method === 'DELETE')
        data.operations.groups = data.operations.groups.filter((g) => g.id !== id);
      else {
        const group = data.operations.groups.find((g) => path.endsWith(g.id));
        if (group)
          Object.assign(group, {
            name: body.name,
            enabled: body.enabled,
            models: body.models ?? group.models,
            deniedModels: body.deniedModels ?? group.deniedModels,
          });
      }
      data.operations.revision++;
      return reply(data.operations);
    }
    if (path === '/settings/transport') {
      if (method === 'POST') {
        if (body.revision !== transport.settings.revision)
          return reply({ error: { message: '上游传输设置已变化，请重新加载。' } }, 409);
        transport.settings = { ...body, revision: transport.settings.revision + 1 };
      }
      return reply(transport);
    }
    if(path==='/settings/service-log/clear')return reply({cleared:true});
    if(path==='/settings/service-log'){
      if(method==='POST'){
        const debug=body.settings.level==='DEBUG';
        Object.assign(state.logs,body.settings,{baseLevel:debug?state.logs.baseLevel:body.settings.level,debugUntil:debug?Date.now()+1800000:null,revision:state.logs.revision+1});
      }
      return reply(state.logs);
    }
    if (path === '/settings/debug') {
      if (method === 'POST') {
        if (body.revision !== state.debug.revision)
          return reply({ error: { message: '调试设置已变化' } }, 409);
        state.debug = { enabled: body.enabled, revision: state.debug.revision + 1 };
      }
      return reply(state.debug);
    }
    if (/^\/requests\/[^/]+\/content$/.test(path))
      return reply({ id: path.split('/')[2], request: null, response: null });
    if (path === '/settings/access') {
      if (method === 'POST') {
        access.passwordEnabled = body.passwordEnabled;
        access.allowPublicAccess = body.allowPublicAccess;
        if (body.userAgentAllowlist) access.userAgentAllowlist = body.userAgentAllowlist;
      }
      return reply(access);
    }
    if (path === '/settings/connection') {
      const ops = data.operations;
      if (state.conflict || body.revision !== ops.revision) {
        state.conflict = false;
        return reply(
          { error: { code: 'CONFIG_CONFLICT', message: '配置已更新，请刷新后重试。' } },
          409,
        );
      }
      const { revision, globalLimit, schedule, autoUpdate, skipDegraded, ...changes } = body;
      Object.assign(ops, changes);
      if (globalLimit !== undefined) ops.manualGlobalLimit = globalLimit;
      if (schedule)
        Object.assign(ops.modelTrace, {
          schedule,
          autoUpdate,
          ...(skipDegraded === undefined ? {} : { skipDegraded }),
        });
      else if (skipDegraded !== undefined) ops.modelTrace.skipDegraded = skipDegraded;
      ops.globalLimit = ops.globalLimitAuto ? ops.accountCapacity : ops.manualGlobalLimit;
      ops.revision = revision + 1;
      return reply(menuSnapshot(data, 'connection', null).operations);
    }
    if (path === '/settings/model-trace/update') {
      const trace = data.operations.modelTrace;
      if (body.action === 'restore') {
        Object.assign(trace, {
          builtin: true,
          revision: 'a'.repeat(40),
          autoUpdate: false,
          checkedAt: null,
          availableRevision: null,
          updateError: null,
        });
        data.operations.revision++;
        return reply({ state: 'restored' });
      }
      Object.assign(trace, {
        checkedAt: Date.now(),
        updateError: null,
        availableRevision: body.action === 'check' ? 'b'.repeat(40) : null,
      });
      if (body.action === 'update')
        Object.assign(trace, { builtin: false, revision: 'b'.repeat(40) });
      return reply({ state: 'running' }, 202);
    }
    if (path.startsWith('/settings/')) {
      data.operations.revision++;
      return reply(data.operations);
    }
    if (path === '/service/restart') return reply({ state: 'restarting' }, 202);
    if (path === '/jobs' || path.startsWith('/desktop/') || path === '/service/stop')
      return reply({ ok: true });
    return reply(
      { error: { code: 'FIXTURE_UNKNOWN', message: `Unmocked endpoint ${method} ${path}` } },
      404,
    );
  });
  return state;
}
