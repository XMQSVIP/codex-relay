import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('the sidebar waits for the running service version', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.version += '-fixture';
  let release!: () => void;
  const ready = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/api/overview**', async route => {
    await ready;
    await route.fallback();
  });
  await page.goto('/?view=groups');
  const sidebar = page.locator('.sidebar-version');
  await expect(sidebar).toHaveText('本机中转站');
  release();
  await expect(sidebar.locator('small')).toHaveText('v' + state.data.version);
});

for (const width of [390, 1440]) test(`sidebar shutdown confirms and preserves keyboard focus at ${width}px`, async ({ page }, testInfo) => {
  await page.setViewportSize({ width, height: 1000 });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  const state = await mockConsole(page);
  await page.goto('/?view=groups');
  const sidebar = page.locator('aside.sidebar');
  if (width < 761) await page.getByRole('button', { name: '展开导航菜单', exact: true }).click();
  const trigger = sidebar.getByRole('button', { name: '停止中转站', exact: true });
  await expect(trigger).toBeVisible();
  await expect(trigger).toHaveText('');
  await expect(trigger).toHaveAttribute('title', '停止中转站');
  await sidebar.screenshot({ path: testInfo.outputPath('sidebar-service-control.png') });
  await trigger.click();
  const dialog = page.getByRole('dialog', { name: '停止或重启中转站？', exact: true });
  const cancel = dialog.getByRole('button', { name: '继续运行', exact: true });
  const confirm = dialog.getByRole('button', { name: '确认停止', exact: true });
  await expect(dialog).toBeVisible();
  await expect(cancel).toBeFocused();
  await page.keyboard.press('Tab');
  const restart = dialog.getByRole('button', { name: '确认重启' });
  await expect(restart).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(confirm).toBeFocused();
  await page.keyboard.press('Shift+Tab');
  await expect(restart).toBeFocused();
  await page.keyboard.press('Shift+Tab');
  await expect(cancel).toBeFocused();
  await dialog.screenshot({ path: testInfo.outputPath('shutdown-confirmation.png') });
  await page.keyboard.press('Escape');
  await expect(dialog).not.toBeVisible();
  await expect(trigger).toBeFocused();
  expect(state.writes.filter(item => item.path === '/service/stop')).toHaveLength(0);
  if (width < 761) await expect(sidebar).toHaveAttribute('aria-modal', 'true');
  await trigger.click();
  await cancel.click();
  await expect(trigger).toBeFocused();
  await trigger.click();
  await confirm.click();
  await expect(page.getByRole('heading', { name: '中转站正在停止', exact: true })).toBeVisible();
  expect(state.writes.filter(item => item.path === '/service/stop')).toHaveLength(1);
});

test('restart waits for a fresh session and returns to the same view', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=groups');
  await page.getByRole('button', { name: '停止中转站' }).click();
  let probes = 0;
  await page.route('**/api/session', route => ++probes === 1 ? route.fulfill({ status: 503, json: {} }) : route.fallback());
  await page.getByRole('button', { name: '确认重启' }).click();
  await expect(page.getByRole('heading', { name: '中转站正在重启' })).toBeVisible();
  await expect(page.getByRole('button', { name: '停止中转站' })).toBeEnabled();
  expect(probes).toBeGreaterThanOrEqual(3);
  await expect(page).toHaveURL(/view=groups/);
  expect(state.writes.filter(item => item.path.startsWith('/service/')).map(item => item.path)).toEqual(['/service/restart']);
});
