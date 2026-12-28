import { test, expect } from '@playwright/test';
import { mockConsole, nativeId, oauthId } from './fixtures';

test('account filters, cooldown details and expanded navigation preserve state', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[1].health = { state: 'cooling', blockedModels: [], referenceScore: null, rateLimitFailures: 0, recoveryConcurrency: null, retryAt: Date.now() - 1000, consecutiveFailures: 3, reason: 'RPC_CLOSED', sharedUpstream: false, lastVerifiedAt: null };
  state.data.operations.accounts[2].enabled = false;
  await page.goto('/?view=accounts');
  await page.getByRole('combobox', { name: '筛选账户状态', exact: true }).selectOption('available');
  await expect(page.locator('.account-console-row')).toHaveCount(1);
  await page.getByRole('button', { name: '展开详情：本机 Codex' }).click();
  await expect(page.getByRole('region', { name: '本机 Codex的详情' })).toContainText('125');
  await page.getByRole('link', { name: '账户设置：本机 Codex' }).click();
  await page.goBack();
  const collapse = page.getByRole('button', { name: '收起详情：本机 Codex' });
  await expect(collapse).toHaveAttribute('aria-expanded', 'true');
  await collapse.press('Enter');
  await expect(page.locator('.account-insights')).toHaveCount(0);
  await expect(page.getByRole('button', { name: '展开详情：本机 Codex' })).toHaveAttribute('aria-expanded', 'false');
  await page.getByRole('combobox', { name: '筛选账户状态', exact: true }).selectOption('limited');
  await expect(page.locator('.account-console-row')).toHaveCount(1);
  await page.getByRole('button', { name: '展开详情：独立测试账户' }).click();
  await expect(page.locator('.account-insights')).toContainText('等待恢复检查');
  await expect(page.locator('.account-insights')).toContainText('RPC_CLOSED');
  expect(state.writes).toHaveLength(0);
  expect(new URL(page.url()).searchParams.get('expanded')).toBe(oauthId);
});

test('recovery distinguishes the temporary concurrency limit from the configured ceiling', async ({ page }) => {
  const state = await mockConsole(page);
  const policy = state.data.operations.accounts[1];
  policy.health!.recoveryConcurrency = 2;
  policy.active = 1;
  await page.goto(`/?view=accounts&expanded=${oauthId}`);
  const row = page.locator(`#account-${oauthId} .account-concurrency-cell`);
  await expect(row.locator('strong')).toHaveText('1 / 2');
  await expect(row).toContainText('恢复中，配置上限 5');
  await expect(page.locator('.account-insights')).toContainText('限流后逐步恢复并发，当前上限 2，配置上限 5');
  expect(state.writes).toHaveLength(0);
});

test('rolling metrics distinguish local rejection from upstream limits and show model isolation', async ({page}) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].health!.blockedModels = [{model: 'blocked-model', retryAt: Date.now()+600000}];
  for (const [status,errorCode,age] of [
    ['failed','UPSTREAM_RATE_LIMITED',15000],
    ['rejected','ACCOUNT_COOLDOWN',1000],
    ['failed','UPSTREAM_RATE_LIMITED',90000000],
  ] as const) {
    state.records.push({...state.records[0], id: crypto.randomUUID(), startedAt: Date.now() - age, status, errorCode, firstDeltaMs: null});
  }
  await page.goto(`/?view=accounts&expanded=${nativeId}`);
  const recent = page.getByLabel('近 24 小时调度指标');
  await expect(recent).toContainText('1 次');
  await expect(recent).toContainText('50.0%');
  await expect(recent).toContainText('平均模型首响');
  await expect(recent).toContainText('200 ms');
  await expect(page.locator('.account-insights')).toContainText('模型 blocked-model 暂不可用');
  await expect(page.locator('.account-insights')).toContainText('80.5 / 100');
});

for (const width of [375, 768, 1440, 2560]) for (const theme of ['dark', 'light'] as const) {
  test(`expanded accounts ${width} ${theme}`, async ({ page }, info) => {
    const state = await mockConsole(page, { longNames: true });
    state.data.operations.accounts[0].quota = { status: 'supported', checkedAt: Date.now(), stale: false, blocked: false, windows: [{ bucket: 'codex', window: 'primary', usedPercent: 25, durationMins: 300, resetsAt: Date.now() + 3600000, reached: false }, { bucket: 'codex', window: 'secondary', usedPercent: 70, durationMins: 10080, resetsAt: Date.now() + 86400000, reached: false }] };
    await page.setViewportSize({ width, height: 1100 });
    await page.emulateMedia({ colorScheme: theme, reducedMotion: 'reduce' });
    await page.goto(`/?view=accounts&expanded=${nativeId}`);
    const details = page.locator('.account-insights');
    await expect(details.getByLabel('近 24 小时调度指标')).toContainText('200 ms');
    if (width >= 1440) {
      const status = await details.getByText('状态详情', { exact: true }).boundingBox();
      const usage = await details.getByText('今日中转站用量', { exact: true }).boundingBox();
      expect(usage!.y).toBe(status!.y);
      expect(usage!.x).toBeGreaterThan(status!.x);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.screenshot({ path: info.outputPath('accounts.png'), fullPage: true });
  });
}
