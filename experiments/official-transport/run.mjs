import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { compatibilityTests } from './compatibility.mjs';

const here = fileURLToPath(new URL('.', import.meta.url));
const root = join(here, '../..');
const [action = 'build', ...args] = process.argv.slice(2);
if (!['build', 'test', 'check', 'portable', 'start'].includes(action))
  throw new Error('支持 build、check、test、portable 或 start。升级请运行 pnpm upgrade:codex');
const start = action === 'start';
const portable = action === 'portable' || start;
if (action === 'test' && !args.length) args.push('--lib', '--', ...compatibilityTests);
const cargo = start
  ? ['run', '--release', '--locked', '--', 'serve', ...args]
  : portable
    ? ['build', '--release', '--locked', ...args]
    : [action, '--locked', ...args];
execFileSync(process.execPath, [join(root, 'scripts/cargo-with-memory.mjs'), ...cargo], {
  cwd: root,
  stdio: 'inherit',
  env: {
    ...process.env,
    CARGO_NET_GIT_FETCH_WITH_CLI: process.env.CARGO_NET_GIT_FETCH_WITH_CLI ?? 'true',
    CARGO_TARGET_DIR: join(root, 'target'),
  },
});
