import assert from 'node:assert/strict';
import { globSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { dimensions, evaluate, plan, run } from './quality-review.mjs';

test('完整审查覆盖八个维度并独立执行三套标准检查', () => {
  const stages = plan();
  assert.deepEqual(
    stages.filter((s) => s.script).map((s) => s.script),
    ['check:rust', 'test:contracts', 'check:web'],
  );
  assert.equal(Object.keys(dimensions).length, 8);
  for (const names of Object.values(dimensions)) assert.ok(names.length >= 2);
  const names = Object.values(dimensions).flat();
  const log = names.map((name) => 'test ' + name + ' ... ok').join('\r\n');
  assert.ok(evaluate(stages[0], 0, log).ok);
  assert.equal(evaluate(stages[0], 101, log).ok, false);
  assert.equal(evaluate(stages[0], 0, log.replace(names[0], names[0] + '_renamed')).ok, false);
});

test('容量检查只允许经内存入口逐条执行指定的合成场景', () => {
  const stages = plan(true);
  assert.deepEqual(
    stages.map((s) => s.id),
    ['direct', 'mixed', 'batch', 'images-one', 'images-four', 'history'],
  );
  assert.deepEqual(stages, plan().slice(3));
  for (const { args, checks } of stages) {
    assert.deepEqual(args.slice(0, 3), ['scripts/cargo-with-memory.mjs', 'test', '--locked']);
    const [name] = checks.容量与性能;
    assert.match(
      name,
      /::measure_|^hundred_requests_with_large_history_and_concurrent_statistics$/,
    );
    assert.deepEqual(args.slice(-5), [name, '--', '--ignored', '--exact', '--show-output']);
  }
});

test('无匹配、忽略、失败与缺少真实契约断言均不能算通过', () => {
  const [, contract, , single] = plan();
  const [name] = single.checks.容量与性能;
  for (const log of [
    'running 0 tests',
    'test ' + name + ' ... ignored, synthetic',
    'test ' + name + ' ... FAILED',
  ])
    assert.equal(evaluate(single, 0, log).ok, false);
  assert.equal(evaluate(contract, 0, 'test result: ok. 1 passed').ok, false);
  assert.ok(evaluate(contract, 0, contract.checks.数据一致性[0]).ok);
});

test('浏览器只接受目标文件的成功记录，跳过和错误堆栈不能充当证据', () => {
  const web = plan()[2];
  const log = web.checks.回归保障
    .map(
      (title, i) =>
        '  \x1b[32m✓\x1b[0m   ' +
        (i + 1) +
        ' tests/' +
        (title.startsWith('批量')
          ? 'account-batch'
          : title.startsWith('audio ')
            ? 'key-usage'
            : 'delete-confirmation') +
        '.spec.ts:86:3 › ' +
        title +
        ' (627ms)',
    )
    .join('\n');
  assert.ok(evaluate(web, 0, log).ok);
  assert.equal(evaluate(web, 0, log.replace('✓', '-')).ok, false);
  assert.equal(evaluate(web, 0, log.replace('account-batch', 'other')).ok, false);
  assert.equal(evaluate(web, 0, log.replace('delete-confirmation', 'account-batch')).ok, false);
  assert.equal(evaluate(web, 0, log.replace('密钥删除', '其他操作')).ok, false);
  assert.equal(evaluate(web, 0, log.replace('key-usage', 'key-models')).ok, false);
  assert.equal(evaluate(web, 0, log.replace('✓', '✘')).ok, false);
});

test('普通失败继续收集后续结果，信号中止时不得报告完整通过', (t) => {
  t.mock.method(console, 'log', () => {});
  t.mock.method(console, 'error', () => {});
  for (const interrupted of [false, true]) {
    const dir = mkdtempSync(join(tmpdir(), 'quality-review-'));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const stages = plan(true).slice(0, 2);
    const report = run(stages, dir, (stage, path) => {
      writeFileSync(path, 'test ' + stage.checks.容量与性能[0] + ' ... ok\n');
      if (stage.id === 'direct')
        return interrupted ? { status: null, signal: 'SIGTERM' } : { status: 101 };
      return { status: 0 };
    });
    assert.equal(report.ok, false);
    assert.equal(report.results.length, interrupted ? 1 : 2);
    if (!interrupted) assert.ok(report.results[1].ok);
    assert.equal(JSON.parse(readFileSync(join(dir, 'report.json'), 'utf8')).ok, false);
  }
});

test('审查清单中的 Rust 测试函数仍在项目内，合成测量保留显式选择', () => {
  const names = new Set();
  const ignored = new Set();
  for (const file of globSync('crates/relay/{src,tests}/**/*.rs')) {
    const src = readFileSync(file, 'utf8');
    for (const [, name] of src.matchAll(/\bfn\s+(\w+)\s*\(/g)) names.add(name);
    for (const [, name] of src.matchAll(/#\[ignore[^\n]*\]\s*(?:async\s+)?fn\s+(\w+)\s*\(/g))
      ignored.add(name);
  }
  for (const name of Object.values(dimensions).flat())
    assert.ok(names.has(name.split('::').at(-1)), name);
  for (const stage of plan(true)) {
    const [name] = stage.checks.容量与性能;
    assert.ok(ignored.has(name.split('::').at(-1)), name);
  }
});
