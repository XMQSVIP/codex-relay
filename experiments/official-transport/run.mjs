// Disposable build overlay. Never edit the user's Cargo workspace or installation.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = fileURLToPath(new URL('.', import.meta.url));
const root = join(here, '../..');
const output = join(root, 'target/official-transport');
const project = join(output, 'project');
const relay = join(project, 'crates/relay');
const version = '0.180.0-alpha.5.1';
const archive = join(output, 'codex.tar.gz');
const checksum = '6531ad0b62fe402b98ccdee74a2ddc7fa4e012ac72dee0f8d57fc91dd89047b4';
const [action = 'build', ...args] = process.argv.slice(2);
if (!['build', 'test', 'check', 'refresh-lock'].includes(action))
  throw new Error('支持 build、check、test 或 refresh-lock');
const refresh = action === 'refresh-lock';
if (refresh && args.length) throw new Error('refresh-lock 不接受其他参数');
mkdirSync(output, { recursive: true });
if (!existsSync(archive)) {
  execFileSync(
    'curl',
    [
      '-fL',
      '--retry',
      '3',
      '-o',
      archive + '.part',
      'https://codeload.github.com/openai/codex/tar.gz/refs/tags/rust-v' + version,
    ],
    { stdio: 'inherit' },
  );
  renameSync(archive + '.part', archive);
}
if (createHash('sha256').update(readFileSync(archive)).digest('hex') !== checksum)
  throw new Error('官方源码校验失败');
execFileSync('tar', ['-xzf', archive, '-C', output]);
// Refresh only the generated inputs, including removed files. Cargo artifacts stay cached.
mkdirSync(relay, { recursive: true });
for (const input of ['src', 'modeltrace', 'tests', 'examples', 'Cargo.toml']) {
  rmSync(join(relay, input), { recursive: true, force: true });
  cpSync(join(root, 'crates/relay', input), join(relay, input), {
    recursive: true,
    preserveTimestamps: true,
  });
}
copyFileSync(join(root, 'Cargo.toml'), join(project, 'Cargo.toml'));
const lock = join(here, 'Cargo.lock');
copyFileSync(refresh ? join(root, 'Cargo.lock') : lock, join(project, 'Cargo.lock'));
const manifest = join(relay, 'Cargo.toml');
writeFileSync(
  manifest,
  readFileSync(manifest, 'utf8') +
    '\n[dependencies.codex-client]\npath = "../../../codex-rust-v' +
    version +
    '/codex-rs/codex-client"\n',
);
// Prevent Git from discovering the outer repository and skipping paths below target/.
execFileSync('git', ['apply', join(here, 'hook.patch')], {
  cwd: project,
  stdio: 'inherit',
  env: { ...process.env, GIT_CEILING_DIRECTORIES: output },
});
if (!readFileSync(join(relay, 'src/profiles/direct.rs'), 'utf8').includes('official::execute('))
  throw new Error('实验入口未接入');
cpSync(join(here, 'src'), join(relay, 'src/profiles/oauth/official'), { recursive: true });
if (action === 'test' && !args.length) args.push('--lib', 'profiles::oauth::official::');
const cargo = refresh ? ['check', '--lib'] : [action, '--locked', ...args];
execFileSync(process.execPath, [join(root, 'scripts/cargo-with-memory.mjs'), ...cargo], {
  cwd: project,
  stdio: 'inherit',
  env: {
    ...process.env,
    CARGO_TARGET_DIR: join(output, 'build'),
    BRIDGE_OFFICIAL_BUILD_VERSION: version,
  },
});
if (refresh) copyFileSync(join(project, 'Cargo.lock'), lock);
