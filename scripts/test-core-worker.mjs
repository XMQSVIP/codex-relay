// Exercise the real relay installation probe in an isolated working directory.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const ext = process.platform === 'win32' ? '.exe' : '';
const worker = resolve(
  process.argv[2] || join(root, 'target/core/relay-core-0.180.0-alpha.5.1' + ext),
);
const dir = mkdtempSync(join(tmpdir(), 'relay-core-test-'));
const cargo = (args, env = process.env) =>
  execFileSync(process.execPath, [join(root, 'scripts/cargo-with-memory.mjs'), ...args], {
    cwd: root,
    stdio: 'inherit',
    env,
  });
try {
  cargo(['build', '--locked', '--bin', 'codex-relay']);
  const target = resolve(root, process.env.CARGO_TARGET_DIR || 'target');
  execFileSync(join(target, 'debug', 'codex-relay' + ext), ['prepare', '--codex-path', worker], {
    cwd: dir,
    stdio: ['ignore', 'ignore', 'inherit'],
  });
  cargo(
    [
      'test',
      '--locked',
      '--test',
      'native_direct',
      '--test',
      'native_responses',
      '--test',
      'native_cancellation',
      '--',
      '--ignored',
      '--test-threads=1',
    ],
    {
      ...process.env,
      BRIDGE_NATIVE_INSTALLATION: join(dir, '.cache/launch-config.json'),
      BRIDGE_NATIVE_CATALOG: undefined,
    },
  );
} finally {
  rmSync(dir, { recursive: true, force: true });
}
