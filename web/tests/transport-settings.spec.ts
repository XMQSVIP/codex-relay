import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('mixes paths per account, keeps choices on rollback and validates manual UA', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  await page.getByRole('link', { name: '上游传输' }).click();
  await expect(
    page.getByText(/客户端视频读取.*独立生图与编辑.*蒙版与流式输出取决于上游/),
  ).toBeVisible();
  await expect(page.getByText(/PDF、DOCX、XLSX/)).toBeVisible();
  await expect(page.getByText(/可以先勾选并保存，再登录或导入凭据/)).toBeVisible();
  await expect(page.getByText(/SIWC 账户也可选择 B/)).toBeVisible();
  await expect(page.getByText(/不支持的请求直接报错，不会转交 A/)).toBeVisible();
  const master = page.getByLabel('启用 B 方案（实验）');
  const first = page.getByLabel('测试账户甲 使用 B 方案');
  const second = page.getByLabel('测试账户乙 使用 B 方案');
  const save = page.getByRole('button', { name: '保存更改' });
  await expect(master).not.toBeChecked();
  await expect(first).toBeDisabled();
  await master.check();
  await expect(save).toBeDisabled();
  await second.check();
  await expect(page.getByText('A · app-server')).toHaveCount(1);
  await expect(page.getByText('B · 官方传输')).toHaveCount(1);
  await page.getByLabel('上游协议').selectOption('sse');
  await page.getByLabel('UA 来源').selectOption('manual');
  const ua = page.getByRole('textbox', { name: '完整 UA' });
  await ua.fill('非法值');
  await expect(save).toBeDisabled();
  await ua.fill('Example/2.0 (test)');
  await save.click();
  await expect(save).toBeDisabled();
  await expect
    .poll(() => state.transport.settings)
    .toEqual({
      enabled: true,
      accountIds: [state.transport.accounts[1].id],
      mode: 'sse',
      userAgent: 'Example/2.0 (test)',
      revision: 1,
    });
  await page.reload();
  await expect(first).not.toBeChecked();
  await expect(second).toBeChecked();
  await expect(ua).toHaveValue('Example/2.0 (test)');
  await first.check();
  await second.uncheck();
  await page.getByLabel('UA 来源').selectOption('auto');
  await save.click();
  await expect.poll(() => state.transport.settings.revision).toBe(2);
  await master.uncheck();
  await save.click();
  await expect.poll(() => state.transport.settings.enabled).toBe(false);
  expect(state.transport.settings.accountIds).toEqual([state.transport.accounts[0].id]);
  expect(state.transport.settings.userAgent).toBeNull();
  await expect(page.getByText('A · app-server')).toHaveCount(2);
});

test('stale edit cannot overwrite changes in another tab on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 740 });
  const state = await mockConsole(page);
  await page.goto('/?view=settings&tab=transport');
  await page.getByLabel('启用 B 方案（实验）').check();
  await page.getByLabel('测试账户乙 使用 B 方案').check();
  state.transport.settings.revision++;
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect(page.getByText('上游传输设置已变化，请重新加载。')).toBeVisible();
  await page.getByRole('button', { name: '放弃更改并重新加载' }).click();
  await expect(page.getByLabel('启用 B 方案（实验）')).not.toBeChecked();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
});

test('standard development binary does not offer unusable controls', async ({ page }) => {
  const state = await mockConsole(page);
  state.transport.coreVersion = null;
  await page.goto('/?view=settings&tab=transport');
  await expect(page.getByText(/当前构建仅支持原有模式/)).toBeVisible();
  await expect(page.getByLabel('启用 B 方案（实验）')).toHaveCount(0);
});

test('reads desktop and backend versions from the configured UA without changing it', async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 820 });
  const state = await mockConsole(page);
  const example =
    'Codex Desktop/0.180.0-alpha.5.1 (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 26.1218.51550)';
  state.transport.automaticUserAgent = example;
  await page.goto('/?view=settings&tab=transport');
  const preview = page.getByLabel('UA 解析结果');
  await expect(preview.locator('dd')).toHaveText([
    'Codex Desktop',
    '26.1218.51550',
    '0.180.0-alpha.5.1',
  ]);
  await page.getByLabel('UA 来源').selectOption('manual');
  const ua = page.getByRole('textbox', { name: '完整 UA' });
  await ua.fill('Example/2.0 (test)');
  await expect(preview.locator('dd')).toHaveText(['Example', '2.0']);
  await ua.fill('Codex Desktop/0.18');
  await expect(preview.locator('dd')).toHaveText(['Codex Desktop', '未提供', '0.18']);
  await ua.fill('Sample/2.1 (Other; 1.8)');
  await expect(preview.locator('dd')).toHaveText(['Sample', '2.1']);
  for (const value of ['Custom value', 'bad(prefix)/1.0', 'client/']) {
    await ua.fill(value);
    await expect(preview).toHaveCount(0);
    await expect(page.getByRole('alert')).toContainText('省略 originator');
    await expect(page.getByRole('button', { name: '保存更改' })).toBeEnabled();
  }
  await ua.fill(
    example.replace('0.180.0-alpha.5.1', '0.181.0').replace('26.1218.51550', '27.1201.12'),
  );
  await expect(preview.locator('dd')).toHaveText(['Codex Desktop', '27.1201.12', '0.181.0']);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect.poll(() => state.transport.settings.userAgent).toBe(await ua.inputValue());
  expect(state.transport.coreVersion).toEqual('0.180.0-alpha.5.1');
});

test('warns for an unrecognized manual UA without blocking a valid save', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 820 });
  const state = await mockConsole(page);
  await page.goto('/?view=settings&tab=transport');
  await page.getByLabel('启用 B 方案（实验）').check();
  await page.getByLabel('测试账户乙 使用 B 方案').check();
  const source = page.getByLabel('UA 来源');
  const save = page.getByRole('button', { name: '保存更改' });
  await source.selectOption('manual');
  const ua = page.getByRole('textbox', { name: '完整 UA' });
  const warning = page.locator('.transport-options').getByRole('alert');
  for (const value of ['', '   ', '非法值', 'a'.repeat(1025)]) {
    await ua.fill(value);
    await expect(save).toBeDisabled();
    await expect(warning).toContainText('可打印 ASCII');
  }
  await ua.fill('MyCustomClient');
  await expect(ua).toHaveAccessibleDescription(/无法识别.*请求头和正文中省略 originator/);
  await expect(warning).toContainText('Example/2.0');
  await expect(save).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
  await save.click();
  await expect(page.locator('.toast-warning').getByRole('alert')).toContainText('已保存');
  await expect(page.locator('.toast-success')).toHaveCount(0);
  expect(state.transport.settings.userAgent).toBe('MyCustomClient');
  await page.reload();
  await expect(warning).toContainText('按原值发送 UA');
  await ua.fill('MyCustomClient/1.0');
  await expect(warning).toHaveCount(0);
  await expect(ua).not.toHaveAttribute('aria-describedby');
  await page.getByRole('button', { name: '撤销更改' }).click();
  await expect(warning).toContainText('无法识别');
  await source.selectOption('auto');
  await expect(warning).toHaveCount(0);
  await save.click();
  await expect(page.locator('.toast-success')).toContainText('上游传输已保存');
  await expect(page.locator('.toast-warning')).toHaveCount(0);
});

test('creates an isolated account before choosing B without starting a login', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  await page.getByRole('button', { name: '添加账户', exact: true }).click();
  await page.getByLabel('账户备注', { exact: false }).fill('待选 B');
  await page.getByRole('button', { name: '仅创建，稍后登录' }).click();
  await expect(page.locator('.detail-heading h2')).toHaveText('待选 B');
  expect(state.writes.filter((item) => item.path === '/accounts')).toHaveLength(1);
  expect(state.writes.some((item) => item.path.endsWith('/login'))).toBe(false);
  await expect(page.getByRole('button', { name: '使用 ChatGPT 登录', exact: true })).toBeVisible();
});
