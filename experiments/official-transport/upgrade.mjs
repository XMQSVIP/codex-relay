import { execFileSync } from 'node:child_process';
import {
  cpSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { compatibilityTests } from './compatibility.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const repository = 'https://github.com/openai/codex.git';
const pin = 'experiments/official-transport/upstream.json';
const flags = 'crates/relay/src/profiles/oauth/official/original_models.rs';
const files = ['Cargo.toml', 'Cargo.lock', flags, pin];
const forks = {
  'tokio-tungstenite': 'https://github.com/openai-oss-forks/tokio-tungstenite',
  tungstenite: 'https://github.com/openai-oss-forks/tungstenite-rs',
};
const read = (dir, file) => readFileSync(join(dir, file), 'utf8');
const env = {
  ...process.env,
  CARGO_NET_GIT_FETCH_WITH_CLI: process.env.CARGO_NET_GIT_FETCH_WITH_CLI ?? 'true',
};
function output(command, args, cwd = root) {
  return execFileSync(command, args, {
    cwd,
    env,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
    maxBuffer: 32 * 1024 ** 2,
  });
}
function download(url) {
  return output('curl', ['-fsSL', '--compressed', '--retry', '2', '--max-time', '90', url]);
}

export function release(version) {
  if (version === undefined) {
    const latest = JSON.parse(
      download('https://api.github.com/repos/openai/codex/releases/latest'),
    );
    if (!/^rust-v\d+\.\d+\.\d+$/.test(latest.tag_name) || latest.prerelease || latest.draft)
      throw new Error('无法识别官方稳定版');
    version = latest.tag_name.slice(6);
  }
  if (!/^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$/.test(version)) throw new Error('无效的 Codex 版本号');
  const tag = 'refs/tags/rust-v' + version;
  const refs = new Map(
    output('git', ['ls-remote', '--exit-code', repository, tag, tag + '^{}'])
      .trim()
      .split('\n')
      .map((line) => line.trim().split(/\s+/).reverse()),
  );
  const revision = refs.get(tag + '^{}') ?? refs.get(tag);
  if (!/^[0-9a-f]{40}$/.test(revision)) throw new Error('无法解析官方标签 ' + tag);
  return { version, revision };
}

// Only replace immutable commit IDs at known dependency locations. Never import
// arbitrary Cargo configuration or execute scripts from the remote manifest.
export function manifest(current, revision, upstream) {
  const section = upstream.split('[patch.crates-io]')[1]?.split(/\n\[/)[0] ?? '';
  const revisions = new Map([[repository, revision]]);
  for (const [name, url] of Object.entries(forks)) {
    const line = section.split('\n').find((line) => line.startsWith(name + ' = '));
    const sha = line?.match(/rev\s*=\s*"([0-9a-f]{40})"/)?.[1];
    if (!sha || !line.includes('"' + url + '"'))
      throw new Error('官方 WebSocket 依赖已变化 ' + name);
    revisions.set(url, sha);
  }
  const remaining = new Set(revisions.keys());
  const next = current.replace(/(git = "([^"]+)", rev = ")[0-9a-f]{40}"/g, (line, prefix, url) => {
    if (!revisions.has(url)) return line;
    remaining.delete(url);
    return prefix + revisions.get(url) + '"';
  });
  if (remaining.size) throw new Error('工作区依赖定义不完整');
  return next;
}

export function modelFlags(models) {
  const flags = new Map();
  for (const m of models) {
    if (!m.use_responses_lite && !m.supports_image_detail_original) continue;
    if (
      typeof m.slug !== 'string' ||
      !/^[a-zA-Z0-9._-]+$/.test(m.slug) ||
      typeof m.use_responses_lite !== 'boolean' ||
      (m.supports_reasoning_effort_updates != null &&
        typeof m.supports_reasoning_effort_updates !== 'boolean') ||
      flags.has(m.slug)
    )
      throw new Error('官方图片能力目录格式已变化');
    flags.set(m.slug, [m.use_responses_lite, m.supports_reasoning_effort_updates === true]);
  }
  if (!flags.size) throw new Error('缺少官方图片能力');
  return (
    '&[\n' +
    [...flags]
      .map(([name, values]) => '    ("' + name + '", ' + values.join(', ') + '),\n')
      .join('') +
    ']\n'
  );
}

function validate(stage, candidate) {
  const { version, revision } = candidate;
  const upstream = download(
    'https://raw.githubusercontent.com/openai/codex/' + revision + '/codex-rs/Cargo.toml',
  );
  writeFileSync(join(stage, 'Cargo.toml'), manifest(read(stage, 'Cargo.toml'), revision, upstream));
  writeFileSync(join(stage, pin), JSON.stringify(candidate, null, 2) + '\n');
  const host = output('rustc', ['-vV']).match(/^host: (\S+)/m)?.[1];
  if (!host) throw new Error('无法确定 Rust 主机平台');
  const metadata = JSON.parse(
    output('cargo', ['metadata', '--format-version', '1', '--filter-platform', host], stage),
  );
  const api = metadata.packages.find((p) => p.name === 'codex-api');
  const source = 'git+' + repository + '?rev=' + revision + '#' + revision;
  if (
    api?.version !== version ||
    api.source !== source ||
    metadata.packages.some((p) => p.source?.startsWith('git+' + repository) && p.source !== source)
  )
    throw new Error('Cargo 解析的 Codex 版本或提交与候选版本不符');
  const checkout = resolve(dirname(api.manifest_path), '..');
  const { models } = JSON.parse(read(checkout, 'models-manager/models.json'));
  writeFileSync(join(stage, flags), modelFlags(models));
  const script = join(root, 'scripts/cargo-with-memory.mjs');
  // Share dependency artifacts only. Tests never replace the release executable.
  execFileSync(
    process.execPath,
    [
      script,
      'test',
      '--locked',
      '--lib',
      '--bin',
      'codex-relay',
      '--',
      ...compatibilityTests,
      'profiles::transport::',
      'operations::admission::',
    ],
    {
      cwd: stage,
      stdio: 'inherit',
      env: { ...env, CARGO_TARGET_DIR: join(root, 'target'), CARGO_INCREMENTAL: '0' },
    },
  );
}

// Keep candidate files on the same volume. Failed tests never touch the original
// files. If a replacement fails, restore the files already replaced in reverse order.
export function upgrade(workspace, candidate, check = validate, replace = renameSync) {
  const target = join(workspace, 'target');
  mkdirSync(target, { recursive: true });
  const stage = mkdtempSync(join(target, 'codex-upgrade-'));
  const lock = join(target, 'codex-upgrade.lock');
  let promoting = false;
  let keepBackup = false;
  const original = new Map();
  const changed = [];
  try {
    for (const file of files) original.set(file, read(workspace, file));
    for (const path of ['Cargo.toml', 'Cargo.lock', 'crates/relay', pin])
      cpSync(join(workspace, path), join(stage, path), { recursive: true });
    check(stage, candidate);
    // Serialize only the final comparison and replacement, never network or test work.
    mkdirSync(lock);
    promoting = true;
    for (const [file, before] of original) {
      if (read(workspace, file) !== before)
        throw new Error('升级期间文件已修改，保留本地改动 ' + file);
      writeFileSync(join(stage, 'before-' + files.indexOf(file)), before);
    }
    for (const [file, before] of original) {
      if (read(stage, file) === before) continue;
      replace(join(stage, file), join(workspace, file));
      changed.push(file);
    }
    return changed;
  } catch (error) {
    for (const file of changed.reverse()) {
      try {
        renameSync(join(stage, 'before-' + files.indexOf(file)), join(workspace, file));
      } catch (restoreError) {
        keepBackup = true;
        console.error('无法还原', file, '备份保留在', stage, restoreError.message);
      }
    }
    throw error;
  } finally {
    if (promoting) rmSync(lock, { recursive: true });
    if (!keepBackup) rmSync(stage, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  try {
    if (process.argv.length > 3) throw new Error('用法 pnpm upgrade:codex [版本号]');
    const candidate = release(process.argv[2]);
    console.log('正在验证 Codex', candidate.version, candidate.revision);
    const changed = upgrade(root, candidate);
    console.log(
      changed.length ? '验证通过，已更新 ' + changed.join(', ') : '验证通过，已是所选版本。',
    );
  } catch (error) {
    console.error('Codex 升级失败', error.message);
    process.exitCode = 1;
  }
}
