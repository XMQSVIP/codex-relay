import { test, expect } from '@playwright/test';
import { mockConsole, nativeId, oauthId } from './fixtures';

test('collapsed rows identify upstream failures without treating a paused account as an incident', async ({
  page,
}) => {
  const state = await mockConsole(page, { count: 10 });
  const policies = state.data.operations.accounts;
  const retryAt = Date.now() + 90_000;
  for (const [index, reason] of [
    'OAUTH_TOKEN_EXPIRED',
    'UPSTREAM_ACCOUNT_DISABLED',
    'UPSTREAM_RATE_LIMITED',
    'UPSTREAM_CONNECTION_FAILED',
    'UPSTREAM_UNAVAILABLE',
    'RPC_TIMEOUT',
    'OAUTH_NOT_SIGNED_IN',
    'UPSTREAM_AUTH_FAILED',
  ].entries()) {
    Object.assign(policies[index].health!, { state: 'cooling', reason, retryAt });
  }
  policies[6].enabled = false;
  policies[7].health!.state = 'halfOpen';
  policies[8].quota = { status: 'supported', blocked: true, stale: false, windows: [], retryAt };
  await page.goto('/?view=accounts');
  const cells = page.locator('.account-runtime-cell');
  await expect(cells.locator('.badge')).toHaveText([
    '凭据失效',
    '上游已停用',
    '限流冷却',
    '网络异常',
    '上游异常',
    '实例异常',
    '已停用',
    '凭据失效',
    '额度受限',
    '可调度',
  ]);
  await expect(cells.locator('.critical svg')).toHaveCount(3);
  await expect(page.locator('#account-' + oauthId + ' .account-name-line')).toContainText(
    '登录待确认',
  );
  await expect(cells.locator('.temporary svg')).toHaveCount(5);
  await expect(cells.locator('.account-recovery-countdown')).toHaveCount(5);
  await expect(page.locator('.account-insights')).toHaveCount(0);
  const alerts = page.getByRole('button', { name: '异常账户 8' });
  await alerts.click();
  await expect(alerts).toHaveAttribute('aria-pressed', 'true');
  await expect(cells).toHaveCount(8);
  await expect(page.getByRole('combobox', { name: '筛选账户状态' })).toHaveValue('alerts');
  await expect(page).toHaveURL(/state=alerts/);
  await page.reload();
  await expect(cells).toHaveCount(8);
  await alerts.click();
  await expect(cells).toHaveCount(10);
  expect(state.writes).toHaveLength(0);
});

test('partial restrictions count once, stay schedulable and respect search and group filters', async ({
  page,
}) => {
  const state = await mockConsole(page, { count: 4 });
  const { accounts, groups } = state.data.operations;
  accounts[0].health!.blockedModels = [{ model: 'model-x', retryAt: Date.now() + 300000 }];
  accounts[0].health!.recoveryConcurrency = 1;
  accounts[1].health!.recoveryConcurrency = 2;
  accounts[1].groupIds = [groups[1].id];
  accounts[2].proxyStatus = { state: 'failed' };
  await page.goto('/?view=accounts');
  const alerts = page.locator('.account-alert-filter');
  await expect(alerts).toHaveText('异常账户 3');
  const cells = page.locator('.account-runtime-cell');
  await expect(cells.locator('.caution')).toHaveText(['部分模型受限', '并发恢复中']);
  await expect(cells.first()).toContainText('其他模型可用');
  await page.getByRole('combobox', { name: '筛选账户状态' }).selectOption('available');
  await expect(cells).toHaveCount(3);
  await alerts.click();
  await expect(cells.locator('.badge')).toHaveText(['部分模型受限', '并发恢复中', '代理切换失败']);
  await page.getByRole('combobox', { name: '筛选所属分组' }).selectOption(groups[0].id);
  await expect(alerts).toHaveText('异常账户 2');
  await page.getByRole('searchbox', { name: '搜索账户' }).fill('本机');
  await expect(alerts).toHaveText('异常账户 1');
  await expect(page.locator('#account-' + nativeId)).toBeVisible();
  await expect(page.locator('#account-' + oauthId)).toHaveCount(0);
  await alerts.click();
  await expect(page.getByRole('searchbox', { name: '搜索账户' })).toHaveValue('本机');
  await expect(page.getByRole('combobox', { name: '筛选所属分组' })).toHaveValue(groups[0].id);
  expect(state.writes).toHaveLength(0);
});

test('countdown checks the deadline without claiming recovery and exits the filter on real recovery', async ({
  page,
}) => {
  const now = new Date('2026-12-01T10:00:00Z');
  await page.clock.install({ time: now });
  await page.clock.pauseAt(new Date(now.getTime() + 1000));
  const state = await mockConsole(page);
  const [a, b] = state.data.operations.accounts;
  Object.assign(a.health!, {
    state: 'cooling',
    reason: 'UPSTREAM_RATE_LIMITED',
    retryAt: now.getTime() + 4000,
  });
  b.quota = {
    status: 'supported',
    blocked: true,
    stale: false,
    windows: [],
    retryAt: now.getTime() + 3_662_000,
  };
  await page.goto('/?view=accounts&state=alerts');
  const timer = page.locator('.account-runtime-cell .account-recovery-countdown');
  await expect(timer).toHaveText(['00:03 后检查', '01:01:01 后检查']);
  await page.clock.runFor(1000);
  await expect(timer).toHaveText(['00:02 后检查', '01:01:00 后检查']);
  await page.clock.runFor(2000);
  await expect(page.locator('#account-' + nativeId)).toContainText('等待恢复检查');
  await expect(page.locator('.account-alert-filter')).toHaveText('异常账户 2');
  await page.getByRole('checkbox', { name: '选择所有匹配账户' }).check();
  await expect(page.getByText('已选 2 个', { exact: true })).toBeVisible();
  Object.assign(a.health!, { state: 'available', reason: null, retryAt: null });
  b.quota.blocked = false;
  await page.clock.runFor(1500);
  await expect(page.locator('.account-alert-filter')).toHaveText('异常账户 0');
  await expect(page.getByText('当前范围内没有异常账户')).toBeVisible();
  await expect(page.locator('.account-batch-toolbar')).toHaveCount(0);
  await page.locator('.account-alert-filter').click();
  await expect(page.locator('.account-console-row')).toHaveCount(3);
  await expect(page.locator('.account-selection:checked')).toHaveCount(0);
  expect(state.writes).toHaveLength(0);
});

for (const [width, theme] of [
  [1440, 'light'],
  [1024, 'dark'],
  [820, 'dark'],
  [768, 'light'],
  [540, 'light'],
  [390, 'dark'],
  [320, 'light'],
] as const) {
  test(`collapsed warnings fit ${width} ${theme}`, async ({ page }, info) => {
    const state = await mockConsole(page, { count: 4 });
    const [a, b, c] = state.data.operations.accounts;
    Object.assign(a.health!, {
      state: 'cooling',
      reason: 'UPSTREAM_RATE_LIMITED',
      retryAt: Date.now() + 42_000,
    });
    Object.assign(b.health!, {
      state: 'cooling',
      reason: 'OAUTH_TOKEN_EXPIRED',
      retryAt: Date.now() + 90000,
    });
    c.health!.blockedModels = [{ model: 'restricted', retryAt: Date.now() + 10_000 }];
    await page.setViewportSize({ width, height: 980 });
    await page.emulateMedia({ colorScheme: theme, reducedMotion: 'reduce' });
    await page.goto('/?view=accounts');
    await expect(page.locator('.account-alert-filter')).toHaveText('异常账户 3');
    for (const select of await page.locator('.account-filter-select select').all()) {
      expect(await select.evaluate((node) => node.clientWidth)).toBeGreaterThan(80);
    }
    await expect(page.locator('.account-runtime-cell .badge')).toHaveText([
      '限流冷却',
      '凭据失效',
      '部分模型受限',
      '可调度',
    ]);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
    await page.screenshot({ path: info.outputPath('alerts.png'), fullPage: true });
  });
}
