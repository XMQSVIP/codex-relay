import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const mode of ['login', 'import','siwc'] as const) {
  test(`${mode} creation waits for refreshed accounts before navigation`, async ({ page }) => {
    await page.clock.install();
    const state = await mockConsole(page);
    await page.goto('/?view=accounts');
    await page.getByRole('button', { name: '添加账户', exact: true }).click();
    await page.getByRole('radio', { name: mode==='siwc'?'使用 ChatGPT 套餐（SIWC 实验）':mode === 'login' ? '登录其他 ChatGPT 账户' : '导入凭据', exact: true }).check();
    await page.getByLabel('账户备注', { exact: false }).fill('新建账户');
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    let refreshing = false;
    await page.route('**/api/overview?view=accounts', async route => { refreshing = true; await gate; await route.fallback(); });
    await page.getByRole('button', { name: mode==='siwc'?'Continue with ChatGPT':mode === 'login' ? '创建并继续登录' : '创建并导入凭据', exact: true }).click();
    await expect.poll(() => refreshing).toBe(true);
    await expect(page.getByRole('dialog')).toBeVisible();
    expect(new URL(page.url()).searchParams.has('account')).toBe(false);
    await expect(page.getByRole('heading', { name: '账户不存在' })).toHaveCount(0);
    release();
    await expect(page.locator('.detail-heading h2')).toHaveText('新建账户');
    await expect(page.getByRole('heading', { name: '账户不存在' })).toHaveCount(0);
    const id = new URL(page.url()).searchParams.get('account');
    if (mode === 'siwc') {
      await expect(page.getByRole('link', {name:'Continue with ChatGPT'})).toHaveAttribute('href','https://auth.example.test');
      await expect(page.getByRole('link', {name:'管理用量'})).toHaveAttribute('href','https://chatgpt.com/settings/usage');
      await expect(page.getByRole('button', {name: /使用设备码登录|复制授权链接/})).toHaveCount(0);
      expect(state.writes.filter(item=>item.path.endsWith('/login'))).toEqual([{path:'/accounts/'+id+'/login',body:{kind:'siwc'}}]);
      await page.getByText('高级能力', { exact: true }).click();
      await expect(page.getByText(/可尝试显式压缩/)).toBeVisible();
    } else if (mode === 'login') {
      await expect(page.getByRole('link', { name: '打开授权页面' })).toHaveAttribute('href', 'https://auth.example.test');
      await expect(page.getByRole('button', { name: /使用 ChatGPT 登录|使用设备码登录|使用本机 Codex/ })).toHaveCount(0);
      await expect(page.getByRole('heading', { name: '凭据管理' })).toHaveCount(0);
      await page.reload();
      await expect(page.getByRole('heading', { name: '等待浏览器授权' })).toBeVisible();
      expect(state.writes.filter(item => item.path.endsWith('/login'))).toEqual([{ path: `/accounts/${id}/login`, body: { kind: 'chatgpt' } }]);
    } else {
      await expect(page.getByLabel('选择凭据文件')).toBeEnabled();
      expect(state.writes.some(item => item.path.endsWith('/login'))).toBe(false);
    }
  });
}

test('creation refresh failure retries without creating a second account', async ({ page }) => {
  await page.clock.install();
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  await page.getByRole('button', { name: '添加账户', exact: true }).click();
  const first = page.getByRole('dialog').getByRole('radio').first();
  await expect(first).toHaveAccessibleName('登录其他 ChatGPT 账户');
  await expect(first).toBeChecked();
  await page.getByLabel('账户备注', { exact: false }).fill('只创建一次');
  state.offline = true;
  await page.getByRole('button', { name: '创建并继续登录' }).click();
  await expect(page.getByRole('alert')).toContainText('账户已创建，但列表刷新失败');
  expect(new URL(page.url()).searchParams.has('account')).toBe(false);
  state.offline = false;
  await page.getByRole('button', { name: '重试刷新账户' }).click();
  await expect(page.locator('.detail-heading h2')).toHaveText('只创建一次');
  expect(state.writes.filter(item => item.path === '/accounts')).toHaveLength(1);
  await expect(page.getByRole('link', { name: '打开授权页面' })).toBeVisible();
  expect(state.writes.filter(item => item.path.endsWith('/login'))).toHaveLength(1);
});

test('device login starts directly from the add account dialog on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 720 });
  const state = await mockConsole(page);
  await page.goto('/?view=accounts');
  await page.getByRole('button', { name: '添加账户', exact: true }).click();
  await page.getByRole('radio', { name: '登录其他 ChatGPT 账户' }).check();
  expect(await page.getByRole('dialog').evaluate(dialog => dialog.scrollWidth <= dialog.clientWidth)).toBe(true);
  await page.getByRole('button', { name: '使用设备码登录' }).click();
  await expect(page.getByText('TEST-1234', { exact: true })).toBeVisible();
  await expect(page.getByRole('link', { name: '打开授权页面' })).toHaveAttribute('href', 'https://auth.example.test/device');
  const id = new URL(page.url()).searchParams.get('account');
  expect(state.writes.filter(item => item.path.endsWith('/login'))).toEqual([{ path: `/accounts/${id}/login`, body: { kind: 'chatgptDeviceCode' } }]);
});

test('a failed login start keeps the new account available for device login', async ({ page }) => {
  const state = await mockConsole(page);
  await page.route('**/api/accounts/*/login', route => {
    if (route.request().method() !== 'POST' || route.request().postDataJSON().kind !== 'chatgpt') return route.fallback();
    return route.fulfill({ status: 409, json: { error: { code: 'LOGIN_PORT_BUSY', message: '回调端口不可用，请使用设备码。' } } });
  });
  await page.goto('/?view=accounts');
  await page.getByRole('button', { name: '添加账户', exact: true }).click();
  await page.getByRole('radio', { name: '登录其他 ChatGPT 账户' }).check();
  await page.getByLabel('账户备注（可选）').press('Enter');
  await expect(page.getByRole('alert')).toContainText('账户已创建。回调端口不可用');
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await page.getByRole('button', { name: '使用设备码登录' }).click();
  await expect(page.getByText('TEST-1234', { exact: true })).toBeVisible();
  expect(state.writes.filter(item => item.path === '/accounts')).toHaveLength(1);
});
