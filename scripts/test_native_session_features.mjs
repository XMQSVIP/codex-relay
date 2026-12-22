// Invoked by the localhost-only synthetic account fixture.
import assert from 'node:assert/strict';
import WebSocket from 'ws';
import { once } from 'node:events';
import { randomUUID } from 'node:crypto';
const [base, key, other, limited] = JSON.parse(await new Response(process.stdin).text());
assert.match(base, /^http:\/\/127\.0\.0\.1:\d+$/);
const model = 'gpt-6.3-astra';
const headers = { Authorization: 'Bearer ' + key };
const wave = Buffer.from(
  'UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA==',
  'base64',
);
const form = new FormData();
form.set('purpose', 'user_data');
form.set('file', new Blob([wave], { type: 'audio/wav' }), 'sample.wav');
const response = await fetch(base + '/v1/files', { method: 'POST', body: form, headers });
const metadata = await response.json();
assert.equal(response.status, 200, JSON.stringify(metadata));
assert.equal(metadata.filename, 'sample.wav');
const file = base + '/v1/files/' + metadata.id;
assert.equal((await fetch(file, { headers: { Authorization: 'Bearer ' + other } })).status, 404);
const input = [
  {
    role: 'user',
    content: [
      { type: 'input_text', text: 'concurrency-desktop' },
      { type: 'input_audio', file_id: metadata.id },
    ],
  },
];
for (const [caller, status] of [
  [other, 404],
  [key, 200],
]) {
  const request = await fetch(base + '/v1/responses', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + caller },
    body: JSON.stringify({ model, input }),
  });
  const body = await request.json();
  assert.equal(request.status, status, JSON.stringify(body).slice(0, 240));
}
const socket = new WebSocket(base.replace('http', 'ws') + '/v1/responses', { headers });
await once(socket, 'open');
try {
  await new Promise((resolve, reject) => {
    socket.on('message', (raw) => {
      const v = JSON.parse(raw);
      if (v.type === 'response.created') {
        for (const part of [
          {
            type: 'input_image',
            image_url:
              'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC',
          },
          { type: 'input_audio', file_id: metadata.id },
        ])
          socket.send(
            JSON.stringify({ type: 'response.steer', input: [{ role: 'user', content: [part] }] }),
          );
      }
      if (['error', 'response.failed'].includes(v.type))
        reject(new Error(JSON.stringify(v).slice(0, 350)));
      if (v.type === 'response.completed') resolve();
    });
    socket.send(JSON.stringify({ type: 'response.create', model, input: 'concurrency-desktop' }));
  });
} finally {
  socket.close();
}
let ws = new WebSocket(base.replace('http', 'ws') + '/v1/native', { headers });
const events = [];
ws.on('message', (raw) => events.push(JSON.parse(raw)));
await once(ws, 'open');
let seq = 0;
async function next(match) {
  for (let i = 0; i < 1200; i++) {
    const pos = events.findIndex((v) => v.method === 'bridge/error' || match(v));
    if (pos !== -1) {
      const [v] = events.splice(pos, 1);
      assert.notEqual(v.method, 'bridge/error', JSON.stringify(v));
      return v;
    }
    assert.equal(ws.readyState, WebSocket.OPEN);
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error('timeout');
}
async function rpc(method, params = {}) {
  const id = ++seq;
  ws.send(JSON.stringify({ id, method, params }));
  const reply = await next((v) => v.id === id);
  assert.ok(reply.result, method);
  console.log('ok', method);
  return reply.result;
}
async function completed() {
  const result = await next((v) => v.method === 'turn/completed');
  assert.equal(result.params.turn.status, 'completed');
}
try {
  const start = await rpc('thread/start', {
    model,
    capabilities: ['audioInput'],
    requestUserInput: true,
    dynamicTools: [
      {
        type: 'function',
        name: 'get_data',
        description: 'Read fixture',
        inputSchema: { type: 'object', properties: {} },
        outputSchema: { type: 'object', properties: { reply: { type: 'string' } } },
      },
    ],
  });
  const threadId = start.thread.id;
  assert.equal((await rpc('thread/read', { threadId })).thread.id, threadId);
  const goal = await rpc('thread/goal/set', {
    objective: 'Synthetic fixture only',
    tokenBudget: 120,
  });
  assert.equal(goal.goal.status, 'active');
  const parts = [{ type: 'text', text: 'concurrency-desktop', text_elements: [] }];
  const first = await rpc('turn/start', {
    input: [...parts, { type: 'audio', fileId: metadata.id }],
    effort: 'medium',
  });
  const live = await rpc('turn/settings/update', { turnId: first.turn.id, effort: 'high' });
  assert.equal(live.status, 'applied');
  await rpc('turn/steer', {
    expectedTurnId: first.turn.id,
    input: [
      { type: 'text', text: 'steered-media concurrency-desktop', text_elements: [] },
      { type: 'audio', fileId: metadata.id },
    ],
  });
  await completed();
  assert.equal((await rpc('thread/goal/get')).goal.objective, goal.goal.objective);
  await rpc('thread/goal/clear');
  const { queuedSubmission: q } = await rpc('thread/queue/add', {
    input: parts,
    clientUserMessageId: randomUUID(),
  });
  assert.equal((await rpc('thread/queue/list')).data[0].id, q.id);
  const second = await rpc('thread/queue/start', { queuedSubmissionId: q.id });
  await completed();
  const recent = await rpc('thread/turns/list', { threadId, limit: 1 });
  assert.equal(recent.data[0].id, second.turn.id);
  assert.equal(
    (await rpc('thread/turns/list', { threadId, cursor: recent.nextCursor })).data[0].id,
    first.turn.id,
  );
  assert.ok((await rpc('thread/items/list', { threadId, turnId: first.turn.id })).data.length);
  const branch = await rpc('thread/fork', { threadId, lastTurnId: first.turn.id });
  assert.notEqual(branch.thread.id, threadId);
  assert.equal(branch.thread.turns.length, 1);
  await rpc('turn/start', { input: parts });
  await completed();
  assert.equal((await rpc('thread/resume', { threadId })).thread.turns.length, 2);
  await rpc('thread/archive', { threadId: branch.thread.id });
  assert.equal((await rpc('thread/list', { archived: true })).data[0].id, branch.thread.id);
  await rpc('thread/unarchive', { threadId: branch.thread.id });
  const reverted = await rpc('thread/revert', { beforeTurnId: second.turn.id });
  assert.equal(reverted.thread.turns.length, 1);
  await rpc('review/start', {
    target: { type: 'custom', instructions: 'Review concurrency-desktop' },
    delivery: 'inline',
  });
  await completed();
  await rpc('turn/start', {
    input: [],
    toolOutput: {
      name: 'standalone',
      output: [
        { type: 'input_text', text: 'concurrency-desktop' },
        { type: 'input_audio', file_id: metadata.id },
        { type: 'encrypted_content', encrypted_content: 'synthetic-opaque' },
      ],
      retain: true,
    },
  });
  await completed();
  for (const [name, result] of [
    ['structured', { success: true, structuredContent: { reply: 'structured-accepted' } }],
    ['failure', { success: false, errorMessage: 'synthetic-tool-error' }],
  ]) {
    await rpc('turn/start', {
      input: [{ type: 'text', text: 'concurrency-desktop callback-' + name, text_elements: [] }],
    });
    const event = await next((v) => v.method === 'item/tool/call');
    assert.equal(event.params.tool, 'get_data');
    ws.send(JSON.stringify({ id: event.id, result }));
    await completed();
  }
  await rpc('session/close');
  for (const [caller, allowed] of [
    [limited, false],
    [key, true],
  ]) {
    ws.close();
    events.length = 0;
    ws = new WebSocket(base.replace('http', 'ws') + '/v1/native', {
      headers: { Authorization: 'Bearer ' + caller },
    });
    ws.on('message', (raw) => events.push(JSON.parse(raw)));
    await once(ws, 'open');
    const fresh = await rpc('thread/start', { model });
    assert.notEqual(fresh.thread.id, threadId);
    const params = { input: parts, model: 'gpt-6.1-sol' };
    if (allowed) {
      await rpc('turn/start', params);
      await completed();
      await rpc('session/close');
    } else {
      await assert.rejects(rpc('turn/start', params), /MODEL_NOT_ALLOWED|ROUTE_CHANGED/);
    }
  }
} finally {
  ws.close();
  assert.equal((await fetch(file, { method: 'DELETE', headers })).status, 200);
  assert.equal((await fetch(file, { headers })).status, 404);
}
