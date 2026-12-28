import { accountGroupIds } from './accountMembership';
import type { ClientKey, KeyOperations } from './api';

export interface CodexConfigInput {
  secret: string;
  baseUrl: string;
  model: string;
  websocketEnabled: boolean;
  relayOnly?: boolean;
}

export const CODEX_DEFAULT_MODEL = 'gpt-6.1-sol';
export const DEFAULT_RELAY_ONLY = true;

// JSON string escapes are also TOML basic-string escapes; TOML additionally forbids literal DEL.
const tomlString = (value: string) => JSON.stringify(value).replace(/\u007f/g, '\\u007f');

export function buildCodexConfig({
  secret,
  baseUrl,
  model,
  websocketEnabled,
  relayOnly = DEFAULT_RELAY_ONLY,
}: CodexConfigInput): string {
  // Window and compaction policy belong to the client, even in relay-only mode.
  const login = relayOnly
    ? '\n# 仅用于中转专用客户端。此设置影响整个 Codex 进程，不加载已保存的 ChatGPT 登录。\ncli_auth_credentials_store = "ephemeral"'
    : '';
  // This flag is client-wide too. A socket close alone is not a confirmed stop.
  const interrupt = relayOnly && websocketEnabled ? '\ninterrupt_on_cancel = true' : '';
  return `model_provider = "OpenAI"
model = ${tomlString(model)}
review_model = ${tomlString(model)}
model_reasoning_effort = "max"
service_tier = "default"${login}

[model_providers.OpenAI]
name = "OpenAI"
base_url = ${tomlString(baseUrl.replace(/\/+$/, ''))}
wire_api = "responses"
supports_websockets = ${websocketEnabled}
requires_openai_auth = false
# 代理密钥仅用于网关鉴权，真实账号登录状态由服务端管理
experimental_bearer_token = ${tomlString(secret)}

[model_providers.OpenAI.capabilities]
# Codex 0.162.0+ 显式启用 V2 远程压缩，不依赖 Provider 名称识别
remote_compaction = "v2"

[model_providers.OpenAI.http_headers]
# 声明服务端托管认证，让官方客户端启用原生生图，该标记不是密钥
X-OpenAI-Actor-Authorization = "proxy-managed"

[features]
image_generation = true
goals = true${interrupt}
`;
}

export const validCodexModel = (model: string) => /^[a-zA-Z0-9._:/-]{1,128}$/.test(model);

type KeyScope = Pick<ClientKey, 'groupIds' | 'models' | 'deniedModels'>;

export function keyModelScope(key: KeyScope, operations: KeyOperations) {
  const groups = key.groupIds.flatMap((id) =>
    operations.groups.filter((g) => g.id === id && g.enabled),
  );
  const whitelist = key.models.length
    ? key.models
    : groups.every((g) => g.models.length)
      ? [...new Set(groups.flatMap((g) => g.models))]
      : undefined;
  const allowsIn = (id: string, memberships?: string[]) => {
    const target = operations.modelMappings.find((item) => item.source === id)?.target;
    const permits = (list: Pick<KeyScope, 'models' | 'deniedModels'>, model: string) =>
      (!list.models.length || list.models.includes(model)) && !list.deniedModels.includes(model);
    return groups.some(
      (group) =>
        (!memberships || memberships.includes(group.id)) &&
        [key, group].every((list) => permits(list, id) && (!target || permits(list, target))),
    );
  };
  const filtered = !!whitelist || [key, ...groups].some((list) => list.deniedModels.length > 0);
  return { whitelist, allows: (id: string) => allowsIn(id), allowsIn, filtered };
}

export function keyModelChoices(
  key: KeyScope,
  operations: KeyOperations,
  scope = keyModelScope(key, operations),
) {
  const accounts = operations.accounts.filter((a) => a.enabled && !a.deleting);
  const routeModels = accounts.flatMap((a) =>
    a.model && validCodexModel(a.model) && scope.allowsIn(a.model, accountGroupIds(a))
      ? [a.model]
      : [],
  );
  const candidates = new Set(accounts.flatMap((a) => a.audioModels ?? []).filter(validCodexModel));
  const mappings = new Map(operations.modelMappings.map(({ source, target }) => [source, target]));
  for (const source of [...mappings.keys()].sort()) candidates.add(source);
  const audioModels = [...candidates].filter((id) =>
    accounts.some(
      (a) =>
        a.audioModels?.includes(mappings.get(id) ?? id) && scope.allowsIn(id, accountGroupIds(a)),
    ),
  );
  const choices = [
    ...new Set(scope.whitelist ?? [CODEX_DEFAULT_MODEL, ...routeModels, ...audioModels]),
  ].filter((id) => scope.allows(id));
  const preferred = choices.includes(CODEX_DEFAULT_MODEL)
    ? CODEX_DEFAULT_MODEL
    : (routeModels.find((model) => choices.includes(model)) ?? choices[0] ?? '');
  return { choices, preferred, audioModels };
}

export function keyUsageBlock(
  key: ClientKey | undefined,
  now = Date.now(),
  canLoadSecret = false,
): { message: string } | null {
  if (!key || key.state === 'revoked') return { message: '密钥已删除或撤销，请选择其他密钥。' };
  if (key.state === 'expired' || (key.expiresAt !== null && key.expiresAt <= now))
    return { message: '密钥已过期，请创建新密钥。' };
  if (key.state === 'paused') return { message: '' };
  if (!key.secret && !canLoadSecret)
    return { message: '未取得完整密钥，无法生成配置，请刷新密钥列表。' };
  return null;
}
