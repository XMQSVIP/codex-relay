// Local, synthetic capability probe only. Never attach a log reader to an existing worker.
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { WebSocketServer } from 'ws';

const cache = process.env.BRIDGE_NATIVE_TEST_CACHE || join(dirname(import.meta.dirname), '.cache');
const install = JSON.parse(readFileSync(join(cache, 'launch-config.json'), 'utf8'));
const token = 'SYNTHETIC_OUTPUT_PROBE';
const prompt = 'SYNTHETIC_INPUT_ONLY';
const answer = 'SYNTHETIC_ANSWER_ONLY';
const trace =
  'off,codex_api::sse::responses=trace,tungstenite::protocol=trace,tungstenite::protocol::frame=off';
const filters = {
  off: 'off',
  message:
    'off,codex_api::sse::responses[{message=.*compaction.*}]=trace,tungstenite::protocol[{message=.*compaction.*}]=trace',
  span: 'off,[session_task.compact]=trace,[codex.compaction]=trace',
  transport: trace,
};
const tool = {
  name: 'client_echo',
  description: 'Fixture',
  inputSchema: { type: 'object', properties: {}, additionalProperties: false },
};
const message = (text) => ({
  type: 'message',
  role: 'user',
  content: [{ type: 'input_text', text }],
});

// The same model serves both transports. Keep response IDs and cache keys out of the report.
async function model(transport) {
  const requests = [];
  const warmups = new Map();
  const pending = [];
  let overlap = false;
  let terminalMode = 'normal';
  function reply(body, send, end) {
    const key = body.prompt_cache_key;
    assert.ok(key && requests.length + warmups.size < 64, 'Unexpected fixture request');
    if (body.generate === false) {
      const id = 'warmup_' + warmups.size;
      warmups.set(id, body);
      send({ type: 'response.created', response: { id, status: 'in_progress', output: [] } });
      send({ type: 'response.completed', response: { id, status: 'completed', output: [] } });
      return end();
    }
    const warmup = warmups.get(body.previous_response_id);
    if (warmup) assert.equal(warmup.prompt_cache_key, key);
    const input = [...(warmup?.input ?? []), ...body.input];
    const compact = input.at(-1)?.type === 'compaction_trigger';
    const id = 'resp_' + requests.length;
    const item = compact
      ? { type: 'compaction', id: 'cmp_' + id, encrypted_content: 'synthetic_' + key + '_' + id }
      : {
          type: 'message',
          role: 'assistant',
          id: 'msg_' + id,
          status: 'completed',
          content: [{ type: 'output_text', text: answer, annotations: [] }],
        };
    const row = { key, id, compact, item, previous: body.previous_response_id, input };
    requests.push(row);
    send({ type: 'response.created', response: { id, status: 'in_progress', output: [] } });
    send({ type: 'response.output_item.done', output_index: 0, item });
    const output =
      terminalMode === 'missing'
        ? []
        : terminalMode === 'mismatch'
          ? [{ ...item, encrypted_content: 'unexpected' }]
          : [item];
    const complete = () => {
      send({
        type: 'response.completed',
        response: {
          id,
          status: 'completed',
          output,
          usage: { input_tokens: 10, output_tokens: 2, total_tokens: 12 },
        },
      });
      end();
    };
    if (!overlap) return complete();
    // Two compactions and an unrelated generation. Finish the two summaries in reverse order.
    pending.push({ compact, complete });
    if (pending.length === 3) {
      const pairs = pending.filter((x) => x.compact);
      assert.equal(pairs.length, 2);
      pending.find((x) => !x.compact).complete();
      pairs[1].complete();
      pairs[0].complete();
      pending.length = 0;
      overlap = false;
    }
  }
  let failure;
  function serve(data, send, end, abort) {
    try {
      reply(JSON.parse(data), send, end);
    } catch (error) {
      failure ??= error;
      abort();
    }
  }
  const allowed = (req) =>
    req.url === '/v1/responses' && req.headers.authorization === 'Bearer ' + token;
  const http = createServer(async (req, res) => {
    if (transport !== 'sse' || req.method !== 'POST' || !allowed(req))
      return res.writeHead(400).end();
    const chunks = [];
    try {
      for await (const chunk of req) chunks.push(chunk);
    } catch (error) {
      failure ??= error;
      return res.destroy();
    }
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    serve(
      Buffer.concat(chunks),
      (event) => res.write('data: ' + JSON.stringify(event) + '\n\n'),
      () => res.end(),
      () => res.destroy(),
    );
  });
  const ws = new WebSocketServer({ server: http });
  ws.on('connection', (socket, req) => {
    if (transport !== 'ws' || !allowed(req)) return socket.terminate();
    socket.on('message', (data) =>
      serve(
        data,
        (event) => socket.send(JSON.stringify(event)),
        () => {},
        () => socket.terminate(),
      ),
    );
  });
  http.listen(0, '127.0.0.1');
  await once(http, 'listening');
  return {
    requests,
    warmups,
    port: http.address().port,
    transport,
    interleave() {
      overlap = true;
    },
    terminal(mode) {
      terminalMode = mode;
    },
    close() {
      for (const s of ws.clients) s.terminate();
      ws.close();
      http.close();
      http.closeAllConnections();
      if (failure) throw failure;
    },
  };
}

const zero = { ordinaryLines: 0, ordinaryInWindow: 0, compactionItems: 0 };
function observe() {
  const counts = { ...zero };
  let active;
  function read(line) {
    assert.ok(
      !line.includes(prompt) && !line.includes(token),
      'Unexpected request marker in stderr',
    );
    // Count exposure before doing any post-filtering. Ignore other native diagnostics.
    if (line.includes(answer)) {
      counts.ordinaryLines++;
      if (active) counts.ordinaryInWindow++;
    }
    if (!active || !line.startsWith('{')) return;
    const text = JSON.parse(line).fields?.message;
    const prefix = ['SSE event: ', 'Received message '].find((p) => text?.startsWith(p));
    if (!prefix || text[prefix.length] !== '{') return;
    const event = JSON.parse(text.slice(prefix.length));
    if (event.type === 'response.output_item.done' && event.item.type === 'compaction') {
      counts.compactionItems++;
      const item = event.item;
      active.items.set(item.id, active.items.has(item.id) ? null : item.encrypted_content);
    }
    if (event.type !== 'response.completed') return;
    const { id, status, output } = event.response;
    const items = output?.filter((i) => i.type === 'compaction') ?? [];
    // An unkeyed item.done cannot be paired by arrival order, even during a compact turn.
    const [item] = items;
    const valid =
      id &&
      !active.results.has(id) &&
      status === 'completed' &&
      items.length === 1 &&
      item.id &&
      item.encrypted_content &&
      active.items.get(item.id) === item.encrypted_content;
    active.results.set(id, valid ? item : null);
  }
  async function capture(commands, batch) {
    assert.ok(!active);
    active = { items: new Map(), results: new Map() };
    try {
      const events = await batch(commands);
      const ids = commands
        .filter(([method]) => method === 'thread/compact/start')
        .map(([, p]) => receipt(events, p.threadId));
      assert.equal(new Set(ids).size, ids.length);
      // RPC and stderr can arrive in either order. Do not wait for worker exit or replay.
      const deadline = performance.now() + 500;
      while (ids.some((id) => !active.results.has(id)) && performance.now() < deadline)
        await delay(5);
      return ids.map((id) => ({ id, item: active.results.get(id) }));
    } finally {
      active = undefined;
    }
  }
  return { counts, read, capture };
}

// Each case gets an empty home, a loopback-only provider and an ephemeral app-server.
async function worker(root, model, filter, exercise) {
  const cwd = mkdtempSync(join(root, 'worker-'));
  const home = join(cwd, 'home');
  mkdirSync(home);
  writeFileSync(
    join(home, 'config.toml'),
    [
      'model="gpt-6.1-sol"',
      'model_provider="synthetic"',
      'history.persistence="none"',
      'analytics.enabled=false',
      'otel.exporter="none"',
      'otel.trace_exporter="none"',
      'model_auto_compact_token_limit=100000',
      'model_post_turn_compact_threshold_percent=0',
      '[features]',
      ...[
        'apps',
        'plugins',
        'hooks',
        'shell_tool',
        'unified_exec',
        'multi_agent',
        'browser_use',
        'computer_use',
        'image_generation',
        'goals',
        'memories',
        'skill_search',
        'workspace_dependencies',
        'async_compaction',
        'unbounded_connection_retries',
        'enable_request_compression',
        'remote_models',
      ].map((k) => k + '=false'),
      '[model_providers.synthetic]',
      'name="Synthetic"',
      'wire_api="responses"',
      'base_url="http://127.0.0.1:' + model.port + '/v1"',
      'experimental_bearer_token="' + token + '"',
      'supports_websockets=' + (model.transport === 'ws'),
      'requires_openai_auth=false',
      'request_max_retries=0',
      'stream_max_retries=0',
      'capabilities.remote_compaction="v2"',
    ].join('\n'),
  );
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([k]) => /^(PATH|SystemRoot|WINDIR|PATHEXT|LANG)$/i.test(k)),
  );
  Object.assign(env, {
    CODEX_HOME: home,
    HOME: home,
    USERPROFILE: home,
    TMPDIR: cwd,
    TEMP: cwd,
    TMP: cwd,
    NO_PROXY: '127.0.0.1,localhost',
    RUST_LOG: filter,
    LOG_FORMAT: 'json',
  });
  const child = spawn(install.appServerExecutable, ['app-server', '--listen', 'stdio://'], {
    cwd,
    env,
    windowsHide: true,
  });
  const closed = once(child, 'close');
  const stdout = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const observer = observe();
  let failure;
  createInterface({ input: child.stderr }).on('line', (line) => {
    try {
      observer.read(line);
    } catch (error) {
      failure ??= error;
    }
  });
  const timeout = setTimeout(() => child.kill('SIGKILL'), 30000);
  let sequence = 0;
  const send = (data) => child.stdin.write(JSON.stringify(data) + '\n');
  async function batch(commands) {
    const ids = new Set();
    const pending = new Set();
    for (const [method, params] of commands) {
      ids.add(++sequence);
      if (method === 'thread/compact/start' || method === 'turn/start')
        pending.add(params.threadId);
      send({ id: sequence, method, params });
    }
    const events = [];
    while (ids.size || pending.size) {
      const { done, value } = await stdout.next();
      assert.ok(!done, 'Native process exited before RPC completion');
      const e = JSON.parse(value);
      if ('id' in e)
        assert.ok(!e.method && !e.error && ids.delete(e.id), 'Unexpected native RPC response');
      if (e.method === 'turn/completed') {
        assert.equal(e.params.turn.status, 'completed');
        assert.ok(pending.delete(e.params.threadId));
      }
      events.push(e);
    }
    return events;
  }
  async function call(method, params) {
    return (await batch([[method, params]])).find((e) => 'id' in e).result;
  }
  async function start(items = []) {
    const result = await call('thread/start', {
      model: 'gpt-6.1-sol',
      modelProvider: 'synthetic',
      cwd,
      ephemeral: true,
      approvalPolicy: 'untrusted',
      sandbox: 'read-only',
      experimentalRawEvents: true,
      isolatedDynamicTools: true,
      dynamicTools: [tool],
      environments: [],
      runtimeWorkspaceRoots: [],
      selectedCapabilityRoots: [],
      baseInstructions: '',
      developerInstructions: '',
    });
    const threadId = result.thread.id;
    if (items.length) await call('thread/inject_items', { threadId, items });
    return threadId;
  }
  let result;
  try {
    await call('initialize', {
      clientInfo: install.nativeClientInfo,
      capabilities: { experimentalApi: true },
    });
    send({ method: 'initialized' });
    result = await exercise({
      start,
      batch,
      capture: (commands) => observer.capture(commands, batch),
    });
  } finally {
    child.stdin.end();
    const stop = setTimeout(() => child.kill('SIGKILL'), 5000);
    try {
      await closed;
    } finally {
      clearTimeout(stop);
      clearTimeout(timeout);
    }
  }
  if (failure) throw failure;
  assert.equal(child.exitCode, 0);
  return { counts: observer.counts, result };
}

const generate = (threadId, text = prompt) => [
  'turn/start',
  { threadId, input: [{ type: 'text', text, text_elements: [] }] },
];
const compact = (threadId) => ['thread/compact/start', { threadId }];
function receipt(events, threadId) {
  const rows = events.filter((e) => e.params?.threadId === threadId);
  function one(method) {
    const found = rows.filter((e) => e.method === method);
    assert.equal(found.length, 1, method);
    return found[0].params;
  }
  const turn = one('turn/completed').turn;
  const raw = one('rawResponse/completed');
  assert.equal(raw.turnId, turn.id);
  assert.equal(one('turn/started').turn.id, turn.id);
  assert.ok(raw.responseId && turn.status === 'completed');
  function marker(method) {
    const found = rows.filter(
      (e) =>
        e.method === method &&
        e.params.turnId === turn.id &&
        e.params.item.type === 'contextCompaction',
    );
    assert.equal(found.length, 1);
    assert.ok(found[0].params.item.id);
    return found[0].params.item.id;
  }
  assert.equal(marker('item/started'), marker('item/completed'));
  assert.ok(
    !rows.some(
      (e) => e.method === 'rawResponseItem/completed' && e.params.item.type === 'compaction',
    ),
    'Check new native RPC export support',
  );
  return raw.responseId;
}

async function test(root, transport) {
  const upstream = await model(transport);
  const wire = upstream.requests;
  const report = { transport, filters: {} };
  try {
    // A filter that hides everything is not evidence of selective capture.
    for (const [name, filter] of Object.entries(filters)) {
      const offset = wire.length;
      const sample = await worker(root, upstream, filter, async ({ start, batch, capture }) => {
        const thread = await start();
        await batch([generate(thread)]);
        const [match] = await capture([compact(thread)]);
        await batch([generate(thread, 'continue')]);
        return match;
      });
      const [before, summary, after] = wire.slice(offset);
      assert.equal(wire.length - offset, 3);
      assert.ok(summary.compact && sample.result.id === summary.id);
      assert.equal(before.key, summary.key);
      assert.equal(after.key, summary.key);
      assert.ok(after.input.some((i) => i.encrypted_content === summary.item.encrypted_content));
      const captured = sample.result.item;
      if (captured) assert.deepEqual(captured, summary.item);
      if (name === 'transport') {
        assert.ok(captured, 'Transport TRACE control failed');
        report.deltaOnly = summary.previous === before.id && summary.input.length === 1;
      }
      if (name === 'off') assert.deepEqual(sample.counts, zero);
      report.filters[name] = { ...sample.counts, matched: !!captured };
    }

    // Start a fresh native process solely for compaction. Re-inject the synthetic history
    // with its fixed tools registered by thread/start, then test recovery after exit.
    const original = wire[0];
    const seed = [message(prompt), original.item];
    const isolated = await worker(root, upstream, trace, async ({ start, capture }) => {
      const thread = await start(seed);
      return (await capture([compact(thread)]))[0];
    });
    const standalone = wire.at(-1);
    const exported = isolated.result.item;
    assert.ok(standalone.compact && standalone.input.some((i) => i.id === original.item.id));
    assert.deepEqual(exported, standalone.item);
    assert.deepEqual(isolated.counts, { ...zero, compactionItems: 1 });
    const resumed = await worker(root, upstream, filters.off, async ({ start, batch }) => {
      const thread = await start([seed[0], exported]);
      await batch([generate(thread, 'after restart')]);
    });
    assert.deepEqual(resumed.counts, zero);
    const rebuilt = wire.at(-1);
    assert.ok(!rebuilt.compact && rebuilt.key !== standalone.key);
    assert.ok(rebuilt.input.some((i) => i.encrypted_content === exported.encrypted_content));
    report.dedicated = {
      ...isolated.counts,
      sameCacheKey: standalone.key === original.key,
      previousResponse: !!standalone.previous,
      checkpointRebuilt: true,
    };

    const offset = wire.length;
    const concurrent = await worker(root, upstream, trace, async ({ start, capture }) => {
      const a = await start([message(prompt + ' A')]);
      const b = await start([message(prompt + ' B')]);
      const other = await start();
      upstream.interleave();
      const pairs = await capture([compact(a), compact(b), generate(other)]);
      // A real item.done with no response ID, followed by a terminal with no output.
      upstream.terminal('missing');
      const last = await start(seed);
      const [missing] = await capture([compact(last)]);
      upstream.terminal('mismatch');
      const [mismatch] = await capture([compact(await start(seed))]);
      return { pairs, threads: [a, b], missing, mismatch };
    });
    assert.equal(wire.length - offset, 5);
    for (const [index, { id, item }] of concurrent.result.pairs.entries()) {
      const thread = concurrent.result.threads[index];
      const row = wire.slice(offset, offset + 3).find((r) => r.key === thread);
      assert.ok(row?.compact && row.id === id);
      assert.deepEqual(item, row.item);
    }
    assert.equal(concurrent.counts.compactionItems, 4);
    assert.equal(concurrent.result.missing.item, null);
    assert.equal(concurrent.result.mismatch.item, null);
    report.concurrent = {
      matched: 2,
      ...concurrent.counts,
      unlinkedRejected: true,
      mismatchRejected: true,
    };
    report.syntheticRequests = wire.length;
    report.warmups = upstream.warmups.size;
    return report;
  } finally {
    upstream.close();
  }
}

const root = mkdtempSync(join(tmpdir(), 'native-output-'));
try {
  const nativeVersion = execFileSync(install.appServerExecutable, ['--version'], {
    encoding: 'utf8',
    cwd: root,
    env: { ...process.env, CODEX_HOME: root },
  }).trim();
  console.log(JSON.stringify({ nativeVersion, realModelRequests: 0 }));
  for (const transport of ['sse', 'ws']) console.log(JSON.stringify(await test(root, transport)));
} finally {
  rmSync(root, { recursive: true, force: true });
}
