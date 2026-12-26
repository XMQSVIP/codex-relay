import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

test('service log settings are independent of raw capture and clear requires confirmation', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '服务日志' });
  const level = panel.getByLabel('日志等级');
  await expect(level).toHaveValue('INFO');
  await expect(panel).toContainText('20 MiB');
  await panel.getByLabel('每类备份数').fill('0');
  await panel.getByLabel('保留天数').fill('7');
  await panel.getByLabel('单文件 MiB').fill('2');
  await expect(panel).toContainText('4 MiB');
  await level.selectOption('WARN');
  const save = panel.getByRole('button', { name: '保存日志设置' });
  await save.click();
  await expect.poll(() => state.logs.revision).toBe(1);
  await level.selectOption('DEBUG');
  await save.click();
  await expect(panel).toContainText('调试中');
  await expect(panel).toContainText('恢复 WARN');
  expect(state.logs).toMatchObject({ retentionDays: 7, backups: 0, fileMiB: 2, level: 'DEBUG' });
  expect(state.debug.enabled).toBe(false);
  const clear = panel.getByRole('button', { name: '清空服务日志' });
  page.once('dialog', (dialog) => dialog.dismiss());
  await clear.click();
  expect(state.writes).toHaveLength(2);
  page.once('dialog', (dialog) => dialog.accept());
  await clear.click();
  await expect
    .poll(() => state.writes.at(-1))
    .toEqual({ path: '/settings/service-log/clear', body: { confirmed: true } });
});
test('console mode only offers level controls', async ({ page }) => {
  const state = await mockConsole(page);
  state.logs.fileLogging = false;
  await page.goto('/?view=settings&tab=diagnostics');
  await expect(page.getByText('当前输出到控制台', { exact: false })).toBeVisible();
  await expect(page.getByRole('button', { name: '清空服务日志' })).toHaveCount(0);
  await page.getByLabel('日志等级').selectOption('OFF');
  await page.getByRole('button', { name: '保存日志设置' }).click();
  await expect.poll(() => state.logs.level).toBe('OFF');
});
