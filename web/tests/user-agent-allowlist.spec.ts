import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [390, 1440]) {
  test(`model client UA allowlist saves, restores and clears at ${width}px`, async ({
    page,
  }, info) => {
    const state = await mockConsole(page);
    await page.setViewportSize({ width, height: 900 });
    await page.goto('/?view=settings&tab=security');
    const group = page.getByRole('group', { name: '模型请求 UA 白名单' });
    const input = group.getByLabel('允许的 User-Agent（UA）');
    const regex = group.getByRole('switch', { name: '使用正则表达式' });
    const save = page.getByRole('button', { name: '保存设置' });
    await expect(input).toHaveValue('');
    await expect(regex).not.toBeChecked();
    const login = await page.getByRole('group', { name: '后台登录' }).boundingBox();
    const external = await page.getByRole('group', { name: '外部访问' }).boundingBox();
    const ua = await group.boundingBox();
    if (width === 1440) {
      expect(ua!.x).toBeGreaterThan(login!.x + login!.width);
      expect(ua!.y).toBeCloseTo(login!.y, 0);
    } else {
      expect(ua!.y).toBeGreaterThan(external!.y + external!.height);
    }
    await input.fill('SDK.1\n\n My App/1.0 ');
    await save.click();
    await expect
      .poll(() => state.access.userAgentAllowlist)
      .toEqual({ regex: false, rules: ['SDK.1', 'My App/1.0'] });
    await expect(input).toHaveValue('SDK.1\nMy App/1.0');
    await regex.check();
    await expect(input).toHaveValue('SDK.1\nMy App/1.0');
    const patterns = ['^Codex/', '(?i)^my-app/\\d+'];
    await input.fill(patterns.join('\n'));
    await save.click();
    await expect
      .poll(() => state.access.userAgentAllowlist)
      .toEqual({ regex: true, rules: patterns });
    await page.reload();
    await expect(input).toHaveValue(patterns.join('\n'));
    await expect(regex).toBeChecked();
    await group.screenshot({ path: info.outputPath('user-agent.png') });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
    await input.fill('x'.repeat(513));
    await expect(save).toBeDisabled();
    await input.fill(Array.from({ length: 33 }, (_, i) => 'UA-' + i).join('\n'));
    await expect(group.getByRole('alert')).toContainText('32');
    await expect(save).toBeDisabled();
    await page.getByRole('button', { name: '还原设置' }).click();
    await expect(input).toHaveValue(patterns.join('\n'));
    await input.clear();
    await save.click();
    await expect.poll(() => state.access.userAgentAllowlist.rules).toEqual([]);
  });
}

test('enabling regex suggests the desktop UA prefix only for an empty draft', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings&tab=security');
  const input = page.getByLabel('允许的 User-Agent（UA）');
  const regex = page.getByRole('switch', { name: '使用正则表达式' });
  const save = page.getByRole('button', { name: '保存设置' });

  await regex.check();
  await expect(input).toHaveValue('^Codex Desktop/');
  expect(state.access.userAgentAllowlist).toEqual({ regex: false, rules: [] });
  await regex.uncheck();
  await expect(input).toHaveValue('');
  await regex.check();
  await input.fill('^SDK/');
  await regex.uncheck();
  await regex.check();
  await expect(input).toHaveValue('^SDK/');

  await regex.uncheck();
  await input.fill('  \n ');
  await regex.check();
  await expect(input).toHaveValue('^Codex Desktop/');
  await save.click();
  await expect
    .poll(() => state.access.userAgentAllowlist)
    .toEqual({ regex: true, rules: ['^Codex Desktop/'] });
  await page.reload();
  await expect(input).toHaveValue('^Codex Desktop/');
  await input.clear();
  await save.click();
  await expect.poll(() => state.access.userAgentAllowlist.rules).toEqual([]);
  await page.reload();
  await expect(regex).toBeChecked();
  await expect(input).toHaveValue('');
});

test('invalid regex keeps the draft, shows the server error and allows correction', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.access.userAgentAllowlist = { regex: true, rules: ['^App/'] };
  await page.goto('/?view=settings&tab=security');
  const input = page.getByLabel('允许的 User-Agent（UA）');
  const save = page.getByRole('button', { name: '保存设置' });
  await input.fill('^App/\n[');
  await page.route(
    '**/api/settings/access',
    (route) =>
      route.fulfill({
        status: 400,
        json: {
          error: {
            code: 'INVALID_INPUT',
            message: '第 2 条 UA 正则表达式无效或过于复杂，请检查后重试。',
          },
        },
      }),
    { times: 1 },
  );
  await save.click();
  await expect(page.getByRole('alert')).toContainText('第 2 条 UA');
  await expect(input).toHaveValue('^App/\n[');
  await input.fill('^App/\n^SDK/');
  await save.click();
  await expect.poll(() => state.access.userAgentAllowlist.rules).toEqual(['^App/', '^SDK/']);
});
