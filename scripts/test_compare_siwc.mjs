import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import test from 'node:test';
import { measure } from './compare_siwc.mjs';

test('SIWC comparison uses independent histories, reports missing cache data, and never retries failed compaction', async (t) => {
  const seen = new Map();
  const server = createServer(async (req, res) => {
    if (req.url === '/v1/models') return res.end(JSON.stringify({ data: [{ id: 'm' }] }));
    let body = '';
    for await (const chunk of req) body += chunk;
    const data = JSON.parse(body);
    const key = req.headers.authorization;
    if (!seen.has(key)) seen.set(key, []);
    seen.get(key).push(data);
    if (req.url.endsWith('/compact')) {
      if (key === 'Bearer a')
        return res.end(
          JSON.stringify({
            output: [data.input[0], { type: 'compaction', encrypted_content: 'opaque' }],
            usage: { input_tokens: 20, input_tokens_details: { cached_tokens: 10 } },
          }),
        );
      if (key === 'Bearer c') return res.end(JSON.stringify({ output: [{ type: 'compaction' }] }));
      res.statusCode = 403;
      return res.end(JSON.stringify({ error: { code: 'UPSTREAM_PERMISSION_DENIED' } }));
    }
    res.end(
      JSON.stringify({
        status: 'completed',
        output: [{ role: 'assistant', content: 'OK' }],
        usage: {
          input_tokens: 10,
          input_tokens_details: data.input.length > 1 ? { cached_tokens: 8 } : {},
        },
      }),
    );
  });
  await new Promise((ok) => server.listen(0, '127.0.0.1', ok));
  t.after(() => server.close());
  const base = 'http://127.0.0.1:' + server.address().port;
  const a = await measure(base, 'a', 'm', true),
    b = await measure(base, 'b', 'm', true);
  assert.equal(a.samples[0].cacheRatio, null);
  assert.equal(b.samples[1].cacheRatio, 0.8);
  assert.equal(b.failedAt, 'compact');
  assert.equal(b.error, 'UPSTREAM_PERMISSION_DENIED');
  assert.equal(seen.get('Bearer b').length, 4);
  const c = await measure(base, 'c', 'm', true);
  assert.equal(c.error, 'INCOMPLETE');
  assert.equal(seen.get('Bearer c').length, 4);
  assert.equal(a.samples[3].cacheRatio, 0.5);
  assert.equal(a.samples[4].cacheRatio, 0.8);
  assert.equal(seen.get('Bearer a')[3].input.at(-1).role, 'assistant');
  assert.equal(seen.get('Bearer a')[3].reasoning, undefined);
  assert.equal(seen.get('Bearer a')[4].reasoning.effort, 'high');
  assert.equal(seen.get('Bearer a')[4].input.length, 3);
  assert.equal(seen.get('Bearer a')[4].input[1].encrypted_content, 'opaque');
  assert.equal(JSON.stringify(a).includes('opaque'), false);
  assert.equal(seen.get('Bearer a')[4].input.at(-1).role, 'user');
  assert.notEqual(
    seen.get('Bearer a')[0].prompt_cache_key,
    seen.get('Bearer b')[0].prompt_cache_key,
  );
});
