import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { test } from 'node:test';

const source = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');

test('B cache report separates missing counts from zero and weights tokens by volume', (t) => {
  const db = new DatabaseSync(':memory:');
  t.after(() => db.close());
  db.exec(source('../../crates/relay/src/operations/schema.sql'));
  const query = db.prepare(source('./cache-report.sql'));
  assert.deepEqual(query.all(), []);
  const add = db.prepare(
    "INSERT INTO requests (id, started_at, kind, action, status, model_outcome, upstream_transport, model, response_model, input_tokens, cached_input_tokens, scheduling) VALUES (hex(randomblob(16)), 0, 'inference', ?, ?, 'completed', ?, 'alias', 'served', ?, ?, json_object('directReason', ?))",
  );
  const reason = '账户使用 B 方案直连上游';
  for (const [input, cached] of [
    [100, 0],
    [900, 800],
    [600, null],
    [0, 0],
    [5, 6],
  ]) {
    add.run('responses', 'succeeded', 'ws', input, cached, reason);
  }
  add.run('responses', 'succeeded', 'sse', 1, null, reason);
  add.run('responses', 'failed', 'ws', 1, 1, reason);
  add.run('responses.compact', 'succeeded', 'ws', 1, 1, reason);
  add.run('responses', 'succeeded', 'ws', 1, 1, 'other');
  db.exec('PRAGMA query_only = ON');
  const [sse, ws] = query.all();
  assert.equal(sse.cached_token_pct, null);
  assert.equal(sse.requests_with_cache_pct, null);
  assert.deepEqual(
    { ...ws },
    {
      transport: 'ws',
      served_model: 'served',
      completed: 5,
      measured: 2,
      excluded: 3,
      input_tokens: 1000,
      cached_tokens: 800,
      cached_token_pct: 80,
      requests_with_cache_pct: 50,
    },
  );
});
