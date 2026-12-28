import { test, expect } from '@playwright/test';
import { mockConsole, overview } from './fixtures';

test('dragging the left grip saves immediately and survives refresh, rename and reload', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  const names = page.locator('.account-name-line a');
  const [first, second, third] = state.data.accounts.map(a => a.name);
  const grips = page.locator('.account-grip');
  await expect(page.getByRole('button', { name: '自定义排序' })).toHaveCount(0);
  const check = (await page.locator('.account-selection').first().boundingBox())!;
  const grip = (await grips.first().boundingBox())!;
  expect(grip.y).toBeGreaterThanOrEqual(check.y + check.height + 6);
  expect(grip.x + grip.width / 2).toBeCloseTo(check.x + check.width / 2);
  await grips.first().dragTo(grips.last());
  await expect(names).toHaveText([second, third, first]);
  const [a, b, c] = state.data.accounts.map(account => account.id);
  await expect.poll(() => state.writes).toEqual([
    { path: '/accounts/order', body: { revision: 1, accountIds: [b, c, a] } },
  ]);
  await page.evaluate(() => localStorage.clear());
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await page.reload();
  await expect(names).toHaveText([second, third, first]);
  state.data.accounts[1].name = '新名称';
  state.data.accounts.splice(2, 1);
  const extra = overview(4);
  state.data.accounts.push(extra.accounts[3]);
  state.data.operations.accounts.push(extra.operations.accounts[3]);
  await page.getByRole('button', { name: '刷新账号数据' }).click();
  await expect(names).toHaveText(['新名称', first, extra.accounts[3].name]);
  await grips.last().dragTo(grips.first());
  await expect(names).toHaveText([extra.accounts[3].name, '新名称', first]);
});

test('filtered reordering keeps hidden positions, selected accounts and the full list', async ({ page }) => {
  const state = await mockConsole(page, { count: 32 });
  const last = state.data.accounts[31];
  state.data.accounts[2].note = last.note = '优先';
  await page.goto('/?view=accounts');
  const search = page.getByRole('searchbox', { name: '搜索账户' });
  await search.fill('优先');
  const checked = page.getByRole('checkbox', { name: '选择账号：' + last.name, exact: true });
  await checked.check();
  const grips = page.locator('.account-grip');
  await expect(grips).toHaveCount(2);
  await grips.last().press('ArrowUp');
  await expect(checked).toBeChecked();
  await expect(page.locator('.account-name-line a').first()).toHaveText(last.name);
  await search.clear();
  const names = state.data.accounts.map(a => a.name);
  [names[2], names[31]] = [names[31], names[2]];
  await expect(page.locator('.account-name-line a')).toHaveText(names);
  const ids = state.data.accounts.map(account => account.id);
  [ids[2], ids[31]] = [ids[31], ids[2]];
  await expect.poll(() => state.data.operations.accountOrder).toEqual(ids);
});

test('a second browser sees saved order and polling picks up later changes', async ({ page, browser }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  await page.locator('.account-grip').first().press('ArrowDown');
  await expect.poll(() => state.data.operations.revision).toBe(2);
  const other = await browser.newPage();
  try {
    const remote = await mockConsole(other);
    remote.data.operations = state.data.operations;
    await other.goto('/?view=accounts');
    const [a,b,c] = state.data.accounts.map(account => account.name);
    await expect(other.locator('.account-name-line a')).toHaveText([b,a,c]);
    await other.locator('.account-grip').last().press('ArrowUp');
    await expect(page.locator('.account-name-line a')).toHaveText([b,c,a], {timeout: 10000});
  } finally {
    await other.close();
  }
});

test('failed saves roll back and report the error', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  await page.route('**/api/accounts/order', route => route.fulfill({
    status: 500, json: { error: { code: 'OPERATIONS_STORAGE', message: '写入失败' } },
  }));
  await page.locator('.account-grip').first().press('ArrowDown');
  await expect(page.getByText('账户排序保存失败：写入失败')).toBeVisible();
  await expect(page.locator('.account-name-line a')).toHaveText(state.data.accounts.map(a => a.name));
});

test('rapid keyboard moves are saved in order using the last committed revision', async ({ page }) => {
  const state = await mockConsole(page);
  let release!: () => void;
  const delayed = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/api/accounts/order', async route => {
    await delayed;
    await route.fallback();
  });
  await page.goto('/?view=accounts');
  const [a,b,c] = state.data.accounts;
  const grip = page.getByRole('button', { name: '拖动排序：' + a.name });
  await grip.press('ArrowDown');
  await grip.press('ArrowDown');
  await expect(page.locator('.account-name-line a')).toHaveText([b.name,c.name,a.name]);
  release();
  await expect.poll(() => state.writes).toEqual([
    {path:'/accounts/order',body:{revision:1,accountIds:[b.id,a.id,c.id]}},
    {path:'/accounts/order',body:{revision:2,accountIds:[b.id,c.id,a.id]}},
  ]);
});

test('Escape cancels a drag and does not update the order', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  const grips = page.locator('.account-grip');
  await grips.first().hover();
  await page.mouse.down();
  const box = (await grips.last().boundingBox())!;
  await page.mouse.move(box.x + 10, box.y + 10, { steps: 5 });
  await expect(page.locator('[data-drop="after"]')).toHaveCount(1);
  await page.keyboard.press('Escape');
  await page.mouse.up();
  await expect(page.locator('[data-drop], .account-dragging')).toHaveCount(0);
  await expect(page.locator('.account-name-line a')).toHaveText(state.data.accounts.map(a => a.name));
});

test('touch drag on a narrow screen reorders without opening a dialog', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 920 });
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  const grips = page.locator('.account-grip');
  await grips.first().scrollIntoViewIfNeeded();
  const start = (await grips.first().boundingBox())!;
  const end = (await grips.nth(1).boundingBox())!;
  const session = await page.context().newCDPSession(page);
  const point = (y: number) => [{ x: start.x + 12, y: y + 12 }];
  await session.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: point(start.y) });
  await session.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: point(end.y) });
  await session.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await expect(page.locator('.account-name-line a').first()).toHaveText(state.data.accounts[1].name);
});
