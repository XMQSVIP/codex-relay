import { expect, test, type Page } from '@playwright/test';
import { mockConsole, nativeId, oauthId } from './fixtures';

async function visibility(page: Page, hidden: boolean) {
  await page.evaluate((value) => {
    Object.defineProperty(document, 'hidden', { configurable: true, value });
    document.dispatchEvent(new Event('visibilitychange'));
  }, hidden);
}

for (const [query, view, resource, expected] of [
  ['accounts&expanded=' + nativeId, 'accounts', 'accounts/metrics', 2],
  ['keys', 'keys', 'api-keys', 1],
  ['requests&tab=queue', 'queue', 'queue', 1],
  ['accounts&account=' + oauthId, 'accounts', 'accounts/' + oauthId + '/login', 1],
] as const) {
  test(query + ' pauses all periodic reads and catches up only once', async ({ page }) => {
    await page.clock.install();
    const state = await mockConsole(page);
    if (query.includes('account=')) {
      await page.route('**/api/accounts/*/login**', (route) =>
        route.fulfill({
          json: {
            type: 'chatgpt',
            loginId: 'fixture',
            status: 'waiting',
            startedAt: Date.now(),
            expiresAt: Date.now() + 600000,
          },
        }),
      );
    }
    const reads: string[] = [];
    page.on('response', (response) => {
      const url = new URL(response.url());
      if (url.pathname.startsWith('/api/')) reads.push(url.pathname + url.search);
    });
    await page.goto('/?view=' + query);
    const count = () => reads.filter((path) => path.split('?')[0] === '/api/' + resource).length;
    await expect.poll(count).toBeGreaterThanOrEqual(expected);
    await expect(page.locator('.nav-count')).toHaveText('3');
    await visibility(page, true);
    const n = count(),
      total = reads.length;
    await page.clock.fastForward(93_000);
    expect(reads).toHaveLength(total);
    state.data.accounts.pop();
    state.data.operations.draining = true;
    state.data.operations.storageHealthy = false;
    await visibility(page, false);
    await visibility(page, false);
    await expect.poll(count).toBe(n + expected);
    await expect(page.locator('.nav-count')).toHaveText('2');
    await expect(page.getByText(/服务正在退出/)).toBeVisible();
    await expect(page.getByText(/统计存储异常/)).toBeVisible();
    expect(reads.slice(total).filter((path) => path.startsWith('/api/overview'))).toEqual([
      '/api/overview?view=' + view,
    ]);
  });
}

test('switching menus cancels old polls and keeps the global status live', async ({ page }) => {
  await page.clock.install();
  await mockConsole(page);
  const reads: string[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.pathname.startsWith('/api/')) reads.push(url.pathname + url.search);
  });
  await page.goto('/?view=accounts');
  await expect(page.locator('.account-usage-cell strong').first()).toHaveText('125');
  await page.locator('aside').getByRole('link', { name: '系统设置' }).click();
  await page.getByRole('link', { name: '访问安全' }).click();
  await expect.poll(() => reads).toContain('/api/overview?view=security');
  await expect(page.locator('.loading')).toHaveCount(0);
  const start = reads.length;
  await page.clock.fastForward(35_000);
  await expect.poll(() => reads.slice(start)).toEqual(['/api/overview?view=security']);
  await visibility(page, true);
  await page.clock.fastForward(1000);
  await visibility(page, false);
  expect(reads.slice(start)).toHaveLength(1);
});

test('guide polls connection metadata only and switching to management fetches keys', async ({
  page,
}) => {
  await page.clock.install();
  await mockConsole(page);
  const reads: string[] = [];
  page.on('request', (r) => {
    const url = new URL(r.url());
    if (url.pathname === '/api/api-keys' || url.pathname === '/api/overview')
      reads.push(url.pathname + url.search);
  });
  await page.goto('/?view=keys&tab=guide');
  await expect(page.getByLabel('HTTP Base URL', { exact: true })).toHaveValue(
    new URL('/v1', page.url()).href,
  );
  await page.clock.fastForward(16000);
  await expect
    .poll(() => reads.filter((r) => r.includes('connectionOnly')).length)
    .toBeGreaterThanOrEqual(2);
  expect(new Set(reads)).toEqual(
    new Set(['/api/overview?view=guide', '/api/api-keys?connectionOnly=true']),
  );
  await page.getByRole('link', { name: 'API 密钥', exact: true }).click();
  await expect(page.getByRole('button', { name: '编辑开发客户端' })).toBeVisible();
  expect(reads).toContain('/api/api-keys');
});

test('hidden debug status defers until visible and invalidates previous content', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  state.debug.enabled = true;
  let reads = 0;
  page.on('request', (req) => {
    if (req.url().endsWith('/api/settings/debug')) reads++;
  });
  await page.route('**/api/requests/*/content', (route) =>
    route.fulfill({
      json: {
        id: state.records[0].id,
        request: {
          body: 'fixture-debug',
          debug: true,
          debugRevision: 0,
          textOmitted: false,
          truncated: false,
        },
        response: null,
      },
    }),
  );
  await page.goto('/?view=requests');
  await page.getByRole('button', { name: '查看请求详情 40000000', exact: true }).click();
  await expect(page.getByLabel('原请求 JSON')).toContainText('fixture-debug');
  await visibility(page, true);
  state.debug.enabled = false;
  await page.clock.fastForward(60000);
  expect(reads).toBe(0);
  await visibility(page, false);
  await expect(page.getByText('此记录未保存原请求内容。')).toBeVisible();
  expect(reads).toBe(1);
});

test('hidden quota dialog defers automation reads without triggering another quota refresh', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  state.data.operations.accounts[0].quota = {
    status: 'supported',
    stale: false,
    blocked: false,
    windows: [],
    resetCredits: { availableCount: 2, checkedAt: Date.now(), credits: [] },
  };
  let reads = 0,
    refreshes = 0;
  page.on('request', (req) => {
    if (req.url().endsWith('/quota/reset/automation')) reads++;
    if (req.url().endsWith('/quota/refresh')) refreshes++;
  });
  await page.goto('/?view=accounts');
  await page
    .locator('#account-' + nativeId + ' .account-quota-cell')
    .getByRole('button', { name: '重置卡：2 张', exact: true })
    .click();
  await expect.poll(() => refreshes).toBe(1);
  await expect.poll(() => reads).toBeGreaterThan(0);
  await visibility(page, true);
  const n = reads;
  await page.clock.fastForward(61000);
  expect(reads).toBe(n);
  await visibility(page, false);
  await expect.poll(() => reads).toBe(n + 1);
  expect(refreshes).toBe(1);
});
