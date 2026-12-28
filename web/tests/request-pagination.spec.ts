import { test, expect } from '@playwright/test';
import { mockConsole, responseBindings } from './fixtures';

test('records toolbar fits one desktop row and wraps on narrow screens', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.retentionDays = 90;
  await page.goto('/?view=requests&status=succeeded');
  const toolbar = page.locator('.records-heading');
  await expect(toolbar.locator('.count')).toHaveText('1 条');
  await expect(toolbar.getByRole('heading', { name: /请求记录/ })).toHaveCount(1);
  const help = toolbar.getByRole('note');
  const search = toolbar.getByRole('search');
  const dates = toolbar.getByRole('group', { name: '日期范围' });
  const clear = toolbar.getByRole('button', { name: '清空历史记录' });
  for (const width of [1920, 1440, 1366, 1024, 390, 320]) {
    await page.setViewportSize({ width, height: 900 });
    if (width === 1440 || width === 320) {
      await toolbar.getByRole('button', { name: '请求记录说明' }).click();
      await expect(help).toContainText('保留 90 天');
      await expect(help).toBeInViewport({ ratio: 1 });
      expect(await help.evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
      await page.keyboard.press('Escape');
    }
    const centers = await Promise.all([search, dates, clear].map(control => control.evaluate(el => {
      const rect = el.getBoundingClientRect();
      return rect.y + rect.height / 2;
    })));
    const spread = Math.max(...centers) - Math.min(...centers);
    if (width >= 1366) expect(spread).toBeLessThanOrEqual(2);
    else expect(spread).toBeGreaterThan(20);
    expect(await toolbar.evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
  }
});

test('long record pages use the available height and leave room for binding details', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.responseBindings = { ...responseBindings(), bytes: 1024 };
  for (let i = 1; i < 21; i++) state.records.push({ ...state.records[0], id: `row-${i}` });
  await page.goto('/?view=requests');
  const scroll = page.locator('.records-scroll');
  const storage = page.locator('.storage-status');
  await expect(scroll.locator('tbody tr')).toHaveCount(20);
  for (const [width, height] of [[1920, 840], [1440, 1080], [1024, 768]]) {
    await page.setViewportSize({ width, height });
    const bottomGap = await storage.evaluate(el => innerHeight - el.getBoundingClientRect().bottom);
    expect(bottomGap).toBeGreaterThanOrEqual(0);
    expect(bottomGap).toBeLessThanOrEqual(20);
    expect(await scroll.evaluate(el => el.scrollHeight > el.clientHeight)).toBe(true);
  }
  const closedHeight = await scroll.evaluate(el => el.clientHeight);
  await storage.locator('summary').click();
  await expect(storage).toBeInViewport({ ratio: 1 });
  expect(await scroll.evaluate(el => el.clientHeight)).toBeLessThan(closedHeight);
  await scroll.evaluate(el => { el.scrollTop = el.scrollHeight; });
  await expect(scroll.getByRole('columnheader', { name: '密钥名称' })).toBeInViewport();
  await expect(scroll.locator('tbody tr').last()).toBeInViewport();
  await page.getByRole('button', { name: '下一页' }).click();
  await expect(scroll.locator('tbody tr')).toHaveCount(1);
  expect(await scroll.evaluate(el => el.clientHeight)).toBeLessThan(closedHeight / 2);
});

test('request records default to 20 per page and reset paging when filters or size change', async ({ page }) => {
  const state = await mockConsole(page);
  const record = state.records[0];
  for (let i = 1; i < 45; i++) state.records.push({ ...record, id: `page-row-${i}`, status: i % 2 ? 'failed' : 'succeeded' });
  await page.goto('/?view=requests');
  const pager = page.getByRole('navigation', { name: '请求记录分页' });
  const rows = page.locator('.records-table tbody tr');
  await expect(rows).toHaveCount(20);
  await expect(pager).toContainText('第 1 / 3 页 · 共 45 条');
  expect(state.statisticsQueries.at(-1)?.get('pageSize')).toBe('20');
  await pager.getByRole('button', { name: '下一页' }).click();
  await expect(pager).toContainText('第 2 / 3 页');
  await expect(rows).toHaveCount(20);
  await pager.getByRole('button', { name: '下一页' }).click();
  await expect(rows).toHaveCount(5);
  await expect(pager.getByRole('button', { name: '下一页' })).toBeDisabled();
  await pager.getByLabel('每页条数').selectOption('50');
  await expect(rows).toHaveCount(45);
  await expect(pager).toContainText('第 1 / 1 页');
  await pager.getByLabel('每页条数').selectOption('20');
  await pager.getByRole('button', { name: '下一页' }).click();
  await expect(page.getByText('筛选统计', { exact: true })).toHaveCount(0);
  await page.getByLabel('筛选字段', { exact: true }).selectOption('status');
  await page.getByLabel('请求状态筛选内容').fill('failed');
  await page.getByRole('button', { name: '搜索请求记录', exact: true }).click();
  await expect(pager).toContainText('第 1 / 2 页 · 共 22 条');
  await page.setViewportSize({ width: 375, height: 844 });
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(1);
  await pager.screenshot({ path: '../.cache/request-pagination-mobile.png' });
});

test('jumping to a page preserves filters and page size and supports browser history', async ({ page }) => {
  const state = await mockConsole(page);
  for (let i = 1; i < 103; i++) state.records.push({ ...state.records[0], id: 'jump-' + i });
  await page.goto('/?view=requests&status=succeeded&pageSize=50');
  const jump = page.getByRole('spinbutton', { name: '跳转到页码' });
  await expect(jump).toBeEnabled();
  await jump.click();
  await page.keyboard.type('3');
  await jump.press('Enter');
  await expect(page.locator('.records-table tbody tr')).toHaveCount(3);
  await expect(jump).toHaveValue('3');
  await expect(page).toHaveURL(/[?&]page=3(&|$)/);
  const query = state.statisticsQueries.at(-1)!;
  expect(query.get('pageSize')).toBe('50');
  expect(query.get('status')).toBe('succeeded');
  await page.goBack();
  await expect(jump).toHaveValue('1');
  await expect(page.locator('.records-table tbody tr')).toHaveCount(50);
});

test('invalid and cancelled page jumps do not navigate', async ({ page }) => {
  const state = await mockConsole(page);
  for (let i = 1; i < 21; i++) state.records.push({ ...state.records[0], id: 'jump-' + i });
  await page.goto('/?view=requests');
  const jump = page.getByRole('spinbutton', { name: '跳转到页码' });
  await expect(jump).toBeEnabled();
  const queries = state.statisticsQueries.length;
  for (const value of ['', '0', '1.5', '3']) {
    await jump.fill(value);
    await jump.press('Enter');
    expect(await jump.evaluate((input: HTMLInputElement) => input.validity.valid)).toBe(false);
    await expect(jump).toHaveValue(value);
  }
  await jump.fill('2');
  await jump.press('Escape');
  await expect(jump).toHaveValue('1');
  expect(state.statisticsQueries).toHaveLength(queries);
});

test('pagination remains visible for empty records and out-of-range pages recover', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=requests&page=999');
  const pager = page.getByRole('navigation', { name: '请求记录分页' });
  await expect(pager).toContainText('第 1 / 1 页 · 共 1 条');
  await expect(pager.getByRole('button', { name: '上一页' })).toBeDisabled();
  state.records.splice(0);
  await page.getByRole('button', { name: '刷新请求记录', exact: true }).click();
  await expect(pager).toContainText('第 1 / 1 页 · 共 0 条');
  await expect(pager.getByRole('spinbutton', { name: '跳转到页码' })).toBeDisabled();
  await expect(pager.getByRole('button', { name: '下一页' })).toBeDisabled();
});


test('key name search filters all pages and can be cleared', async ({ page }) => {
  const state = await mockConsole(page);
  const record = state.records[0];
  state.records.splice(0);
  for (let i = 0; i < 45; i++) state.records.push({ ...record, id: `key-row-${i}`, keyName: i < 22 ? '历史密钥%_名称' : '其他密钥' });
  await page.goto('/?view=requests&page=2');
  const pager = page.getByRole('navigation', { name: '请求记录分页' });
  await expect(page.getByLabel('筛选字段', { exact: true })).toHaveValue('keyName');
  await page.getByLabel('密钥名称筛选内容').fill('%_');
  await page.getByLabel('密钥名称筛选内容').press('Enter');
  await expect(pager).toContainText('第 1 / 2 页 · 共 22 条');
  expect(state.statisticsQueries.at(-1)?.get('keyName')).toBe('%_');
  await pager.getByRole('button', { name: '下一页' }).click();
  await expect(page.locator('.records-table tbody tr')).toHaveCount(2);
  await page.setViewportSize({ width: 1920, height: 1080 });
  const search = page.getByRole('search', { name: '筛选请求记录' });
  expect(await search.evaluate((element) => element.clientWidth)).toBeLessThanOrEqual(280);
  await page.screenshot({ path: '../.cache/request-filters-desktop.png' });
  await page.getByLabel('已应用筛选', { exact: true }).click();
  await page.getByRole('button', { name: '移除密钥名称筛选' }).click();
  await expect(pager).toContainText('第 1 / 3 页 · 共 45 条');
});
