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
const { version, checksum } = JSON.parse(readFileSync(join(here, 'upstream.json'), 'utf8'));
const archive = join(output, 'codex-' + version + '.tar.gz');
const previous = join(output, 'codex.tar.gz');
function verified(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex') === checksum;
}
const [action = 'build', ...args] = process.argv.slice(2);
if (!['build', 'test', 'check', 'portable', 'start', 'refresh-lock'].includes(action))
  throw new Error('支持 build、check、test、portable、start 或 refresh-lock');
const start = action === 'start';
const portable = action === 'portable' || start;
const refresh = action === 'refresh-lock';
if (refresh && args.length) throw new Error('refresh-lock 不接受其他参数');
mkdirSync(output, { recursive: true });
if (!existsSync(archive) && existsSync(previous) && verified(previous))
  copyFileSync(previous, archive);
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
  if (!verified(archive + '.part')) throw new Error('官方源码校验失败');
  renameSync(archive + '.part', archive);
} else if (!verified(archive)) throw new Error('官方源码缓存校验失败：' + archive);
// Windows tar may lack permission to create this unused Linux-only symlink.
const exclude = process.platform === 'win32' ? ['--exclude=*/vendor/bubblewrap/LICENSE'] : [];
execFileSync('tar', ['-xzf', archive, ...exclude, '-C', output]);
const upstream = join(output, 'codex-rust-v' + version, 'codex-rs');
function applyOverlay(directory, patch) {
  execFileSync('git', ['apply', join(here, patch)], {
    cwd: directory,
    stdio: 'inherit',
    env: { ...process.env, GIT_CEILING_DIRECTORIES: output },
  });
}
applyOverlay(upstream, 'connector.patch');
// Visibility only: use the exact pinned image limits and audio probe without
// asking the upstream utilities to decode previously verified data twice.
applyOverlay(upstream, 'media.patch');
// Refresh only the generated inputs, including removed files. Cargo artifacts stay cached.
mkdirSync(relay, { recursive: true });
for (const input of ['src', 'modeltrace', 'tests', 'examples', 'Cargo.toml']) {
  rmSync(join(relay, input), { recursive: true, force: true });
  cpSync(join(root, 'crates/relay', input), join(relay, input), {
    recursive: true,
    preserveTimestamps: true,
  });
}
// Cargo ignores [patch] in dependency workspaces. Reuse the verified archive's two WS pins.
const forks = readFileSync(join(upstream, 'Cargo.toml'), 'utf8')
  .split('[patch.crates-io]')[1]
  .split('\n[')[0]
  .split('\n')
  .filter((line) => /^(tokio-)?tungstenite = .*git = /.test(line));
if (forks.length !== 2) throw new Error('官方 WebSocket 依赖已变化');
writeFileSync(
  join(project, 'Cargo.toml'),
  readFileSync(join(root, 'Cargo.toml'), 'utf8') +
    '\n[patch.crates-io]\n' +
    forks.join('\n') +
    '\n',
);
const lock = join(here, 'Cargo.lock');
// A release-only relay version bump does not change the locked transport graph.
const mainLock = readFileSync(join(root, 'Cargo.lock'), 'utf8');
const relayVersion = /name = "codex-relay"\r?\nversion = "[^"]+"/;
const current = mainLock.match(relayVersion)?.[0];
if (!current) throw new Error('找不到中转站版本');
writeFileSync(
  join(project, 'Cargo.lock'),
  refresh ? mainLock : readFileSync(lock, 'utf8').replace(relayVersion, current),
);
const manifest = join(relay, 'Cargo.toml');
const libraries = {
  'codex-api': 'codex-api',
  'codex-attachment-store': 'attachment-store',
  'codex-utils-audio': 'utils/audio',
  'codex-utils-image': 'utils/image',
  'codex-client': 'codex-client',
  'codex-protocol': 'protocol',
  'codex-websocket-client': 'websocket-client',
};
writeFileSync(
  manifest,
  readFileSync(manifest, 'utf8') +
    '\n[dependencies.zip]\nversion = "9.9"\ndefault-features = false\nfeatures = ["deflate-flate2-zlib-rs"]\n' +
    '\n[dependencies.pdf-extract]\nversion = "0.12.1"\n' +
    '\n[dependencies.calamine]\nversion = "0.41"\n' +
    Object.entries(libraries)
      .map(
        ([name, dir]) =>
          '\n[dependencies.' +
          name +
          ']\npath = "../../../codex-rust-v' +
          version +
          '/codex-rs/' +
          dir +
          '"\n',
      )
      .join('') +
    '\n[dependencies.codex-ws]\npackage = "tokio-tungstenite"\nversion = "=0.28.0"\n' +
    '\n[target.\'cfg(target_os = "linux")\'.dependencies]\nnative-tls = { version = "0.2", features = ["vendored"] }\n',
);
applyOverlay(project, 'hook.patch');
applyOverlay(project, 'features.patch');
applyOverlay(project, 'accounts.patch');
copyFileSync(join(here, 'login.rs'), join(relay, 'src/profiles/login/official.rs'));
if (!readFileSync(join(relay, 'src/profiles/direct.rs'), 'utf8').includes('official::execute('))
  throw new Error('实验入口未接入');
copyFileSync(join(here, 'documents.rs'), join(relay, 'src/documents.rs'));
cpSync(join(here, 'src'), join(relay, 'src/profiles/oauth/official'), { recursive: true });
// Only ship model capability flags. Never embed model prompts or the agent runtime.
const models = JSON.parse(
  readFileSync(join(upstream, 'models-manager/models.json'), 'utf8'),
).models;
const originals = models.filter((m) => m.use_responses_lite || m.supports_image_detail_original);
if (
  !originals.length ||
  originals.some(
    (m) => !/^[a-zA-Z0-9._-]+$/.test(m.slug) || typeof m.use_responses_lite !== 'boolean',
  )
)
  throw new Error('官方图片模型目录格式已变化');
writeFileSync(
  join(relay, 'src/profiles/oauth/official/original_models.rs'),
  '&[' + originals.map((m) => `("${m.slug}", ${m.use_responses_lite})`).join(',') + ']',
);
if (action === 'test' && !args.length)
  args.push(
    '--lib',
    '--',
    'profiles::oauth::official::',
    'profiles::login::official::',
    'documents::',
    'attachments::',
    'media::verified::',
  );
const cargo = start
  ? [
      'run',
      '--release',
      '--locked',
      '--manifest-path',
      join(project, 'Cargo.toml'),
      '--',
      'serve',
      ...args,
    ]
  : refresh
    ? ['check', '--lib']
    : portable
      ? ['build', '--release', '--locked', ...args]
      : [action, '--locked', ...args];
execFileSync(process.execPath, [join(root, 'scripts/cargo-with-memory.mjs'), ...cargo], {
  cwd: start ? root : project,
  stdio: 'inherit',
  env: {
    ...process.env,
    CARGO_NET_GIT_FETCH_WITH_CLI: process.env.CARGO_NET_GIT_FETCH_WITH_CLI ?? 'true',
    CARGO_TARGET_DIR: portable ? join(root, 'target') : join(output, 'build'),
    BRIDGE_OFFICIAL_BUILD_VERSION: version,
  },
});
if (refresh) copyFileSync(join(project, 'Cargo.lock'), lock);
