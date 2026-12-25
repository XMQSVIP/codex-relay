// Only loopback, no real account or upstream request. Compare capabilities
// advertised by both implementations, excluding ephemeral keys and randomness.
import { execFileSync } from 'node:child_process';
import { createSecureContext, TLSSocket } from 'node:tls';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual } from 'node:util';
import { capture, capabilities } from '../../scripts/compare-core-tls.mjs';

const executable = process.argv[2] || 'codex';
const script = fileURLToPath(new URL('run.mjs', import.meta.url));
console.log(execFileSync(executable, ['--version'], { encoding: 'utf8' }).trim());
// Startup may probe the same HTTPS listener before opening Responses.
// Accept the baseline only after verifying its method, resource and upgrade.
async function verify(socket, secureContext, websocket) {
  const tls = new TLSSocket(socket, { isServer: true, secureContext });
  tls.setTimeout(5000, () => tls.destroy());
  let head = '';
  try {
    for await (const chunk of tls) {
      head += chunk.toString('latin1');
      const end = head.indexOf('\r\n\r\n');
      if (end < 0 && head.length < 65536) continue;
      const headers = head.slice(0, end);
      const method = websocket ? 'GET' : 'POST';
      if (
        end >= 0 &&
        headers.startsWith(method + ' /v1/responses ') &&
        /\r\nupgrade:\s*websocket/i.test(headers) === websocket
      )
        return true;
      tls.end('HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n');
      return false;
    }
  } finally {
    tls.destroy();
  }
  return false;
}
const dir = mkdtempSync(join(tmpdir(), 'relay-transport-'));
try {
  const ca = join(dir, 'cert.pem');
  const output = execFileSync(
    process.execPath,
    [
      script,
      'test',
      '--lib',
      'profiles::oauth::official::tests::local_client_hello',
      '--',
      '--ignored',
      '--nocapture',
    ],
    {
      env: { ...process.env, BRIDGE_TEST_TLS_DIR: dir, CODEX_CA_CERTIFICATE: ca },
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'inherit'],
    },
  );
  const context = createSecureContext({
    cert: readFileSync(ca),
    key: readFileSync(join(dir, 'key.pem')),
  });
  for (const kind of ['http', 'ws']) {
    const line = output.split('\n').find((line) => line.startsWith('local-hello-' + kind + ' '));
    if (!line) throw new Error('missing loopback capture for ' + kind);
    const actual = capabilities(Buffer.from(line.split(' ')[1], 'hex'));
    const reference = await capture(executable, {
      websocket: kind === 'ws',
      ca,
      verify: (socket) => verify(socket, context, kind === 'ws'),
    });
    const different = Object.keys(reference).filter(
      (field) => !isDeepStrictEqual(actual[field], reference[field]),
    );
    console.log(
      kind,
      different.length
        ? 'different ClientHello fields: ' + different.join(', ')
        : 'stable ClientHello fields match',
    );
    if (different.includes('extensions')) {
      const baseline = new Map(reference.extensions);
      const observed = new Map(actual.extensions);
      for (const id of new Set([...baseline.keys(), ...observed.keys()])) {
        if (baseline.get(id) !== observed.get(id)) {
          console.log('extension', id, 'CLI', baseline.get(id), 'relay', observed.get(id));
        }
      }
    }
    if (different.length) process.exitCode = 1;
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}
