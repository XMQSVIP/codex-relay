import { test, expect } from '@playwright/test';
import { mockConsole, nativeId, oauthId } from './fixtures';

for (const width of [320, 375, 640, 1024, 1280, 1680]) {
  test('capacity editing keeps the row height at ' + width + 'px', async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await mockConsole(page);
    await page.goto('/?view=accounts');
    const row = page.locator('#account-' + nativeId);
    const cell = row.locator('.account-concurrency-cell');
    const edit = cell.getByRole('button', { name: /调整账户并发上限/ });
    const limit = cell.getByRole('spinbutton');
    await expect(edit).toBeVisible();
    const height = (await row.boundingBox())!.height;
    await edit.click();
    await expect(limit).toBeFocused();
    expect((await row.boundingBox())!.height).toBe(height);
    await limit.fill('31');
    await expect(cell.getByRole('alert')).toBeVisible();
    expect((await row.boundingBox())!.height).toBe(height);
    const bounds = (await cell.boundingBox())!;
    for (const control of await cell.locator('input, button').all()) {
      const box = (await control.boundingBox())!;
      expect(box.x).toBeGreaterThanOrEqual(bounds.x);
      expect(box.x + box.width).toBeLessThanOrEqual(bounds.x + bounds.width);
    }
    await limit.press('Escape');
    await expect(edit).toBeFocused();
    expect((await row.boundingBox())!.height).toBe(height);
    await edit.click();
    await limit.fill('12');
    await limit.press('Enter');
    await expect(edit).toHaveText('0 / 12');
    expect((await row.boundingBox())!.height).toBe(height);
  });
}

test('the list edits capacity in place and keeps current groups, activation and running requests', async ({ page }, info) => {
  const state = await mockConsole(page);
  const ops = state.data.operations;
  const policy = ops.accounts[0];
  Object.assign(policy, { maxConcurrency: 10, active: 2, queued: 1 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.goto('/?view=accounts');
  const row = page.locator('#account-' + nativeId);
  const cell = row.locator('.account-concurrency-cell');
  const edit = cell.getByRole('button', { name: /调整账户并发上限/ });
  await expect(edit).toHaveText('2 / 10');
  const usage = await edit.locator('strong').boundingBox();
  const pencil = await edit.locator('svg').boundingBox();
  expect(pencil!.x).toBeGreaterThan(usage!.x + usage!.width);
  expect(pencil!.y + pencil!.height / 2).toBeCloseTo(usage!.y + usage!.height / 2, 0);
  await cell.getByText('2 / 10').click();
  const limit = cell.getByRole('spinbutton', { name: '账户并发上限：本机 Codex' });
  await expect(limit).toBeFocused();
  await expect(limit).toHaveValue('10');
  await limit.press('1');
  await expect(limit).toHaveValue('1');
  await expect(cell).toContainText('1 个请求排队');
  await page.screenshot({ path: info.outputPath('account-limit-desktop.png') });

  policy.groupIds = ops.groups.map(group => group.id);
  policy.enabled = false;
  ops.revision++;
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(row.getByRole('switch')).not.toBeChecked();
  await expect(limit).toHaveValue('1');
  await limit.press('Enter');
  await expect(edit).toBeFocused();
  await expect(cell.locator('strong')).toHaveText('2 / 1');
  expect(state.writes).toEqual([{
    path: '/accounts/' + nativeId + '/policy',
    body: { revision: 2, enabled: false, maxConcurrency: 1, groupIds: ops.groups.map(group => group.id) },
  }]);
  expect(policy.active).toBe(2);
  expect(ops.globalLimit).toBe(11);
  await page.reload();
  await expect(cell.locator('strong')).toHaveText('2 / 1');
});

test('inline capacity validates, cancels and edits the configured ceiling during recovery on mobile', async ({ page }, info) => {
  const state = await mockConsole(page);
  const policy = state.data.operations.accounts[1];
  policy.health!.recoveryConcurrency = 2;
  policy.active = 1;
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto('/?view=accounts');
  const cell = page.locator('#account-' + oauthId + ' .account-concurrency-cell');
  const edit = cell.getByRole('button', { name: /调整账户并发上限/ });
  await edit.locator('svg').click();
  const limit = cell.getByRole('spinbutton');
  const save = cell.getByRole('button', { name: '保存并发上限' });
  await expect(cell.locator('strong')).toHaveText('1 / 2');
  await expect(limit).toHaveValue('5');
  await expect(save).toBeDisabled();
  for (const invalid of ['0', '31', '1.5', '']) {
    await limit.fill(invalid);
    await expect(limit).toHaveAttribute('aria-invalid', 'true');
    await expect(cell.getByRole('alert')).toHaveText('并发上限无效');
    await expect(save).toBeDisabled();
  }
  await limit.fill('8');
  await limit.press('Escape');
  await expect(edit).toBeFocused();
  expect(state.writes).toHaveLength(0);
  await edit.click();
  await expect(limit).toHaveValue('5');
  await limit.fill('30');
  await save.scrollIntoViewIfNeeded();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: info.outputPath('account-limit-mobile.png') });
  await save.click();
  await expect(cell).toContainText('恢复中，配置上限 30');
  await expect(cell.locator('strong')).toHaveText('1 / 2');
  expect(policy.maxConcurrency).toBe(30);
});

test('a concurrent capacity change prevents stale edits and cancel restores the latest limit', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[1].deleting = true;
  await page.goto('/?view=accounts');
  await expect(page.getByRole('button', { name: /调整账户并发上限：独立测试账户/ })).toBeDisabled();
  const cell = page.locator('#account-' + nativeId + ' .account-concurrency-cell');
  await cell.getByRole('button').click();
  await cell.getByRole('spinbutton').fill('9');
  state.data.operations.accounts[0].maxConcurrency = 7;
  state.data.operations.revision++;
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(cell.getByRole('alert')).toContainText('上限已更新');
  await expect(cell.getByRole('button', { name: '保存并发上限' })).toBeDisabled();
  await cell.getByRole('button', { name: '取消修改' }).click();
  await expect(cell.locator('strong')).toHaveText('0 / 7');
  expect(state.writes).toHaveLength(0);
});

test('inline capacity saves only once and retains the draft for retry on failure', async ({ page }) => {
  const state = await mockConsole(page);
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let calls = 0;
  await page.route('**/api/accounts/*/policy', async route => {
    if (++calls > 1) return route.fallback();
    await gate;
    return route.fulfill({ status: 503, json: { error: { code: 'TEMPORARY_ERROR', message: '暂时无法保存' } } });
  });
  await page.goto('/?view=accounts');
  const cell = page.locator('#account-' + nativeId + ' .account-concurrency-cell');
  await cell.getByRole('button').click();
  const limit = cell.getByRole('spinbutton');
  await limit.fill('9');
  const save = cell.getByRole('button', { name: '保存并发上限' });
  await save.click();
  try {
    await expect(save).toBeDisabled();
    await expect(limit).toBeDisabled();
    await expect(page.getByRole('button', { name: /调整账户并发上限：独立测试账户/ })).toBeDisabled();
    await page.keyboard.press('Enter');
    await expect.poll(() => calls).toBe(1);
  } finally { release(); }
  await expect(page.getByRole('alert')).toContainText('暂时无法保存');
  await expect(limit).toHaveValue('9');
  await save.click();
  await expect(cell.locator('strong')).toHaveText('0 / 9');
  expect(state.writes).toHaveLength(1);
});

test('configured accounts can save parallel request capacity and validate limits', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto(`/?view=accounts&account=${nativeId}&section=access`);
  const limit = page.getByLabel('账户并发上限', { exact: true });
  await expect(limit).toBeEnabled();
  await limit.fill('4');
  await page.getByRole('button', { name: '保存调度', exact: true }).click();
  await expect(page.getByRole('status').filter({ hasText: '账户调度已保存' })).toBeVisible();
  expect(state.writes.find(item => item.path === `/accounts/${nativeId}/policy`)?.body.maxConcurrency).toBe(4);
  await page.reload();
  await expect(limit).toHaveValue('4');
  const form = page.locator('.account-scheduling-form');
  await expect(form).not.toContainText(/30|256/);
  await limit.fill('30');
  await expect(form.getByRole('button', { name: '保存调度' })).toBeEnabled();
  for (const invalid of ['0', '31', '1.5', '']) {
    await limit.fill(invalid);
    await expect(page.getByRole('button', { name: '保存调度', exact: true })).toBeDisabled();
    await expect(form.getByRole('alert')).toHaveText('并发上限无效');
  }
});

test('lowering capacity during execution saves without stopping active requests', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].maxConcurrency = 4;
  state.data.operations.accounts[0].active = 3;
  state.data.accounts[0].state = 'generating';
  await page.goto(`/?view=accounts&account=${nativeId}&section=access`);
  await page.getByLabel('账户并发上限', { exact: true }).fill('2');
  await page.getByRole('button', { name: '保存调度', exact: true }).click();
  await expect(page.getByRole('status').filter({ hasText: '账户调度已保存' })).toBeVisible();
  expect(state.data.operations.accounts[0].active).toBe(3);
  expect(state.writes.map(item => item.path)).toEqual([`/accounts/${nativeId}/policy`]);
});
