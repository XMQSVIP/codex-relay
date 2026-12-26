import type {
  AccessConfig,
  ClientKey,
  ConsoleSnapshot,
  NativeCapabilities,
  NativeFeature,
  NativeAffinitySettings,
  AccountMembership,
  AccountSubscriptionInfo,
  Account,
  AccountQuota,
  SchedulingDecision,
  RequestRecord,
  RequestPage,
  UsageRanking,
  Statistics,
  Installation,
  InstallationError,
  InstallationCheckedAt,
  ManagedCodex,
} from '../contracts/admin';
export type {
  ServiceLogSettings,
  TransportConfig,
  TestChatAttachment,
  AccountBackup,
  AccountBatchResult,
  GroupKeys,
  ModelCatalog,
} from '../contracts/admin';
export type { CopiedGroupKey } from '../contracts/admin';
export type { Installation, InstallationPaths } from '../contracts/admin';
export type { ManagedCodex } from '../contracts/admin';
export type {
  AccessConfig,
  ClientKey,
  NativeCapabilities,
  AccountSubscriptionInfo,
  Account,
  AccountQuota,
  SchedulingDecision,
  RequestRecord,
  RequestPage,
  UsageRanking,
  Statistics,
};

export type AccountMetadata = Pick<Account, 'name' | 'note' | 'autoName' | 'metadataRevision'>;

export interface Check {
  id: string;
  state: string;
  detail: string;
}
export interface Report {
  purpose?: string;
  checks?: Check[];
  provider?: { id: string; model: string; baseUrl: string; auth: string };
  checkedAt?: number;
  sharedDesktopVerified?: boolean;
  installation?: Installation | null;
  desktops?: { pid: number; name: string; executable: string | null }[];
  native?: { ownerPid: number; verified: boolean } | null;
}
export interface Job {
  id: string;
  kind: string;
  state: string;
  createdAt: number;
  report: Report | null;
  error: { code: string; message: string } | null;
}
export interface Overview {
  automaticProxy: {
    state: 'proxy' | 'direct' | 'error';
    http: string | null;
    https: string | null;
  };
  implementation: string;
  version: string;
  inferenceEnabled: boolean;
  busy: boolean;
  installation: Installation | null;
  installationError: InstallationError;
  installationCheckedAt: InstallationCheckedAt;
  managedCodex: ManagedCodex;
  desktop: {
    inferenceEnabled?: boolean;
    provider?: { model: string; id: string; baseUrl: string };
    routeError?: { code: string; message: string };
    state: string;
    managed?: boolean;
    error?: { code: string; message: string };
    backendPid?: number;
    desktopPid?: number;
    lanVerification?: string;
  };
  accounts: Account[];
  jobs: Job[];
  reports: Record<string, Report>;
  operations: Operations;
}
export type ConsoleView = ConsoleSnapshot['view'];
type Snapshot<V extends ConsoleView> = Extract<ConsoleSnapshot, { view: V }>;
export type AccountOverview = Omit<Snapshot<'accounts'>, 'operations'> & { operations: Operations };
export type DiagnosticOverview = Omit<Snapshot<'diagnostics'>, 'desktop' | 'jobs' | 'reports'> &
  Pick<Overview, 'desktop' | 'jobs' | 'reports'>;
export type SettingsOverview = DiagnosticOverview | Snapshot<'connection' | 'security'>;
export type ConsoleOverview =
  AccountOverview | SettingsOverview | Snapshot<'queue' | 'history' | 'groups' | 'keys' | 'guide'>;
export type KeyOperations = Snapshot<'keys'>['operations'];
export type GroupOperations = Snapshot<'groups'>['operations'];
export type QueueOperations = Snapshot<'queue'>['operations'];
export type ConnectionOperations = Snapshot<'connection'>['operations'];
export type ConnectionEdits = Partial<
  Pick<
    ConnectionOperations,
    | 'globalLimitAuto'
    | 'globalLimit'
    | 'queueLimit'
    | 'queueTimeoutSeconds'
    | 'nativeAffinityTtlHours'
    | 'nativeAffinityWaitSeconds'
    | 'requestBodyLimitMiB'
    | 'retentionDays'
    | 'modelMappings'
  > &
    Pick<ConnectionOperations['modelTrace'], 'schedule' | 'autoUpdate' | 'skipDegraded'>
>;
export type HistoryOperations = Snapshot<'history'>['operations'];

export type Group = GroupOperations['groups'][number];
export type { NativeFeature };
export type NativeHealth = import('../contracts/admin').NativeHealth;
export interface AccountLocation {
  enabled: boolean;
  source: 'proxy' | 'custom';
  custom: { timezone: string; country: string; region: string; city: string };
}
export interface LocationStatus {
  state: 'disabled' | 'pending' | 'detecting' | 'applied' | 'cached' | 'failed';
  effective?: AccountLocation['custom'] | null;
  detectedAt?: number | null;
  error?: string | null;
}
export interface AccountPolicy extends AccountMembership {
  location?: AccountLocation;
  locationStatus?: LocationStatus;
  proxy?: AccountProxy;
  proxyStatus?: ProxyStatus;
  quota?: AccountQuota;
  features?: NativeFeature[];
  disabledFeatures?: NativeFeature[];
  capabilities?: NativeCapabilities | null;
  health?: NativeHealth;
  modelTrace?: import('../contracts/admin').AccountModelTrace;
  deleting?: boolean;
  id: string;
  name: string;
  enabled: boolean;
  maxConcurrency: number;
  active: number;
  queued: number;
  route?: { id: string; model: string; baseUrl: string; auth?: string };
}
export interface AccountProxy {
  mode: 'auto' | 'direct' | 'custom';
  url: string;
}
export interface ProxyStatus {
  state: 'applied' | 'switching' | 'failed';
  error?: { code: string; message: string } | null;
}
export interface Operations extends NativeAffinitySettings {
  requestBodyLimitMiB: ConnectionOperations['requestBodyLimitMiB'];
  modelMappings: ConnectionOperations['modelMappings'];
  modelTrace: ConnectionOperations['modelTrace'];
  responseBindings?: { persistent: true; bodiesStored: false } & (
    { count: number; bytes: number; maxBytes: number; ttlSeconds: number } | { error: string }
  );
  revision: number;
  globalLimit: number;
  globalLimitAuto: boolean;
  manualGlobalLimit: number;
  accountCapacity: number;
  active: number;
  queued: number;
  queueLimit: number;
  queueTimeoutSeconds: number;
  storageHealthy: boolean;
  draining: boolean;
  retentionDays: number;
  groups: Group[];
  accounts: AccountPolicy[];
}
export interface QueueSnapshot {
  page: number;
  pageSize: number;
  total: number;
  totalQueued: number;
  records: {
    id: string;
    position: number;
    startedAt: number;
    kind: string;
    action: string;
    accountId: string | null;
    accountName: string | null;
    groupId: string | null;
    groupName: string | null;
    waitMs: number;
    remainingMs: number;
  }[];
}
export class ApiError extends Error {
  constructor(
    message: string,
    public readonly code: string,
    public readonly status: number,
  ) {
    super(message);
    this.name = 'ApiError';
  }
}
export type AccountMetrics = import('../contracts/admin').AccountMetrics;
export type AccountMetric = AccountMetrics['accounts'][number];
export type { RequestContent } from '../contracts/admin';

export interface Login {
  type: string;
  loginId: string;
  status: 'waiting' | 'completing' | 'succeeded' | 'failed' | 'cancelled' | 'expired';
  startedAt: number;
  expiresAt: number;
  finishedAt?: number;
  authUrl?: string;
  verificationUrl?: string;
  userCode?: string;
  manualCallbackAvailable: boolean;
  manualCallbackReason?: string;
  error?: { code: string; message: string } | null;
  warning?: string;
}
export interface NetworkEndpoint {
  listen: string;
  baseUrl: string;
  transport: 'http' | 'https' | 'reverse-proxy';
}
export interface ClientKeys {
  keys: ClientKey[];
  baseUrl: string;
  localBaseUrl: string;
  lanBaseUrls?: string[];
  networkEndpoints: NetworkEndpoint[];
  inferenceEnabled: boolean;
}
export interface CreatedClientKey {
  key: ClientKey;
  secret: string;
}
export interface AdminSession extends Pick<AccessConfig, 'passwordEnabled' | 'allowPublicAccess'> {
  requiresToken: boolean;
  authenticated: boolean;
}

export function initialToken(): string {
  const hash = new URLSearchParams(location.hash.slice(1));
  const token = hash.get('token');
  if (token) {
    history.replaceState(null, '', location.pathname + location.search);
    if (/^[a-f0-9]{64}$/.test(token)) {
      try {
        sessionStorage.setItem('bridge-admin', token);
      } catch {
        /* Memory-only session remains usable. */
      }
      return token;
    }
  }
  try {
    return sessionStorage.getItem('bridge-admin') ?? '';
  } catch {
    return '';
  }
}

export async function api<T>(
  token: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  method?: string,
): Promise<T> {
  return request<T>(token, path, body, signal, method);
}

// One validator per mounted resource. A 304 keeps current state, including
// drafts. No response or key material is written to browser storage.
export function watchResource<T>(token: string, path: string) {
  const validator = { tag: '' };
  return (signal: AbortSignal, force = false) => {
    if (force) validator.tag = '';
    return request<T | undefined>(token, path, undefined, signal, 'GET', validator);
  };
}

async function request<T>(
  token: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  method?: string,
  validator?: { tag: string },
): Promise<T> {
  const response = await fetch(`/api${path}`, {
    method: method ?? (body === undefined ? 'GET' : 'POST'),
    headers: {
      ...(validator?.tag ? { 'If-None-Match': validator.tag } : {}),
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    signal,
  });
  if (validator?.tag && response.status === 304) return undefined as T;
  const data = await response.json().catch(() => null);
  if (!response.ok) {
    if (data?.error?.code === 'ADMIN_LOGIN_REQUIRED')
      window.dispatchEvent(new Event('bridge-auth-required'));
    throw new ApiError(
      data?.error?.message ?? `请求未完成（${response.status}）`,
      data?.error?.code ?? 'HTTP_ERROR',
      response.status,
    );
  }
  if (validator && data && !signal?.aborted) validator.tag = response.headers.get('etag') ?? '';
  return data as T;
}
