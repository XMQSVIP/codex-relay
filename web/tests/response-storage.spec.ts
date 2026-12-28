import { test, expect } from '@playwright/test';
import { mockConsole, responseBindings } from './fixtures';

test('shows persistent routing fingerprints separately from chat bodies', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.responseBindings = responseBindings();
  await page.goto('/?view=statistics');
  const storage = page.locator('.storage-status');
  await storage.locator('summary').click();
  await expect(storage).toContainText('续聊账户绑定');
  await expect(storage).toContainText('2 个原生会话 · 3 个历史指纹');
  await expect(storage).toContainText('2 条上游响应和搜索绑定');
  await expect(storage).toContainText('加密内容 3/4（75.0%）');
  await expect(storage).toContainText('条目 ID 0/2（0.0%）');
  await expect(storage).toContainText('引用别名 暂无查询');
  await page.setViewportSize({width: 320, height: 820});
  expect(await storage.evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
  await expect(storage).toContainText('保留 15 天，重启后仍可识别原账户');
  await expect(storage).toContainText('聊天正文不写入本地数据库');
  await expect(storage).not.toContainText('undefined');
  await expect(storage).not.toContainText('重启失效');
});

test('binding status failures do not show misleading counts', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.responseBindings = { persistent: true, bodiesStored: false, error: 'RESPONSE_STORAGE' };
  await page.goto('/?view=statistics');
  const storage = page.locator('.storage-status');
  await storage.locator('summary').click();
  await expect(storage).toContainText('暂时无法读取账户绑定状态');
  await expect(storage).not.toContainText('NaN');
});
