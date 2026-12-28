import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { z } from 'zod';
import {
  consoleOverviewSchema,
  connectionOperationsSchema,
  accountMetricsSchema,
  accountOrderSchema,
  clientKeySchema,
  copiedGroupKeySchema,
  groupKeysSchema,
  groupMembersUpdatedSchema,
  installationSchema,
  installationErrorSchema,
  installationCheckedAtSchema,
  runtimeClientSchema,
  managedCodexSchema,
  accessConfigSchema,
  transportConfigSchema,
  serviceLogSchema,
  debugSettingsSchema,
  nativeCapabilitiesSchema,
  nativeFeatureSchema,
  modelCatalogSchema,
  modelMappingsSchema,
  modelTraceSchema,
  accountModelTraceSchema,
  requestContentSchema,
  nativeAffinitySettingsSchema,
  accountMembershipSchema,
  accountSchema,
  accountExitSchema,
  accountQuotaSchema,
  statisticsSchema,
  requestPageSchema,
  accountBackupSchema,
  accountBatchResultSchema,
} from './admin.ts';

const cases = <T extends z.ZodType>(schema: T) =>
  z.array(z.object({ name: z.string(), value: schema })).nonempty();
const corpusSchema = z.object({
  accountMetrics: accountMetricsSchema,
  orderSaved: accountOrderSchema,
  consoleViews: z.array(consoleOverviewSchema).length(9),
  editedKey: clientKeySchema.omit({ secret: true }),
  copiedGroupKey: copiedGroupKeySchema,
  groupKeys: groupKeysSchema,
  groupMembersUpdated: groupMembersUpdatedSchema,
  connectionSaved: connectionOperationsSchema,
  connectionOnly: z.object({
    keys: z.tuple([]),
    baseUrl: z.string(),
    localBaseUrl: z.string(),
    lanBaseUrls: z.array(z.string()),
    networkEndpoints: z.array(z.unknown()),
    inferenceEnabled: z.boolean(),
  }),
  overviewInstallation: installationSchema.nullable(),
  installationError: installationErrorSchema,
  installationCheckedAt: installationCheckedAtSchema,
  runtimeClient: runtimeClientSchema,
  managedCodex: managedCodexSchema,
  modelCatalog: modelCatalogSchema,
  installations: cases(installationSchema),
  accessSettings: cases(accessConfigSchema),
  transportSettings: cases(transportConfigSchema),
  serviceLogs: cases(serviceLogSchema),
  debugSettings: cases(debugSettingsSchema),
  requestContents: cases(requestContentSchema),
  affinitySettings: cases(nativeAffinitySettingsSchema),
  operations: z.object({
    accountOrder: accountOrderSchema.shape.accountOrder,
    modelMappings: modelMappingsSchema,
    modelTrace: modelTraceSchema,
    accounts: z
      .array(
        accountMembershipSchema.extend({
          capabilities: nativeCapabilitiesSchema.nullable(),
          modelTrace: accountModelTraceSchema,
          features: z.array(nativeFeatureSchema),
          disabledFeatures: z.array(nativeFeatureSchema),
        }),
      )
      .nonempty(),
  }),
  accountBackup: accountBackupSchema,
  accountImport: accountBatchResultSchema,
  accountExits: cases(accountExitSchema),
  accounts: z.array(accountSchema).min(3),
  quotas: cases(accountQuotaSchema),
  statistics: cases(statisticsSchema),
  requestPage: requestPageSchema,
});

const path = process.argv[2];
assert.ok(path, 'Expected the Rust management-response corpus path');
const result = corpusSchema.safeParse(JSON.parse(readFileSync(path, 'utf8')));
if (!result.success) {
  for (const issue of result.error.issues) {
    console.error(issue.path.join('.') + ': ' + issue.message);
  }
  process.exit(1);
}
const corpus = result.data;
assert.deepEqual(corpus.orderSaved.accountOrder, corpus.operations.accountOrder);
assert.equal(corpus.installationError, null);
assert.ok(
  corpus.accounts.some((account) => account.source === 'siwc' && !account.credentialSource),
);
assert.equal(corpus.runtimeClient.appServerVersion, 'codex-cli 0.179.0-alpha.5.1');
assert.equal(corpus.runtimeClient.appServerSha256, 'runtime-fixture');
const desktop = corpus.installations.find((row) => row.name === 'automatic')?.value;
assert.equal(desktop?.nativeClientInfo?.version, '26.1209.22210');
assert.equal(desktop?.appServerVersion, 'codex-cli 0.177.1');
assert.equal(corpus.modelCatalog.models[0].tool_mode, 'code_mode_only');
assert.equal(corpus.modelCatalog.models[0].context_window, 123456);
assert.ok(
  corpus.operations.accounts.some(
    (account) =>
      account.features.includes('audioInput') &&
      account.capabilities?.models.some((model) => model.inputModalities?.includes('audio')),
  ),
);
assert.ok(
  corpus.operations.accounts.some((account) =>
    account.capabilities?.models.some((model) =>
      model.serviceTiers?.some((tier) => tier.id === 'ultrafast'),
    ),
  ),
);
assert.ok(
  corpus.operations.accounts.some((account) =>
    account.capabilities?.models.some((model) => model.serviceTiers === null),
  ),
);
assert.ok(corpus.accountBackup.items.some((item) => item.document?.tokens));
const apiBackup = corpus.accountBackup.items.find((item) => item.source === 'api-key');
assert.ok(apiBackup?.upstream);
assert.equal(apiBackup.upstream.baseUrl, 'http://127.0.0.1:9/v1');
assert.equal(apiBackup.upstream.transport, 'http-sse');
assert.equal(apiBackup.document, null);
assert.equal(apiBackup.upstream.apiKey, 'synthetic-contract-only');
assert.equal(apiBackup.requiresReconnect, false);
assert.ok(!JSON.stringify(corpus.accounts).includes('synthetic-contract-only'));
assert.ok(
  corpus.accountBackup.items.some((item) => item.requiresReconnect && item.document === null),
);
assert.equal(corpus.accountImport.items[0].code, 'DUPLICATE_ACCOUNT');
assert.ok(corpus.quotas.some((row) => row.value.checkedAt === null));
assert.ok(corpus.quotas.some((row) => row.value.blocked));
assert.ok(corpus.quotas.some((row) => row.value.resetCredits?.credits?.length));
assert.deepEqual(
  new Set(corpus.quotas.map((row) => row.value.status)),
  new Set(['unknown', 'supported', 'unsupported', 'error']),
);
assert.ok(corpus.statistics.some((row) => row.value.records.length === 0));
assert.ok(
  corpus.requestPage.records.some(
    (record) => record.originalModel === 'client-alias' && record.model === 'contract-model',
  ),
);
assert.ok(corpus.requestPage.records.some((record) => record.originalModel === null));
const nativeRow = corpus.requestPage.records.find(
  (record) => record.originalModel === 'client-alias',
);
assert.equal(nativeRow?.originalReasoningEffort, 'none');
assert.equal(nativeRow?.reasoningEffort, 'low');
assert.deepEqual(nativeRow?.nativeExecution, {
  thread: 'rebuilt',
  reason: 'history_shortened_after_compaction',
  autoCompaction: false,
  compactionUnfinished: true,
  rebuild: { historyItems: 24, injectedItems: 23, hasAudio: true, hasImages: false },
});
assert.equal(nativeRow?.scheduling, null);
assert.equal(nativeRow?.directReason, null);
assert.equal(nativeRow?.compactionTrigger, null);
const directRow = corpus.requestPage.records.find((record) => record.upstreamTransport === 'http');
assert.equal(directRow?.directReason, 'API Key 账户使用上游直连');
assert.equal(directRow?.compactionTrigger, 'auto');
assert.equal(directRow?.scheduling, null);
assert.ok(corpus.requestPage.records.some((record) => record.nativeExecution === null));
assert.deepEqual(
  new Set(
    corpus.statistics.flatMap((row) =>
      row.value.records.map((record) => record.responseServiceTier),
    ),
  ),
  new Set([null, 'default', 'priority']),
);
assert.ok(
  corpus.statistics.some((row) => row.value.records.some((record) => record.inputTokens === null)),
);
assert.ok(
  corpus.statistics.some((row) => row.value.records.some((record) => record.inputTokens === 0)),
);
console.log(
  'PASS: real Rust management responses match console account, quota and statistics contracts',
);
