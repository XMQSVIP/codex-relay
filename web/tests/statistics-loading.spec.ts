import { expect, test } from '@playwright/test';
import type { Request } from '@playwright/test';
import { mockConsole } from './fixtures';

test('history can be cleared while requests are running and queued', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.active = 1;
  state.data.operations.queued = 1;
  for (const status of ['running', 'queued'] as const) {
    state.records.push({
      ...state.records[0],
      id: crypto.randomUUID(),
      status,
      durationMs: null,
      totalMs: null,
    });
  }
  await page.route('**/api/requests', async (route) => {
    expect(route.request().method()).toBe('DELETE');
    expect(route.request().postDataJSON()).toEqual({ confirmed: true });
    const deleted = state.records[0].status === 'succeeded' ? state.records.splice(0, 1).length : 0;
    await route.fulfill({ json: { deleted } });
  });
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await expect(rows).toHaveCount(3);
  for (const message of ['已删除 1 条历史记录。', '暂无已结束的请求可清空。']) {
    await page.getByRole('button', { name: '清空历史记录', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('执行中和排队中的请求会保留');
    await dialog.getByRole('button', { name: '确认清空历史记录' }).click();
    await expect(page.getByText(message)).toBeVisible();
    await expect(rows).toHaveCount(2);
    await expect(rows.locator('.record-status.running')).toHaveCount(1);
    await expect(rows.locator('.record-status.queued')).toHaveCount(1);
  }
});

for (const action of ['filter', 'clear'] as const) {
  test(`${action} invalidates a pending statistics poll and only the new query keeps polling`, async ({
    page,
  }) => {
    await page.clock.install();
    const state = await mockConsole(page);
    state.data.operations.queued = 0;
    const initial = page.waitForResponse((response) => response.url().includes('/api/statistics?'));
    await page.goto('/?view=requests');
    const stale = await (await initial).json();
    expect(state.statisticsQueries[0].get('recordsOnly')).toBe('true');
    expect(stale).not.toHaveProperty('accountUsage');
    const rows = page.locator('.records-table tbody tr');
    await expect(rows).toHaveCount(1);

    let capture!: (request: Request) => void;
    const captured = new Promise<Request>((resolve) => {
      capture = resolve;
    });
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    let finish!: () => void;
    const finished = new Promise<void>((resolve) => {
      finish = resolve;
    });
    let hold = true;
    await page.route('**/api/statistics?**', async (route) => {
      if (!hold) return route.fallback();
      hold = false;
      capture(route.request());
      await gate;
      try {
        await route.fulfill({ json: stale });
      } finally {
        finish();
      }
    });
    await page.route('**/api/requests', async (route) => {
      expect(route.request().method()).toBe('DELETE');
      const deleted = state.records.length;
      state.records.splice(0);
      await route.fulfill({ json: { deleted } });
    });

    await page.clock.fastForward(30_100);
    const pending = await captured;
    const aborted = page.waitForEvent('requestfailed', (request) => request === pending);
    try {
      if (action === 'filter') {
        await page.getByLabel('密钥名称筛选内容').fill('不存在的密钥');
        await page.getByRole('button', { name: '搜索请求记录', exact: true }).click();
      } else {
        await page.getByRole('button', { name: '清空历史记录', exact: true }).click();
        await page.getByRole('button', { name: '确认清空历史记录', exact: true }).click();
      }
      await aborted;
      await expect(page.getByText('当前范围没有请求记录')).toBeVisible();
    } finally {
      release();
    }
    await finished;
    await expect(rows).toHaveCount(0);

    const queries = state.statisticsQueries.length;
    await page.clock.fastForward(30_100);
    await expect.poll(() => state.statisticsQueries.length).toBe(queries + 1);
    await expect(rows).toHaveCount(0);
    await expect(page.getByRole('navigation', { name: '请求记录分页' })).toContainText(
      '第 1 / 1 页 · 共 0 条',
    );
  });
}

test('hidden tabs skip overview and history polls and catch up once on return', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  await page.goto('/?view=requests');
  await expect(page.locator('.records-table tbody tr')).toHaveCount(1);
  const counts = () => [state.overviewCalls, state.statisticsQueries.length];
  const [overview, history] = counts();
  const visibility = (hidden: boolean) =>
    page.evaluate((value) => {
      Object.defineProperty(document, 'hidden', { configurable: true, value });
      document.dispatchEvent(new Event('visibilitychange'));
    }, hidden);

  await visibility(true);
  await page.clock.fastForward(95_000);
  expect(counts()).toEqual([overview, history]);
  await visibility(false);
  await visibility(false);
  await expect.poll(counts).toEqual([overview + 1, history + 1]);
  await expect(page.locator('.records-table tbody tr')).toHaveCount(1);
  await page.clock.fastForward(4_100);
  await expect.poll(counts).toEqual([overview + 2, history + 1]);
});
