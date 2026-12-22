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
  // This is a client-wide setting. Only emit it for a dedicated relay client.
  const login = relayOnly
    ? '\n# 仅用于中转专用客户端。此设置影响整个 Codex 进程，不加载已保存的 ChatGPT 登录。\ncli_auth_credentials_store = "ephemeral"'
    : '';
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
goals = true
`;
}

export const validCodexModel = (model: string) => /^[a-zA-Z0-9._:/-]{1,128}$/.test(model);

type KeyScope = Pick<ClientKey, 'groupId' | 'models' | 'deniedModels'>;

export function keyModelScope(key: KeyScope, operations: KeyOperations) {
  const group = operations.groups.find((g) => g.id === key.groupId);
  const lists = group ? [key, group] : [key];
  const whitelist = lists.find((list) => list.models.length)?.models;
  const permitted = (id: string) =>
    lists.every(
      (list) =>
        (!list.models.length || list.models.includes(id)) && !list.deniedModels.includes(id),
    );
  const allows = (id: string) => {
    const rule = operations.modelMappings.find((item) => item.source === id);
    return permitted(id) && (!rule || permitted(rule.target));
  };
  const filtered = !!whitelist || lists.some((list) => list.deniedModels.length);
  return { whitelist, allows, filtered };
}

export function keyModelChoices(
  key: KeyScope,
  operations: KeyOperations,
  scope = keyModelScope(key, operations),
) {
  const groupEnabled = operations.groups.some((group) => group.id === key.groupId && group.enabled);
  const routeModels = groupEnabled
    ? [
        ...new Set(
          operations.accounts
            .filter(
              (account) =>
                accountGroupIds(account).includes(key.groupId) &&
                account.enabled &&
                !account.deleting,
            )
            .flatMap((account) => (account.model ? [account.model] : []))
            .filter(validCodexModel),
        ),
      ]
    : [];
  const audioTargets = new Set(
    groupEnabled
      ? operations.accounts
          .filter((a) => accountGroupIds(a).includes(key.groupId) && a.enabled && !a.deleting)
          .flatMap((a) => a.audioModels ?? [])
          .filter(validCodexModel)
      : [],
  );
  // Ingress resolves exactly one rule. An alias never supplies capabilities
  // to another alias, even when it appears earlier in the settings list.
  const mappings = new Map(operations.modelMappings.map(({ source, target }) => [source, target]));
  const candidates = new Set(audioTargets);
  for (const source of [...mappings.keys()].sort()) candidates.add(source);
  const audioModels = [...candidates].filter(
    (id) => audioTargets.has(mappings.get(id) ?? id) && scope.allows(id),
  );
  const choices = [
    ...new Set(scope.whitelist ?? [CODEX_DEFAULT_MODEL, ...routeModels, ...audioModels]),
  ].filter(scope.allows);
  const preferred = choices.includes(CODEX_DEFAULT_MODEL)
    ? CODEX_DEFAULT_MODEL
    : (routeModels.find((model) => choices.includes(model)) ?? choices[0] ?? '');
  return { choices, preferred, audioModels };
}

export function keyUsageBlock(
  key: ClientKey | undefined,
  now = Date.now(),
): { message: string } | null {
  if (!key || key.state === 'revoked') return { message: '密钥已删除或撤销，请选择其他密钥。' };
  if (key.state === 'expired' || (key.expiresAt !== null && key.expiresAt <= now))
    return { message: '密钥已过期，请创建新密钥。' };
  if (key.state === 'paused') return { message: '' };
  if (!key.secret) return { message: '未取得完整密钥，无法生成配置，请刷新密钥列表。' };
  return null;
}
