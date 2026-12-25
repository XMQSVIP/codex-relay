// Local synthetic provider only. Stop after ClientHello unless a fixture verifies the HTTP route.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';

export function capabilities(record) {
  assert.equal(record[0], 22);
  assert.equal(record[5], 1);
  let pos = 9;
  const take = (size) => {
    const start = pos;
    pos += size;
    assert.ok(pos <= record.length);
    return record.subarray(start, pos);
  };
  const u16 = () => take(2).readUInt16BE();
  const version = u16();
  take(32);
  take(take(1)[0]);
  const ciphers = take(u16()).toString('hex');
  take(take(1)[0]);
  const extensions = [];
  const end = u16() + pos;
  while (pos < end) {
    const id = u16();
    const data = take(u16());
    // Only compare stable fields. Exclude random values and ephemeral keys.
    extensions.push([id, [10, 11, 13, 16, 43, 45].includes(id) ? data.toString('hex') : null]);
  }
  assert.equal(pos, end);
  extensions.sort((a, b) => a[0] - b[0]);
  return { version, ciphers, extensions };
}

export async function capture(executable, { websocket = false, ca, verify } = {}) {
  const home = mkdtempSync(join(tmpdir(), 'relay-hello-'));
  const server = createServer();
  const hello = Promise.withResolvers();
  let child;
  const timer = setTimeout(() => hello.reject(new Error('ClientHello timeout')), 45000);
  try {
    server.on('connection', (socket) => {
      let data = Buffer.alloc(0);
      socket.on('error', hello.reject);
      const read = (chunk) => {
        data = Buffer.concat([data, chunk]);
        if (data.length >= 5 && data.length >= 5 + data.readUInt16BE(3)) {
          socket.off('data', read);
          if (verify) {
            socket.pause();
            socket.unshift(data);
            verify(socket).then((accepted) => {
              if (accepted) hello.resolve(data);
            }, hello.reject);
            return;
          }
          hello.resolve(data);
          socket.destroy();
        }
      };
      socket.on('data', read);
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const url = 'https://127.0.0.1:' + server.address().port + '/v1';
    writeFileSync(
      join(home, 'config.toml'),
      [
        'model="gpt-6.1-sol"',
        'model_provider="synthetic"',
        'cli_auth_credentials_store="file"',
        '[model_providers.synthetic]',
        'name="Synthetic"',
        'base_url="' + url + '"',
        'wire_api="responses"',
        'requires_openai_auth=false',
        'supports_websockets=' + websocket,
        'request_max_retries=0',
        'stream_max_retries=0',
        'experimental_bearer_token="LOCAL_ONLY"',
      ].join('\n'),
    );
    child = spawn(executable, ['app-server', '--listen', 'stdio://'], {
      cwd: home,
      env: {
        PATH: process.env.PATH,
        HOME: home,
        CODEX_HOME: home,
        NO_PROXY: '*',
        CODEX_CA_CERTIFICATE: ca,
      },
      stdio: ['pipe', 'pipe', 'ignore'],
    });
    child.on('error', hello.reject);
    child.on('exit', (code) => hello.reject(new Error('worker exit ' + code)));
    child.stdin.on('error', hello.reject);
    const send = (id, method, params) =>
      child.stdin.write(JSON.stringify({ id, method, params }) + '\n');
    createInterface({ input: child.stdout }).on('line', (line) => {
      const { id, result, error, method } = JSON.parse(line);
      if (error || method === 'error')
        return hello.reject(new Error('RPC failed ' + (error?.message ?? method)));
      if (id === 1) {
        send(undefined, 'initialized');
        send(2, 'thread/start', {
          ephemeral: true,
          cwd: home,
          approvalPolicy: 'never',
          sandbox: 'read-only',
        });
      } else if (id === 2) {
        send(3, 'turn/start', {
          threadId: result.thread.id,
          input: [{ type: 'text', text: 'local test' }],
        });
      }
    });
    send(1, 'initialize', {
      clientInfo: { name: 'relay_test', version: '1' },
      capabilities: { experimentalApi: true },
    });
    return capabilities(await hello.promise);
  } finally {
    clearTimeout(timer);
    if (child?.pid && child.exitCode === null && !child.signalCode) {
      const closed = once(child, 'close');
      child.kill('SIGKILL');
      await closed;
    }
    server.close();
    rmSync(home, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  const baseline = await capture(process.argv[2] || 'codex');
  const candidate = await capture(
    process.argv[3] ||
      resolve(
        'target/core/relay-core-0.180.0-alpha.5.1' + (process.platform === 'win32' ? '.exe' : ''),
      ),
  );
  assert.deepEqual(candidate, baseline);
  console.log('ClientHello stable fields match', baseline);
}
