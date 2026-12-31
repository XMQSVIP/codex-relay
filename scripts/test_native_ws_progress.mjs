// Local synthetic provider. A completed custom call gets a synthetic result. No tool runs.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { WebSocketServer } from 'ws';

const seen = new Set();
const server = new WebSocketServer({ host: '127.0.0.1', port: 0, path: '/v1/responses' });
await once(server, 'listening');
console.log(server.address().port);
process.stdin.resume();
process.stdin.on('end', () => {
  assert.equal(seen.size, 4);
  process.exit(0);
});
server.on('connection', (socket, req) => {
  assert.equal(req.headers.authorization, 'Bearer SYNTHETIC_CONCURRENCY_ONLY');
  const send = (name, data) => socket.send(JSON.stringify({ type: 'response.' + name, ...data }));
  socket.on('message', (raw) => {
    const body = JSON.parse(raw.toString());
    if (body.generate === false) {
      send('completed', { response: { id: 'resp_warmup', output: [], status: 'completed' } });
      return;
    }
    const tag = ['WS_DELTA', 'WS_DONE', 'WS_QUIET', 'WS_BEFORE'].find((v) => JSON.stringify(body.input).includes(v));
    assert.ok(tag && !seen.has(tag));
    seen.add(tag);
    const item = { type: 'function_call', id: 'fc_' + tag, namespace: 'functions', name: 'exec', call_id: 'call_' + tag, arguments: '' };
    send('created', { response: { id: 'resp_' + tag, status: 'in_progress', output: [] } });
    send('output_item.added', { item, output_index: 0 });
    if (tag === 'WS_QUIET') return;
    const fields = { item_id: item.id, output_index: 0 };
    if (tag === 'WS_BEFORE') {
      item.arguments = JSON.stringify({ input: 'text("sample")' });
      send('function_call_arguments.delta', { ...fields, delta: item.arguments });
      send('function_call_arguments.done', { ...fields, arguments: item.arguments });
      send('output_item.done', { item, output_index: 0 });
      send('completed', { response: { id: 'resp_' + tag, status: 'completed', output: [item],
        usage: { input_tokens: 10, output_tokens: 4, total_tokens: 14 } } });
      return;
    }
    let count = 0;
    const timer = setInterval(() => {
      const delta = count === 0 ? '{"input":"PRIVATE_WS_ARGUMENT' : tag === 'WS_DONE' ? '"}' : 'xxx';
      send('function_call_arguments.delta', { ...fields, delta });
      item.arguments += delta;
      if (++count === 2 && tag === 'WS_DONE') {
        clearInterval(timer);
        send('function_call_arguments.done', { ...fields, arguments: item.arguments });
      }
    }, 500);
    socket.once('close', () => clearInterval(timer));
  });
});
