import { test, expect } from '@playwright/test';
import { mockConsole, nativeId } from './fixtures';

test('manual probes select the model, remain visible after closing and can be cancelled', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].active = state.data.operations.accounts[0].maxConcurrency;
  state.data.operations.active = state.data.operations.globalLimit;
  state.data.operations.modelTrace.schedule.reasoningEffort = 'xhigh';
  await page.goto('/?view=accounts');
  const probe = page.getByRole('button', { name: '降智检测：本机 Codex' });
  await probe.click();
  const modal = page.getByRole('dialog');
  await expect(modal).toContainText('消耗上游额度');
  await expect(modal).toContainText('推理等级：xhigh');
  expect(state.writes).toHaveLength(0);
  await modal.getByRole('combobox').selectOption('gpt-5.4');
  await modal.getByRole('button', { name: '开始检测' }).click();
  await expect(modal).toContainText('第 1 / 3 题');
  await modal.getByRole('button', { name: '关闭窗口' }).click();
  await expect(probe).toContainText('检测中 1/3');
  await probe.click();
  await modal.getByRole('button', { name: '取消检测' }).click();
  await expect(modal.getByRole('button', { name: '开始检测' })).toBeEnabled();
  expect(state.writes).toEqual([
    { path: '/accounts/' + nativeId + '/model-trace', body: { model: 'gpt-5.4' } },
    { path: '/accounts/' + nativeId + '/model-trace/cancel', body: {} },
  ]);
});

function mismatchedTrace() {
  return {
    model: 'gpt-6.3-astra',
    reasoningEffort: 'high' as const,
    checkedAt: Date.now(),
    automatic: true,
    revision: 'a'.repeat(40),
    errorCode: null,
    score: {
      accepted: 'gpt-5.6-luna',
      probability: 0.98,
      targetProbability: 0.01,
      unknownProbability: 0.01,
      valid: 3,
    },
  };
}

test('account navigation warns only for enabled accounts with unresolved mismatches', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  const policy = state.data.operations.accounts[0];
  const mismatch = mismatchedTrace();
  policy.modelTrace!.report = { latest: mismatch, warnings: [mismatch] };
  await page.goto('/?view=settings&tab=security');
  const link = page.getByRole('link', { name: /账户管理/ });
  const warning = link.getByRole('img', { name: '有已启用的账户疑似降智' });
  await expect(warning).toBeVisible();
  await expect(link.locator('.nav-count')).toHaveText('3');
  policy.enabled = false;
  await page.clock.fastForward(5000);
  await expect(warning).toHaveCount(0);
  policy.enabled = true;
  await page.clock.fastForward(5000);
  await expect(warning).toBeVisible();
  await link.click();
  await expect(page.locator('#account-' + nativeId)).toBeVisible();
  await expect(warning).toBeVisible();
  policy.modelTrace!.report = null;
  await page.clock.fastForward(5000);
  await expect(warning).toHaveCount(0);
});

test('a warning stays schedulable, counts once and survives a failed retest', async ({ page }) => {
  const state = await mockConsole(page);
  const policy = state.data.operations.accounts[0];
  const mismatch = mismatchedTrace();
  policy.modelTrace!.report = { latest: mismatch, warnings: [mismatch] };
  await page.setViewportSize({ width: 375, height: 780 });
  await page.goto('/?view=accounts');
  const row = page.locator('#account-' + nativeId);
  const access = row.locator('.account-runtime-cell');
  await expect(access).toContainText('可调度');
  await expect(access.getByRole('button', { name: /疑似降智/ })).toHaveText('疑似降智');
  await page.getByRole('button', { name: '异常账户 1' }).click();
  await expect(page.locator('.account-console-row')).toHaveCount(1);
  await row.getByRole('button', { name: /疑似降智/ }).click();
  const modal = page.getByRole('dialog');
  await expect(modal).toContainText('gpt-5.6-luna（98.0%）');
  expect(await modal.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBeTruthy();
  policy.modelTrace!.report.latest = { ...mismatch, score: null, errorCode: 'UPSTREAM_TIMEOUT' };
  await page.reload();
  await row.getByRole('button', { name: /疑似降智/ }).click();
  await expect(modal).toContainText('检测失败');
  await expect(modal).toContainText('gpt-6.3-astra → gpt-5.6-luna');
  policy.modelTrace!.report = {
    latest: { ...mismatch, score: { ...mismatch.score, accepted: mismatch.model } },
    warnings: [],
  };
  await page.reload();
  await expect(page.getByRole('button', { name: '异常账户 0' })).toBeVisible();
  await expect(row).toHaveCount(0);
  await page.setViewportSize({ width: 1920, height: 1000 });
  await page.goto('/?view=accounts');
  const match = access.getByRole('button', { name: /未降智/ });
  await expect(match).toHaveText('未降智');
  await expect(row.locator('.account-identity')).not.toContainText('未降智');
  await match.click();
  await expect(modal).toContainText('最近结果 · 未降智');
  await expect(modal).toContainText('推理等级 high');
});

test('startup and timed probes default on, validate the interval and can be disabled', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const toggle = page.getByLabel('定时自动检测');
  const skip = page.getByLabel('自动跳过降智账户');
  const save = page.getByRole('button', { name: '保存更改' });
  await expect(toggle).toBeChecked();
  await expect(skip).not.toBeChecked();
  await expect(page.getByLabel('检测间隔（小时）')).toHaveValue('24');
  const cost = page.getByText('每轮依次发送 3 个请求，消耗上游额度。', { exact: true });
  await expect(cost).toBeHidden();
  await page.getByRole('button', { name: '模型降智检测说明' }).click();
  const help = page.getByRole('note', { name: '模型降智检测' });
  await expect(help.locator(cost)).toBeVisible();
  await expect(help).toContainText(
    /每次账户启动成功会自动检测一次.*检测不占用账户或全局推理并发名额，满载时也可运行/,
  );
  await page.keyboard.press('Escape');
  await expect(cost).toBeHidden();
  await page.getByLabel('定时检测模型').selectOption('gpt-5.4');
  const effort = page.getByLabel('推理等级');
  await expect(effort).toHaveValue('low');
  expect(
    await effort
      .locator('option')
      .evaluateAll((options) => options.map((o) => o.getAttribute('value'))),
  ).toEqual(['', 'low', 'medium', 'high', 'xhigh', 'max']);
  await effort.selectOption('xhigh');
  const hours = page.getByLabel('检测间隔（小时）');
  await hours.fill('0');
  await expect(save).toBeDisabled();
  await hours.fill('6');
  await save.click();
  await expect
    .poll(() => state.writes)
    .toEqual([
      {
        path: '/settings/connection',
        body: {
          revision: 1,
          autoUpdate: true,
          schedule: { enabled: true, intervalHours: 6, model: 'gpt-5.4', reasoningEffort: 'xhigh' },
        },
      },
    ]);
  await page.reload();
  await expect(toggle).toBeChecked();
  await expect(hours).toHaveValue('6');
  await expect(effort).toHaveValue('xhigh');
  await toggle.uncheck();
  await save.click();
  await expect.poll(() => state.data.operations.modelTrace.schedule.enabled).toBe(false);
  await page.reload();
  await expect(toggle).not.toBeChecked();
  await expect(skip).not.toBeChecked();
  await expect(effort).toHaveValue('xhigh');
  await effort.selectOption('');
  await save.click();
  await expect.poll(() => state.data.operations.modelTrace.schedule.reasoningEffort).toBeNull();
  await expect(page.getByLabel('自动更新算法、题目和指纹库')).toBeChecked();
  await skip.check();
  await save.click();
  await expect.poll(() => state.data.operations.modelTrace.skipDegraded).toBe(true);
  await page.reload();
  await expect(skip).toBeChecked();
  await skip.uncheck();
  await save.click();
  await expect.poll(() => state.data.operations.modelTrace.skipDegraded).toBe(false);
});

test('updates can check, install and restore without enabling paid probes', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.modelTrace.schedule.enabled = false;
  await page.setViewportSize({ width: 375, height: 780 });
  await page.goto('/?view=settings');
  const settings = page.getByRole('region', { name: '模型降智检测' });
  const panel = settings.getByRole('region', { name: 'ModelTrace 更新' });
  const auto = settings.getByLabel('自动更新算法、题目和指纹库');
  const restore = panel.getByRole('button', { name: '恢复内置版本' });
  await expect(auto).toBeChecked();
  await expect(restore).toBeDisabled();
  await expect(panel).toContainText('内置版本');
  await panel.getByRole('button', { name: '检查更新' }).click();
  await expect(panel).toContainText('发现新版本 bbbbbbbb');
  await expect(restore).toBeDisabled();
  await panel.getByRole('button', { name: '立即更新' }).click();
  await expect(panel).toContainText('在线版本');
  await expect(panel).toContainText('恢复内置版本会关闭自动更新');
  expect(await panel.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBeTruthy();
  await restore.click();
  await expect(auto).not.toBeChecked();
  await expect(panel).toContainText('内置版本');
  await expect(settings.getByLabel('定时自动检测')).not.toBeChecked();
  expect(state.writes).toEqual(
    ['check', 'update', 'restore'].map((action) => ({
      path: '/settings/model-trace/update',
      body: { revision: 1, action },
    })),
  );
  await auto.check();
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect.poll(() => state.data.operations.modelTrace.autoUpdate).toBe(true);
  expect(state.data.operations.modelTrace.schedule.enabled).toBe(false);
});

test('updater progress blocks duplicate actions and a failed update leaves edits intact', async ({
  page,
}) => {
  const state = await mockConsole(page);
  const config = state.data.operations.modelTrace;
  config.updating = 'update';
  await page.goto('/?view=settings');
  const settings = page.getByRole('region', { name: '模型降智检测' });
  const panel = settings.getByRole('region', { name: 'ModelTrace 更新' });
  await expect(panel).toContainText('正在获取并验证更新');
  await expect(panel.getByRole('button', { name: '立即更新' })).toBeDisabled();
  await settings.getByLabel('自动更新算法、题目和指纹库').uncheck();
  config.updating = null;
  config.updateError = '本地样本验证失败。';
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(panel.getByRole('alert')).toContainText('本地样本验证失败');
  await expect(settings.getByLabel('自动更新算法、题目和指纹库')).not.toBeChecked();
  await expect(panel.getByRole('button', { name: '立即更新' })).toBeEnabled();
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect.poll(() => config.autoUpdate).toBe(false);
  expect(config.schedule.enabled).toBe(true);
});

test('in-flight account displays its pinned revision after the active bank changes', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].modelTrace!.running = {
    revision: 'f'.repeat(40),
    model: 'gpt-removed',
    reasoningEffort: 'low',
    automatic: true,
    round: 2,
  };
  await page.goto('/?view=accounts');
  await page.getByRole('button', { name: '降智检测：本机 Codex' }).click();
  const modal = page.getByRole('dialog');
  await expect(modal).toContainText('本轮版本 · ffffffff');
  await expect(modal).toContainText('推理等级：low');
  await expect(modal.getByRole('combobox')).toHaveValue('gpt-removed');
  await modal.getByRole('button', { name: '取消检测' }).click();
  await expect(modal.getByRole('button', { name: '开始检测' })).toBeDisabled();
  await modal.getByRole('combobox').selectOption('gpt-5.4');
  await expect(modal.getByRole('button', { name: '开始检测' })).toBeEnabled();
});
