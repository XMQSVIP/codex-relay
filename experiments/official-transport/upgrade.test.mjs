import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { manifest, modelFlags, release, upgrade } from './upgrade.mjs';

const files = [
  'Cargo.toml',
  'Cargo.lock',
  'crates/relay/src/profiles/oauth/official/original_models.rs',
  'experiments/official-transport/upstream.json',
];
function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'relay-upgrade-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const file of files) {
    mkdirSync(dirname(join(dir, file)), { recursive: true });
    writeFileSync(join(dir, file), 'old');
  }
  return dir;
}
const contents = (dir) => files.map((file) => readFileSync(join(dir, file), 'utf8'));
function prepare(stage) {
  for (const file of files) writeFileSync(join(stage, file), 'new');
}

test('upgrade applies all verified files together and repeated runs have no diff', (t) => {
  const dir = fixture(t);
  assert.deepEqual(
    upgrade(dir, {}, (stage) => {
      prepare(stage);
      assert.deepEqual(
        contents(dir),
        files.map(() => 'old'),
      );
    }),
    files,
  );
  assert.deepEqual(
    contents(dir),
    files.map(() => 'new'),
  );
  assert.deepEqual(upgrade(dir, {}, prepare), []);
  assert.deepEqual(readdirSync(join(dir, 'target')), []);
});

test('failed fetch, compatibility checks and failed replacements retain original pins', (t) => {
  const dir = fixture(t);
  for (const phase of ['fetch', 'test']) {
    assert.throws(
      () =>
        upgrade(dir, {}, (stage) => {
          if (phase === 'test') prepare(stage);
          throw new Error(phase);
        }),
      new RegExp(phase),
    );
    assert.deepEqual(
      contents(dir),
      files.map(() => 'old'),
    );
  }
  for (const file of files) {
    assert.throws(
      () =>
        upgrade(dir, {}, prepare, (src, dest) => {
          if (dest === join(dir, file)) throw new Error('write');
          renameSync(src, dest);
        }),
      /write/,
    );
    assert.deepEqual(
      contents(dir),
      files.map(() => 'old'),
    );
  }
});

test('a concurrent writer cannot replace or unlock another upgrade', (t) => {
  const dir = fixture(t);
  const lock = join(dir, 'target', 'codex-upgrade.lock');
  mkdirSync(lock, { recursive: true });
  assert.throws(() => upgrade(dir, {}, prepare), { code: 'EEXIST' });
  assert.deepEqual(
    contents(dir),
    files.map(() => 'old'),
  );
  assert.deepEqual(readdirSync(join(dir, 'target')), ['codex-upgrade.lock']);
});

test('edits made while testing are never overwritten', (t) => {
  const dir = fixture(t);
  assert.throws(
    () =>
      upgrade(dir, {}, (stage) => {
        prepare(stage);
        writeFileSync(join(dir, 'Cargo.lock'), 'edited');
      }),
    /本地改动/,
  );
  assert.deepEqual(contents(dir), ['old', 'edited', 'old', 'old']);
});

test('only known Git dependencies are updated and missing fork pins fail closed', () => {
  const current = readFileSync(new URL('../../Cargo.toml', import.meta.url), 'utf8');
  const next = 'a'.repeat(40);
  const upstream = current.replace(/rev = "[a-f0-9]{40}"/g, 'rev = "' + next + '"');
  assert.equal(manifest(current, next, upstream), upstream);
  assert.throws(
    () => manifest(current, next, upstream.replaceAll('openai-oss-forks', 'other')),
    /WebSocket/,
  );
  assert.throws(() => release('latest;exit'), /无效/);
});

test('model catalog contains only validated names and capability flags', () => {
  const entry = { slug: 'model-1', use_responses_lite: true, prompt: 'private' };
  assert.equal(modelFlags([entry]), '&[\n    ("model-1", true, false),\n]\n');
  assert.equal(
    modelFlags([{ ...entry, supports_reasoning_effort_updates: true }]),
    '&[\n    ("model-1", true, true),\n]\n',
  );
  assert.throws(() => modelFlags([{ ...entry, supports_reasoning_effort_updates: 1 }]), /格式/);
  assert.throws(() => modelFlags([{ ...entry, slug: 'unsafe"' }]), /格式/);
  assert.throws(() => modelFlags([entry, entry]), /格式/);
  assert.throws(() => modelFlags([]), /缺少/);
});
