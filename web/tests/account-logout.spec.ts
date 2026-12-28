import { test, expect, type Page } from '@playwright/test';
import { mockConsole, oauthId } from './fixtures';

const login = '/?view=accounts&account=' + oauthId + '&section=login';
const button = (page: Page, name: string) => page.getByRole('button', { name, exact: true });
const confirm = async (page: Page, name: string) => {
  await button(page, name).click();
  await button(page, '确认' + name).click();
};

test('logout explains shared credentials, can be cancelled and posts exactly once on mobile', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto(login);
  await button(page, '登出账户').click();
  const dialog = page.getByRole('dialog', { name: '登出账户' });
  await expect(dialog).toContainText('独立测试账户');
  await expect(dialog).toContainText('共用这份凭据');
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth + 1)).toBe(true);
  await button(page, '取消').click();
  await expect(dialog).toHaveCount(0);
  expect(state.writes).toEqual([]);
  await confirm(page, '登出账户');
  await expect(page.getByText(/Codex 已执行登出，未提供远程撤销结果/)).toBeVisible();
  await expect(page.getByText('尚未配置 · 可导入已有凭据')).toBeVisible();
  await expect(button(page, '登出账户')).toHaveCount(0);
  await expect(button(page, '清除本地凭据')).toHaveCount(0);
  expect(state.writes).toEqual([
    { path: '/accounts/' + oauthId + '/logout', body: { revision: 1 } },
  ]);
  expect(state.data.operations.accounts[1].route).toBeUndefined();
});

for (const [source, action] of [
  ['managed', '清除本地凭据'],
  ['native-login', '清除本地凭据'],
  ['external', '清除本地凭据'],
  ['desktop', '解除桌面绑定'],
  ['siwc', '退出 SIWC'],
] as const) {
  test(
    source + ' offers only appropriate actions and targets the correct endpoint',
    async ({ page }) => {
      const state = await mockConsole(page);
      const account = state.data.accounts[1];
      account.credentialSource = source;
      if (source === 'siwc') account.source = 'siwc';
      await page.goto(login);
      await expect(button(page, action)).toBeEnabled();
      await expect(button(page, '登出账户')).toHaveCount(
        source === 'managed' || source === 'native-login' ? 1 : 0,
      );
      if (action !== '清除本地凭据') await expect(button(page, '清除本地凭据')).toHaveCount(0);
      await confirm(page, action);
      await expect(button(page, action)).toHaveCount(0);
      expect(state.writes).toEqual([
        {
          path: '/accounts/' + oauthId + (source === 'siwc' ? '/logout' : '/credentials'),
          body: { revision: 1 },
        },
      ]);
      expect(account.credentialSource).toBeNull();
    },
  );
}

test('clearing an API key keeps the upstream settings and requires a replacement key', async ({
  page,
}) => {
  const state = await mockConsole(page);
  const account = state.data.accounts[1];
  account.source = account.credentialSource = 'api-key';
  account.upstream = {
    hasApiKey: true,
    baseUrl: 'https://api.example.test/v1',
    transport: 'ws-first',
  };
  await page.goto(login);
  await expect(button(page, '清除本地密钥')).toBeEnabled();
  await expect(button(page, '登出账户')).toHaveCount(0);
  await confirm(page, '清除本地密钥');
  await expect(page.getByText(/请填写上游 API 密钥，保存后再启用账户/)).toBeVisible();
  await expect(page.getByLabel('基础 URL')).toHaveValue('https://api.example.test/v1');
  await expect(page.getByRole('radio', { name: 'WS 优先' })).toBeChecked();
  await button(page, '保存上游配置').click();
  await expect(page.getByText('请输入有效的 API 密钥。', { exact: true })).toBeVisible();
  expect(state.writes).toEqual([
    { path: '/accounts/' + oauthId + '/credentials', body: { revision: 1 } },
  ]);
});

test('a configuration change during confirmation invalidates the original choice', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto(login);
  await button(page, '登出账户').click();
  const submit = button(page, '确认登出账户');
  await expect(submit).toBeEnabled();
  state.data.operations.revision++;
  await expect(submit).toBeDisabled({ timeout: 10000 });
  await expect(page.getByText('配置已更新，请关闭窗口后重新确认。')).toBeVisible();
  expect(state.writes).toEqual([]);
});

test('queued work prevents local removal and logout', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.accounts[1].queued = 1;
  await page.goto(login);
  await expect(button(page, '登出账户')).toBeDisabled();
  await expect(button(page, '清除本地凭据')).toBeDisabled();
});

for (const [remote, message] of [
  ['nativeFailed', '原生登出请求失败，远程撤销未确认'],
  ['nativeUnavailable', '无法启动 Codex，未发起远程登出'],
  ['siwcUnconfirmed', '远程撤销未确认。请在 ChatGPT 设置中断开应用'],
] as const) {
  test(remote + ' warns without replaying the action', async ({ page }) => {
    const state = await mockConsole(page);
    const account = state.data.accounts[1];
    if (remote === 'siwcUnconfirmed') account.source = account.credentialSource = 'siwc';
    let requests = 0;
    await page.route('**/api/accounts/*/logout', (route) => {
      expect(route.request().method()).toBe('POST');
      requests++;
      account.credentialSource = null;
      return route.fulfill({ json: { ok: true, recorded: true, warning: null, remote } });
    });
    await page.goto(login);
    await confirm(page, remote === 'siwcUnconfirmed' ? '退出 SIWC' : '登出账户');
    await expect(page.getByText(message)).toBeVisible();
    expect(requests).toBe(1);
    expect(state.writes).toEqual([]);
  });
}
