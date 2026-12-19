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
