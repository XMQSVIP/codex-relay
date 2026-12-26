/** Opt-in A/B run against two LOCAL relay keys scoped to single-account groups.
 * No account mutations, token imports, persisted transcripts or automatic retries.
 */
import { randomUUID } from 'node:crypto';
import { parseArgs } from 'node:util';
import { pathToFileURL } from 'node:url';

export async function measure(base, key, model, compact) {
  async function request(path, body) {
    const result = await fetch(new URL(path, base), {
      method: body ? 'POST' : 'GET',
      headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json' },
      body: body && JSON.stringify(body),
      signal: AbortSignal.timeout(path.endsWith('/compact') ? 310000 : 120000),
      redirect: 'error',
    });
    const value = await result.json();
    if (!result.ok || value.error) {
      const code = value.error?.code;
      throw new Error(/^[A-Z_]{1,64}$/.test(code) ? code : 'HTTP_' + result.status);
    }
    return value;
  }
  const catalog = await request('/v1/models');
  const models = catalog.data.map((m) => m.id);
  const report = { models, samples: [] };
  if (!models.includes(model)) return { ...report, error: 'MODEL_NOT_LISTED' };
  const thread = randomUUID();
  const user = (content) => ({ role: 'user', content });
  const input = [
    user('Reference text: ' + 'red green blue yellow. '.repeat(320) + 'Reply only OK.'),
  ];
  async function turn(step, effort, compacting = false) {
    if (!compacting && step !== 'first') input.push(user('Reply only OK.'));
    const started = performance.now();
    const value = await request(compacting ? '/v1/responses/compact' : '/v1/responses', {
      model,
      input,
      store: false,
      stream: false,
      prompt_cache_key: thread,
      client_metadata: { thread_id: thread },
      ...(compacting ? {} : { reasoning: { effort } }),
    });
    if (
      !Array.isArray(value.output) ||
      (compacting
        ? (value.status != null && value.status !== 'completed') ||
          !value.output.some(
            (item) =>
              item.type === 'compaction' &&
              typeof item.encrypted_content === 'string' &&
              item.encrypted_content.length > 0,
          )
        : value.status !== 'completed')
    )
      throw new Error('INCOMPLETE');
    const usage = value.usage;
    const cached = usage?.input_tokens_details?.cached_tokens;
    report.samples.push({
      step,
      requestedEffort: effort,
      model: value.model ?? null,
      ms: Math.round(performance.now() - started),
      input: usage?.input_tokens ?? null,
      cached: cached ?? null,
      output: usage?.output_tokens ?? null,
      reasoning: usage?.output_tokens_details?.reasoning_tokens ?? null,
      cacheRatio: cached != null && usage?.input_tokens ? cached / usage.input_tokens : null,
    });
    if (compacting) input.length = 0;
    input.push(...value.output);
  }
  await turn('first', 'low');
  await turn('followup', 'low');
  await turn('change-effort', 'high');
  if (compact) {
    let step = 'compact';
    try {
      await turn(step, null, true);
      step = 'after-compact';
      // Same effort as the pre-compaction turn, so it isn't a second variable.
      await turn(step, 'high');
    } catch (error) {
      // Keep earlier usage samples, but never log an upstream body or replay.
      const code = /^[A-Z0-9_]{1,64}$/.test(error.message) ? error.message : 'REQUEST_FAILED';
      return { ...report, failedAt: step, error: code };
    }
  }
  return report;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { values } = parseArgs({
    options: {
      'allow-real-requests': { type: 'boolean' },
      compact: { type: 'boolean' },
      port: { type: 'string', default: '4317' },
      model: { type: 'string' },
    },
  });
  const { SIWC_RELAY_KEY: siwc, CODEX_RELAY_KEY: codex } = process.env;
  if (
    !values['allow-real-requests'] ||
    !values.model ||
    !siwc ||
    !codex ||
    siwc === codex ||
    !/^[0-9]{1,5}$/.test(values.port)
  ) {
    throw new Error(
      '需提供两个独立的本机中转 Key、--model、--allow-real-requests。会消耗真实额度。',
    );
  }
  for (const [channel, key] of [
    ['codex', codex],
    ['siwc', siwc],
  ]) {
    const report = await measure(
      'http://127.0.0.1:' + values.port,
      key,
      values.model,
      values.compact,
    );
    console.log(JSON.stringify({ channel, ...report }));
    if (report.error) process.exitCode = 1;
  }
}
