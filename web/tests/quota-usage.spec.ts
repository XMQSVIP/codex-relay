import { test, expect } from '@playwright/test';
import { mockConsole, nativeId } from './fixtures';
import type { AccountQuota } from '../src/api';

function quota(now = Date.now()): AccountQuota {
  return { status: 'supported', checkedAt: now, stale: false, blocked: false, windows: [
    { bucket: 'codex', window: 'primary', durationMins: 300, usedPercent: 42, resetsAt: now + 3_600_000, reached: false, usage: { from: now - 14_400_000, to: now, totalTokens: 4_000_000, requestCount: 4, usageKnownRequests: 4 } },
    { bucket: 'codex', window: 'secondary', durationMins: 10080, usedPercent: 48, resetsAt: now + 86_400_000, reached: false, usage: { from: now - 518_400_000, to: now, totalTokens: 13_900_000, requestCount: 10, usageKnownRequests: 10 } },
  ] };
}

test('quota reset countdown shows the local reset weekday only when at least 24 hours remain', async ({ page }) => {
  const now = await page.evaluate(() => new Date('2026-12-26T23:58:00').getTime());
  await page.clock.install({ time: now - 1000 });
  await page.clock.pauseAt(now);
  const state = await mockConsole(page);
  const data = quota(now);
  state.data.operations.accounts[0].quota = data;
  await page.goto('/?view=accounts');
  const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
  const countdown = cell.locator('.quota-reset-countdown');
  for (const [remaining, label] of [
    [3 * 86_400_000, '3 天后 · 周二重置'],
    [25 * 3_600_000, '1 天后 · 周一重置'],
    [86_400_000, '1 天后 · 周日重置'],
    [86_400_000 - 1, '23 小时后重置'],
    [3_600_000, '1 小时后重置'],
    [3_600_000 - 1, '60 分钟后重置'],
    [90_000, '2 分钟后重置'],
    [1, '1 分钟后重置'],
  ] as const) {
    data.windows[1].resetsAt = now + remaining;
    await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
    await expect(countdown).toHaveText(label);
    await expect(countdown).toHaveAttribute('data-unit', remaining >= 86_400_000 ? 'days' : remaining >= 3_600_000 ? 'hours' : 'minutes');
    await expect(countdown).toHaveAttribute('title', /^重置时间：/);
  }
  data.windows[0].resetsAt = null;
  data.windows[1].resetsAt = now + 90_000;
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(countdown).toHaveText('2 分钟后重置');
  await cell.getByRole('button', { name: '查看当前周期用量详情' }).focus();
  await expect(page.getByRole('tooltip').locator('.quota-reset-countdown')).toHaveText('2 分钟后重置');
  await page.clock.fastForward(60_000);
  await expect(countdown).toHaveText('1 分钟后重置');
  await page.clock.fastForward(60_000);
  await expect(countdown).toHaveCount(0);
  await expect(page.getByRole('tooltip')).toContainText('窗口已结束，等待刷新');
  data.windows[1].resetsAt = null;
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(countdown).toHaveCount(0);
});

test('visible quota cells share one minute timer, pause together and expire on time', async ({ page }) => {
  const now = Date.now();
  await page.clock.install({ time: now - 1000 });
  await page.clock.pauseAt(now);
  await page.addInitScript(() => {
    const schedule = window.setTimeout;
    const cancel = window.clearTimeout;
    const timers = new Set<number>();
    window.setTimeout = ((callback: TimerHandler, delay?: number, ...args: unknown[]) => {
      if (delay !== 60_000 || typeof callback !== 'function') return schedule(callback, delay, ...args);
      const id = schedule(() => { timers.delete(id); callback(...args); }, delay);
      timers.add(id);
      return id;
    }) as typeof window.setTimeout;
    window.clearTimeout = id => {
      if (typeof id === 'number') timers.delete(id);
      cancel(id);
    };
    Object.defineProperty(window, 'minuteTimers', { get: () => timers.size });
  });
  const state = await mockConsole(page, { count: 20 });
  for (const policy of state.data.operations.accounts) {
    policy.quota = quota();
    policy.quota.windows[0].resetsAt = now + 90_000;
    policy.quota.windows[1].resetsAt = now + 150_000;
  }
  const timers = () => page.evaluate(() => Reflect.get(window, 'minuteTimers'));
  const visibility = (hidden: boolean) => page.evaluate(value => {
    Object.defineProperty(document, 'hidden', { configurable: true, value });
    document.dispatchEvent(new Event('visibilitychange'));
  }, hidden);
  await page.goto('/?view=accounts');
  const labels = page.locator('.account-quota-cell .quota-reset-countdown');
  await expect(labels).toHaveCount(20);
  await expect.poll(timers).toBe(1);
  await page.locator('#account-' + nativeId + ' .quota-summary-trigger').focus();
  const tooltip = page.getByRole('tooltip');
  await expect(tooltip.locator('.quota-reset-countdown')).toHaveText(['2 分钟后重置', '3 分钟后重置']);
  // Keep the overview from rendering new data during the countdown.
  await page.route('**/api/overview?view=accounts', () => {});
  await visibility(true);
  await expect.poll(timers).toBe(0);
  await page.clock.fastForward(60_000);
  await expect(labels.first()).toHaveText('3 分钟后重置');
  await visibility(false);
  await expect(labels).toHaveText(Array(20).fill('2 分钟后重置'));
  await expect(tooltip.locator('.quota-reset-countdown')).toHaveText(['1 分钟后重置', '2 分钟后重置']);
  await page.clock.fastForward(30_000);
  await expect(tooltip).toContainText('窗口已结束，等待刷新');
  await expect.poll(timers).toBe(1);
  await page.clock.fastForward(60_000);
  await expect(labels).toHaveCount(0);
  await expect.poll(timers).toBe(0);
});

test('API accounts without usable quota show only unsupported while supported data stays visible', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].route!.auth = 'native-api-key';
  await page.goto('/?view=accounts');
  const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
  for (const status of ['unknown', 'unsupported', 'error', 'supported'] as const) {
    state.data.operations.accounts[0].quota = { status, stale: true, blocked: false, windows: [] };
    await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
    await expect(cell).toHaveText('周期用量不支持');
    await expect(cell.getByRole('button')).toHaveCount(0);
  }
  state.data.operations.accounts[0].quota = quota();
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(cell).toContainText('13.9M');
  await expect(cell).not.toContainText('不支持');
  state.data.operations.accounts[0].route!.auth = 'chatgpt';
  state.data.operations.accounts[0].quota = undefined;
  await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
  await expect(cell).toContainText('周期用量未知');
});

test('weekly usage and partial token total share one line when space allows', async ({ page }, info) => {
  await page.setViewportSize({ width: 1920, height: 1080 });
  const state = await mockConsole(page);
  const data = quota();
  data.windows[1].usage = { ...data.windows[1].usage!, totalTokens: 3_650_000, usageKnownRequests: 8 };
  data.windows[1].usedPercent = 90;
  data.windows[1].resetsAt = Date.now() + 90_000_000;
  data.windows = [data.windows[1]];
  data.resetCredits = { availableCount: 0, checkedAt: Date.now(), credits: [] };
  state.data.operations.accounts[0].quota = data;
  await page.goto('/?view=accounts');
  const cell = page.locator('#account-' + nativeId + ' .account-quota-cell');
  const total = cell.locator('.quota-summary-total');
  const rate = cell.locator('.quota-summary-meta .quota-rate');
  await expect(total).toHaveText('3.65MToken（部分）');
  await expect(rate).toHaveText('周使用率 90.0%');
  const left = (await total.boundingBox())!;
  const right = (await rate.boundingBox())!;
  expect(left.x + left.width).toBeLessThanOrEqual(right.x);
  expect(Math.abs(left.y + left.height / 2 - (right.y + right.height / 2))).toBeLessThan(5);
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  await cell.screenshot({ path: info.outputPath('weekly-usage.png') });
});

test('current cycle summary uses the longest window and hover exposes each window without adding them', async ({ page }, testInfo) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].quota = quota();
  await page.goto('/?view=accounts');
  const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
  await expect(cell).toContainText('13.9M');
  await expect(cell).not.toContainText('17.9M');
  await expect(cell.locator('.quota-summary-meta .quota-rate')).toHaveText('周使用率 48.0%');
  await expect(page.getByRole('tooltip')).toHaveCount(0);
  await cell.getByRole('button', { name: '查看当前周期用量详情' }).hover();
  const tooltip = page.getByRole('tooltip');
  await expect(tooltip).toBeVisible();
  await expect(tooltip).toContainText('4M Token');
  await expect(tooltip).toContainText('13.9M Token');
  await expect(tooltip.getByRole('progressbar', { name: '5 小时额度使用率' })).toHaveAttribute('value', '42');
  await expect(tooltip).toContainText('重置时间');
  await tooltip.hover();
  await expect(tooltip).toBeVisible();
  await page.screenshot({ path: testInfo.outputPath('quota-usage-light.png'), animations: 'disabled' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  await page.screenshot({ path: testInfo.outputPath('quota-usage-dark.png'), animations: 'disabled' });
  await page.keyboard.press('Escape');
  await expect(tooltip).toHaveCount(0);
  await cell.getByRole('button', { name: '查看当前周期用量详情' }).focus();
  await expect(tooltip).toBeVisible();
  await page.keyboard.press('Tab');
  await expect(tooltip).toHaveCount(0);
});

test('expired periods are not carried forward and missing usage is not displayed as zero', async ({ page }) => {
  const state = await mockConsole(page);
  const data = quota();
  data.windows[1].resetsAt = Date.now() - 1;
  data.windows[1].usedPercent = 95;
  data.windows[0].usage = null;
  data.stale = true;
  state.data.operations.accounts[0].quota = data;
  await page.goto('/?view=accounts');
  const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
  await expect(cell.locator('.quota-summary-meta .quota-rate')).toHaveText('5 小时使用率 42.0%');
  await expect(cell.locator('.quota-summary-total')).toHaveText('未知Token');
  await expect(cell.locator('.quota-mini-track').nth(1)).toHaveClass('quota-mini-track neutral');
  await cell.getByRole('button', { name: '查看当前周期用量详情' }).click();
  await expect(page.getByRole('tooltip')).toContainText('窗口已结束，等待刷新');
  await expect(page.getByRole('tooltip')).not.toContainText('13.9M');
  await expect(page.getByRole('tooltip').locator('.quota-tooltip-window').nth(1)).toHaveClass('quota-tooltip-window neutral');
});

for (const width of [375, 1440]) for (const theme of ['light', 'dark'] as const) {
  test(`low remaining quota warns for either current window in the list and details (${width} ${theme})`, async ({ page }, info) => {
    await page.setViewportSize({ width, height: 1000 });
    const state = await mockConsole(page);
    const data = quota();
    data.windows[0].usedPercent = 95;
    data.windows[1].usedPercent = 90;
    state.data.operations.accounts[0].quota = data;
    await page.goto('/?view=accounts');
    await page.evaluate(value => { document.documentElement.dataset.theme = value; }, theme);
    const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
    const warning = theme === 'light' ? 'rgb(135, 91, 22)' : 'rgb(237, 199, 133)';
    const error = theme === 'light' ? 'rgb(178, 54, 54)' : 'rgb(255, 175, 169)';
    await expect(cell.locator('.quota-summary-meta .quota-rate')).toHaveClass('quota-rate success');
    await expect(cell).not.toContainText('额度不足');
    await expect(cell.locator('.quota-mini-track > span').first()).toHaveCSS('background-color', warning);
    await cell.getByRole('button', { name: '查看当前周期用量详情' }).focus();
    const tooltip = page.getByRole('tooltip');
    await expect(tooltip.locator('.quota-rate').first()).toHaveCSS('color', warning);
    await expect(tooltip.getByRole('progressbar').first()).toHaveCSS('accent-color', warning);
    await page.screenshot({ path: info.outputPath(`low-quota-tooltip-${theme}.png`) });
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: '展开详情：本机 Codex' }).click();
    const panel = page.locator('.account-insights .account-quota-panel');
    await expect(panel.locator('> p.quota-rate')).toHaveText('剩余 5.0%');
    await expect(panel.locator('> .section-heading')).toHaveCSS('padding', '0px');
    await expect(panel.locator('> p.quota-rate')).toHaveCSS('color', warning);
    await expect(panel.locator('.quota-window .quota-rate').first()).toHaveText('已用 95.0%');
    await expect(panel.locator('.quota-window .quota-rate').first()).toHaveCSS('color', warning);
    await expect(panel.getByRole('progressbar').first()).toHaveCSS('accent-color', warning);
    await expect(panel.locator('.quota-window').nth(1)).toHaveClass('quota-window success');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.screenshot({ path: info.outputPath(`low-quota-details-${theme}.png`), fullPage: true });

    data.windows[0].usedPercent = 100;
    await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
    await expect(cell).not.toContainText('额度已耗尽');
    await expect(cell.locator('.quota-mini-track > span').first()).toHaveCSS('background-color', error);
    await expect(panel.getByRole('progressbar').first()).toHaveCSS('accent-color', error);

    data.windows[0].usedPercent = 90.01;
    await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
    await expect(cell.locator('.quota-mini-track > span').first()).toHaveCSS('background-color', warning);
    await expect(panel.getByRole('progressbar').first()).toHaveCSS('accent-color', warning);

    data.windows[0].usedPercent = null;
    await page.getByRole('button', { name: '刷新账号数据', exact: true }).click();
    await expect(cell.locator('.quota-mini-track').first()).toHaveClass('quota-mini-track neutral');
    await expect(panel.locator('.quota-window').first()).toHaveClass('quota-window neutral');
  });
}

test('keyboard focus replaces another account hover tooltip', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[0].quota = quota();
  await page.goto('/?view=accounts');
  const triggers = page.getByRole('button', { name: '查看当前周期用量详情', exact: true });
  const tooltip = page.getByRole('tooltip');
  await triggers.nth(0).hover();
  await expect(tooltip).toContainText('13.9M Token');
  await triggers.nth(1).focus();
  await expect(tooltip).toHaveCount(1);
  await expect(tooltip).toContainText('额度未知');
  await expect(tooltip).not.toContainText('13.9M Token');
  await triggers.nth(0).focus();
  await expect(tooltip).toHaveCount(1);
  await expect(tooltip).toContainText('13.9M Token');
  await page.keyboard.press('Tab');
  await expect(tooltip).toHaveCount(0);
});

test('partial totals are identified and a zero total remains visible on mobile', async ({ page }, testInfo) => {
  await page.setViewportSize({ width: 375, height: 812 });
  const state = await mockConsole(page);
  const data = quota();
  data.windows[1].usage = { ...data.windows[1].usage!, totalTokens: 0, usageKnownRequests: 8 };
  state.data.operations.accounts[0].quota = data;
  await page.goto('/?view=accounts');
  const cell = page.locator(`#account-${nativeId} .account-quota-cell`);
  await expect(cell.locator('.quota-summary-total')).toHaveText('0Token（部分）');
  await cell.getByRole('button', { name: '查看当前周期用量详情' }).click();
  const tooltip = page.getByRole('tooltip');
  await expect(tooltip).toContainText('2 个请求尚无完整 Token 用量');
  await page.evaluate(() => window.scrollBy(0, 12));
  await expect(tooltip).toBeVisible();
  const bounds = await tooltip.boundingBox();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(375);
  expect(bounds!.y).toBeGreaterThanOrEqual(0);
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(812);
  await page.screenshot({ path: testInfo.outputPath('quota-usage-mobile.png'), animations: 'disabled' });
  await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
  await expect(tooltip).toHaveCount(0);
});
