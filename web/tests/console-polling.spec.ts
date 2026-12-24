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
  ['keys', 'groups', 'api-keys', 1],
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
      '/api/overview?view=' + view + (query.includes('account=') ? '&accountId=' + oauthId : ''),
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
  await page.getByRole('link', { name: '返回密钥列表', exact: true }).click();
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

test('empty queue shares the two-second overview, then resumes detail polling', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  state.queue = false;
  state.data.operations.queued = 0;
  const reads: number[] = [];
  let details = 0;
  page.on('response', (r) => {
    const path = new URL(r.url()).pathname;
    if (path === '/api/overview') reads.push(r.status());
    if (path === '/api/queue') details++;
  });
  await page.goto('/?view=requests&tab=queue');
  await expect(page.getByText('当前筛选范围没有排队请求。')).toBeVisible();
  await page.clock.fastForward(2100);
  await expect.poll(() => reads).toEqual([200, 304]);
  expect(details).toBe(0);
  state.queue = true;
  state.data.operations.queued = 1;
  await page.clock.fastForward(2100);
  await expect(page.getByRole('button', { name: '取消排队请求 queue-fi' })).toBeVisible();
  expect(details).toBe(1);
  await page.getByRole('button', { name: '取消排队请求 queue-fi' }).click();
  await expect(page.getByText('当前筛选范围没有排队请求。')).toBeVisible();
});

test('detail reads one account and defers custom time zones until access is opened', async ({
  page,
}) => {
  const state = await mockConsole(page, { count: 32 });
  state.data.operations.accounts[1].location = {
    enabled: true,
    source: 'custom',
    custom: { timezone: 'Asia/Shanghai', country: 'CN', region: '', city: '' },
  };
  let reads = 0;
  await page.route('**/api/location/options', (route) => {
    reads++;
    return route.fulfill({ json: { timezones: ['Asia/Shanghai'], countries: ['CN'] } });
  });
  const response = page.waitForResponse((r) =>
    r.url().endsWith('/overview?view=accounts&accountId=' + oauthId),
  );
  await page.goto('/?view=accounts&account=' + oauthId + '&section=runtime');
  const snapshot = await (await response).json();
  expect(snapshot.accountCount).toBe(32);
  expect(snapshot.accounts).toHaveLength(1);
  expect(snapshot.operations.accounts).toHaveLength(1);
  await expect(page.locator('.nav-count')).toHaveText('32');
  expect(reads).toBe(0);
  await page.getByRole('link', { name: '接入与调度' }).click();
  await expect.poll(() => reads).toBe(1);
  await page.getByRole('navigation', { name: '工作台导航' }).locator('a[href="?view=accounts"]').click();
  await expect(page.locator('.account-console-row')).toHaveCount(32);
});

test('a delayed overview cannot undo a completed quota refresh', async ({page}) => {
  await page.clock.install();
  const state=await mockConsole(page);
  const checkedAt = Date.now();
  const quota = (percent:number,at:number) => ({
    status: 'supported' as const, checkedAt: at, lastAttemptAt: at, stale:false, blocked:false,
    windows:[{bucket:'codex',window:'secondary',durationMins:10080,usedPercent:percent,resetsAt:checkedAt+86_400_000,reached:false}]
  });
  state.data.operations.accounts[0].quota = quota(45,checkedAt);
  const initial=page.waitForResponse('**/api/overview?view=accounts');
  await page.goto('/?view=accounts&expanded='+nativeId);
  const cell = page.locator('#account-'+nativeId+' .account-quota-cell');
  await expect(cell).toContainText('使用率 45.0%');
  const old = await (await initial).json();
  let release=()=>{};
  const blocked = new Promise<void>((resolve)=>{release=resolve;});
  let reads=0;
  await page.route('**/api/overview?view=accounts', async (route) => {
    if(++reads===1){
      await blocked;
      return route.fulfill({json:old,headers:{ETag:'"held"'}});
    }
    await route.fallback();
  });
  await page.route('**/api/accounts/'+nativeId+'/quota/refresh', (route)=>{
    state.data.operations.accounts[0].quota=quota(25,checkedAt+100);
    return route.fulfill({json:state.data.operations.accounts[0].quota});
  });
  await page.clock.fastForward(5000);
  await expect.poll(()=>reads).toBe(1);
  await page.locator('#insights-'+nativeId).getByRole('button',{name:'刷新额度',exact:true}).click();
  await expect(cell).toContainText('使用率 25.0%');
  const delayed=page.waitForResponse('**/api/overview?view=accounts');
  release();
  await (await delayed).finished();
  await page.clock.runFor(200);
  await expect(cell).toContainText('使用率 25.0%',{timeout:600});
  state.data.operations.accounts[0].quota=quota(30,checkedAt+200);
  await page.clock.fastForward(5000);
  await expect(cell).toContainText('使用率 30.0%');
});
