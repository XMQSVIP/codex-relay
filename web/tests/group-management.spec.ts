import { expect, test } from '@playwright/test';
import { mockConsole, groupId, nativeId, oauthId } from './fixtures';
const second = '20000000-0000-0000-0000-000000000001';

for (const width of [390, 1440]) {
  test(`group actions rename and delete the targeted group at ${width}px`, async ({
    page,
  }, info) => {
    await page.setViewportSize({ width, height: 900 });
    await page.emulateMedia({ colorScheme: width === 390 ? 'dark' : 'light' });
    const state = await mockConsole(page);
    state.data.operations.groups[1].enabled = false;
    await page.goto('/?view=groups');
    const details = page.getByRole('article');
    const actions = page.getByRole('button', { name: '分组操作：开发测试', exact: true });
    await actions.focus();
    await page.keyboard.press('ArrowDown');
    const menu = page.getByRole('menu', { name: '分组操作：开发测试', exact: true });
    const rename = menu.getByRole('menuitem', { name: '重命名', exact: true });
    await expect(rename).toBeFocused();
    await expect(actions).toHaveCSS('opacity', '1');
    await expect(details).toHaveAccessibleName('默认分组');
    const box = (await menu.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(width);
    expect(box.y + box.height).toBeLessThanOrEqual(900);
    await page.screenshot({ path: info.outputPath('group-actions.png') });
    await page.keyboard.press('ArrowDown');
    await expect(menu.getByRole('menuitem', { name: '删除分组', exact: true })).toBeFocused();
    await page.keyboard.press('Home');
    await expect(rename).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(menu).toBeHidden();
    await expect(actions).toBeFocused();
    await actions.click();
    await details.getByRole('heading', { name: '默认分组', exact: true }).click();
    await expect(menu).toBeHidden();
    await actions.click();
    await rename.click();
    const dialog = page.getByRole('dialog', { name: '重命名分组：开发测试', exact: true });
    await expect(dialog.getByLabel('启用分组')).toHaveCount(0);
    await dialog.getByLabel('分组名称').fill('新的测试分组');
    await dialog.getByRole('button', { name: '保存名称' }).click();
    const renamed = page.getByRole('button', { name: '分组操作：新的测试分组', exact: true });
    await expect(renamed).toBeFocused();
    await expect(details).toHaveAccessibleName('默认分组');
    expect(state.data.operations.groups[1].enabled).toBe(false);
    await renamed.click();
    await page.getByRole('menuitem', { name: '删除分组', exact: true }).click();
    const confirmation = page.getByRole('dialog', { name: '删除分组：新的测试分组', exact: true });
    await confirmation.getByRole('button', { name: '保留', exact: true }).click();
    await expect(renamed).toBeFocused();
    await renamed.click();
    await page.getByRole('menuitem', { name: '删除分组', exact: true }).click();
    await confirmation.getByRole('button', { name: '删除分组', exact: true }).click();
    await expect(renamed).toHaveCount(0);
    await expect(details).toHaveAccessibleName('默认分组');
    expect(state.writes.map(({ path }) => path)).toEqual([
      `/groups/${second}`,
      `/groups/${second}`,
    ]);
  });
}

test('group settings control availability while the menu preserves deletion safeguards', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=groups');
  const details = page.getByRole('article');
  await expect(details.getByRole('button', { name: '调度检查', exact: true })).toBeVisible();
  await expect(details.getByRole('button', { name: /^删除|^编辑/ })).toHaveCount(0);
  await page.getByRole('button', { name: '分组操作：默认分组', exact: true }).click();
  const deletion = page.getByRole('menuitem', { name: /删除分组/ });
  await expect(deletion).toBeDisabled();
  await expect(deletion).toContainText('默认分组不能删除');
  await page.keyboard.press('Escape');
  await details.getByRole('button', { name: '分组设置：默认分组', exact: true }).click();
  const settings = page.getByRole('dialog', { name: '分组设置：默认分组', exact: true });
  await expect(settings.getByLabel('分组名称')).toHaveCount(0);
  await settings.getByLabel('启用分组').uncheck();
  await settings.getByRole('button', { name: '保存设置', exact: true }).click();
  await expect(details.getByRole('button', { name: '调度检查', exact: true })).toBeDisabled();
  expect(state.data.operations.groups[0].name).toBe('默认分组');
  expect(state.data.operations.groups[0].enabled).toBe(false);

  for (const busy of ['memberCount', 'active', 'queued'] as const) {
    state.data.operations.groups[1][busy] = 1;
    await page.reload();
    await page.getByRole('button', { name: '分组操作：开发测试', exact: true }).click();
    await expect(deletion).toBeDisabled();
    await expect(deletion).toContainText(
      busy === 'memberCount' ? '请先移走账户' : '请等待执行和排队请求结束',
    );
    await page.keyboard.press('Escape');
    state.data.operations.groups[1][busy] = 0;
  }
});

for (const width of [390, 768, 1024, 1440]) {
  test(`switch groups and batch edit members at ${width}px`, async ({ page }, info) => {
    await page.setViewportSize({ width, height: 900 });
    await page.emulateMedia({ colorScheme: width === 390 || width === 1024 ? 'dark' : 'light' });
    const state = await mockConsole(page);
    const accounts = state.data.operations.accounts;
    accounts[0].active = 1;
    accounts[1].queued = 1;
    accounts[2].deleting = true;
    await page.goto('/?view=groups');
    const menu = page.getByRole('navigation', { name: '账户分组' });
    const details = page.getByRole('article');
    const members = details.getByRole('button', { name: '组内账户' });
    await expect(details.getByRole('table')).toBeVisible();
    const row = details.locator('tbody tr').first();
    expect(await row.evaluate((el) => el.getBoundingClientRect().height)).toBeLessThan(60);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
    await members.click();
    await expect(details).toContainText('本机 Codex');
    if (width >= 1024) {
      const left = await menu.boundingBox();
      expect((await details.boundingBox())!.x).toBeGreaterThan(left!.x + left!.width);
    }
    await page.screenshot({ path: info.outputPath('groups.png') });
    await menu.getByRole('button', { name: '开发测试', exact: true }).click();
    await expect(details).toHaveAccessibleName('开发测试');
    await expect(details).toContainText('此分组暂无关联密钥');
    await members.click();
    await expect(details).toContainText('暂无组内账户');
    await page.reload();
    await expect(menu.getByRole('button', { name: '开发测试', exact: true })).toHaveAttribute(
      'aria-current',
      'true',
    );
    const manage = details.getByRole('button', { name: '管理成员' });
    await manage.click();
    const modal = page.getByRole('dialog');
    await expect(modal.getByRole('checkbox', { name: '本机 Codex' })).toBeEnabled();
    await expect(modal.getByRole('checkbox', { name: '独立测试账户' })).toBeEnabled();
    await expect(modal.getByRole('checkbox', { name: /生产账户/ })).toBeDisabled();
    await modal.getByRole('button', { name: '全选可选项' }).click();
    await expect(modal).toContainText('将添加 2 个，移除 0 个');
    await page.screenshot({ path: info.outputPath('members.png') });
    const save = modal.getByRole('button', { name: '保存成员' });
    await save.click();
    await expect(details).toContainText('2 个账户');
    expect(state.writes).toEqual([
      {
        path: `/groups/${second}/members`,
        body: { revision: 1, add: [nativeId, oauthId], remove: [] },
      },
    ]);
    expect(accounts[0].groupIds).toEqual([groupId, second]);
    await manage.click();
    await modal.getByRole('button', { name: '取消全选' }).click();
    await expect(modal).toContainText('移出账户不会中断正在执行的请求');
    await save.click();
    await expect(details).toContainText('暂无组内账户');
    expect(accounts.map((a) => a.groupIds)).toEqual([[groupId], [groupId], [groupId]]);
    await menu.getByRole('button', { name: '默认分组', exact: true }).click();
    await members.click();
    await manage.click();
    await expect(modal.getByRole('checkbox', { name: '本机 Codex' })).toBeDisabled();
    await expect(save).toBeDisabled();
    await page.keyboard.press('Escape');
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth - innerWidth),
    ).toBeLessThanOrEqual(1);
  });
}

test('key list is scoped, masked and refreshed when switching groups', async ({ page }, info) => {
  const state = await mockConsole(page);
  const key = state.keys[0];
  state.keys.push({
    ...key,
    id: crypto.randomUUID(),
    name: '测试密钥',
    groupId: second,
    models: ['test-model'],
    state: 'paused',
  });
  const calls: string[] = [];
  page.on('request', (r) => calls.push(new URL(r.url()).pathname));
  await page.goto('/?view=groups');
  await expect(page.getByRole('button', { name: '关联密钥' })).toHaveAttribute(
    'aria-pressed',
    'true',
  );
  const details = page.getByRole('article');
  await expect(details).toContainText(key.name);
  await expect(details).toContainText(key.prefix);
  await expect(details).not.toContainText(key.secret!);
  await expect(details).not.toContainText('测试密钥');
  await page.getByRole('button', { name: '开发测试', exact: true }).click();
  await expect(details).toContainText('测试密钥');
  await expect(details).toContainText('test-model');
  await expect(details).toContainText('已暂停');
  await expect(details).not.toContainText(key.name);
  await page.screenshot({ path: info.outputPath('keys.png') });
  await details.getByRole('searchbox').fill('not-found');
  await expect(details).toContainText('没有匹配的密钥');
  expect(calls).not.toContain('/api/api-keys');
  expect(state.writes).toEqual([]);
});

test('member changes stay open on conflict and only visible accounts are selected', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=groups&panel=members&group=' + second);
  await page.getByRole('button', { name: '管理成员' }).click();
  const modal = page.getByRole('dialog');
  await modal.getByRole('searchbox').fill('本机');
  await modal.getByRole('button', { name: '全选可选项' }).click();
  await modal.getByRole('searchbox').clear();
  await expect(modal.getByRole('checkbox', { name: '独立测试账户' })).not.toBeChecked();
  state.conflict = true;
  await modal.getByRole('button', { name: '保存成员' }).click();
  await expect(modal.getByRole('alert')).toContainText('配置已更新');
  await expect(modal.getByRole('checkbox', { name: '本机 Codex' })).toBeChecked();
  expect(state.data.operations.accounts[0].groupIds).toEqual([groupId]);
});

test('create, select and delete an empty group with no keys', async ({ page }) => {
  await mockConsole(page);
  await page.goto('/?view=groups');
  await page.getByRole('button', { name: '新建分组' }).click();
  await page.getByLabel('分组名称').fill('日常使用');
  await page.getByRole('button', { name: '创建分组' }).click();
  const details = page.getByRole('article');
  await expect(details).toHaveAccessibleName('日常使用');

  await expect(details).toContainText('此分组暂无关联密钥');
  await page.getByRole('button', { name: '分组操作：日常使用', exact: true }).click();
  await page.getByRole('menuitem', { name: '删除分组', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: '删除分组：日常使用', exact: true });
  await expect(dialog).toContainText('历史统计会保留');
  await dialog.getByRole('button', { name: '删除分组', exact: true }).click();
  await expect(details).toHaveAccessibleName('默认分组');
  await expect(page.getByRole('button', { name: '日常使用', exact: true })).toHaveCount(0);
});

test('copy one secret, edit the selected key and move it without rotating it', async ({ page }) => {
  const state = await mockConsole(page);
  const key = state.keys[0];
  const original = key.secret!;
  await page.addInitScript(() => {
    let copied = '';
    Object.defineProperty(navigator, 'clipboard', {
      value: {
        writeText: async (value: string) => {
          copied = value;
        },
        readText: async () => copied,
      },
    });
  });
  await page.goto('/?view=groups');
  await page.getByRole('button', { name: '复制开发客户端完整密钥' }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(original);
  await expect(page.getByRole('article')).not.toContainText(original);
  await page.getByRole('link', { name: '编辑开发客户端' }).click();
  await expect(page).toHaveURL(/view=keys/);
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByLabel('密钥名称')).toHaveValue(key.name);
  await dialog.getByLabel('密钥名称').fill('新名称');
  await dialog.getByRole('button', { name: '保存修改' }).click();
  await expect(dialog).toHaveCount(0);
  await page.goBack();
  await page.getByRole('button', { name: '将新名称移出分组' }).click();
  const confirm = dialog.getByRole('button', { name: '确认移出' });
  await expect(confirm).toBeDisabled();
  await dialog.getByLabel('目标分组').selectOption(second);
  await confirm.click();
  await expect(page.getByRole('article')).toContainText('此分组暂无关联密钥');
  await page.getByRole('button', { name: '开发测试', exact: true }).click();
  await expect(page.getByRole('table')).toContainText('新名称');
  expect(key.secret).toBe(original);
  expect(key.groupId).toBe(second);
});

test('no eligible destination blocks removing a key', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.operations.groups[1].enabled = false;
  await page.goto('/?view=groups');
  await page.getByRole('button', { name: '将开发客户端移出分组' }).click();
  await expect(page.getByRole('dialog')).toContainText('请先新建或启用其他分组');
  await expect(page.getByRole('button', { name: '确认移出' })).toBeDisabled();
  expect(state.writes).toEqual([]);
});
