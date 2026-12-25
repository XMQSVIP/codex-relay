import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

// openai/codex at 60f833706f78dd3b923817d27484e6c6b1d79684.
const version = '0.180.0-alpha.5.1';
const digest = '6531ad0b62fe402b98ccdee74a2ddc7fa4e012ac72dee0f8d57fc91dd89047b4';
const root = fileURLToPath(new URL('../', import.meta.url));
const dir = join(root, 'target/core');
const archive = join(dir, 'codex-' + version + '.tar.gz');
const cwd = join(dir, 'codex-rust-v' + version, 'codex-rs');
const src = join(cwd, 'app-server/src');
mkdirSync(dir, { recursive: true });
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
if (createHash('sha256').update(readFileSync(archive)).digest('hex') !== digest) {
  throw new Error('Codex 源码校验失败，请核对 ' + archive);
}
execFileSync('tar', ['-xzf', archive, '-C', dir]);
// The release tag bumps workspace.package.version but leaves the workspace
// entries at 0.0.0 in Cargo.lock. Keep every external source and checksum.
const lock = join(cwd, 'Cargo.lock');
const updated = readFileSync(lock, 'utf8').replaceAll(
  'version = "0.0.0"',
  'version = "' + version + '"',
);
if (
  createHash('sha256').update(updated).digest('hex') !==
  '865d4ab1e6c256759c66296455a975c7f22c86dfba7864bdda449fd07f762973'
) {
  throw new Error('Codex 锁文件不匹配');
}
writeFileSync(lock, updated);
copyFileSync(join(root, 'crates/core-worker/main.rs'), join(src, 'main.rs'));
copyFileSync(join(root, 'crates/core-worker/worker.rs'), join(src, 'relay_worker.rs'));
// Reuse the official CLI catalog logic, including user overrides and managed auth.
const cli = readFileSync(join(cwd, 'cli/src/main.rs'), 'utf8');
const start = cli.indexOf('async fn run_debug_models_command(');
const end = cli.indexOf('async fn run_debug_clear_memories_command(', start);
if (start < 0 || end <= start) throw new Error('找不到官方模型目录入口');
writeFileSync(join(src, 'relay_models.rs'), cli.slice(start, end));
const modulePath = join(src, 'in_process.rs');
// Backpressure instead of dropping streamed text when the relay is busy.
const source = readFileSync(modulePath, 'utf8').replace(
  'if server_notification_requires_delivery(',
  'if event_tx.capacity() == 0 || server_notification_requires_delivery(',
);
writeFileSync(modulePath, source + '\n#[path = "relay_worker.rs"]\npub mod relay_worker;\n');
const target = join(dir, 'build');
execFileSync(
  process.execPath,
  [
    join(root, 'scripts/cargo-with-memory.mjs'),
    'build',
    '--locked',
    '-p',
    'codex-app-server',
    '--bin',
    'codex-app-server',
  ],
  {
    cwd,
    stdio: 'inherit',
    env: {
      ...process.env,
      CARGO_TARGET_DIR: target,
      CARGO_PROFILE_DEV_DEBUG: '0',
      CARGO_INCREMENTAL: '0',
    },
  },
);
const ext = process.platform === 'win32' ? '.exe' : '';
const out = join(dir, 'relay-core-' + version + ext);
copyFileSync(join(target, 'debug', 'codex-app-server' + ext), out + '.new');
renameSync(out + '.new', out);
console.log(out);
