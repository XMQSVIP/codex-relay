import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [390, 1440]) {
  test(`edit and clear a key's model scope without replacing its credential at ${width}px`, async ({
    page,
  }, info) => {
    await page.setViewportSize({ width, height: 900 });
    const state = await mockConsole(page);
    const { id, secret } = state.keys[0];
    state.keys[0].models = ['old-a', 'old-b'];
    await page.goto('/?view=keys');
    const edit = page.getByRole('button', { name: '编辑开发客户端' });
    const dialog = page.getByRole('dialog', { name: '编辑 API Key' });
    const models = dialog.getByLabel('允许的模型 ID（选填）');
    const save = dialog.getByRole('button', { name: '保存修改' });
    await edit.click();
    const help = dialog.getByText('0 为不限，最高 256。超限排队，调低不影响已执行请求。');
    await expect(help).toBeHidden();
    await dialog.getByRole('button', { name: '调用方并发上限说明' }).click();
    await expect(help).toBeInViewport({ ratio: 1 });
    await page.keyboard.press('Escape');
    await expect(help).toBeHidden();
    await expect(dialog).toBeVisible();
    await expect(models).toHaveValue('old-a\nold-b');
    await models.fill('old-b，old-a,old-b');
    await expect(save).toBeDisabled();
    for (const invalid of [
      ',，',
      'bad*',
      'a'.repeat(129),
      Array.from({ length: 33 }, (_, i) => 'm' + i).join(','),
    ]) {
      await models.fill(invalid);
      await expect(models).toHaveAttribute('aria-invalid', 'true');
      await expect(save).toBeDisabled();
    }
    await models.fill('vendor/model:2，alias\nalias');
    await expect(save).toBeEnabled();
    await dialog.screenshot({ path: info.outputPath('key-models.png') });
    await save.click();
    await expect(dialog).toBeHidden();
    const expected = ['alias', 'vendor/model:2'];
    expect(state.writes.at(-1)).toMatchObject({
      path: '/api-keys/' + id,
      body: { revision: 1, models: expected },
    });
    expect(state.writes.at(-1)?.body).not.toHaveProperty('secret');
    await expect(page.getByText(expected.join('、'), { exact: true })).toBeVisible();
    await expect(page.locator('.key-table-secret code')).toHaveText(state.keys[0].prefix);
    await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
    await expect(page.getByLabel('模型 ID', { exact: true }).locator('option')).toHaveText(
      expected,
    );
    await page.keyboard.press('Escape');
    await page.reload();
    await edit.click();
    await expect(models).toHaveValue(expected.join('\n'));
    await models.clear();
    await save.click();
    await expect(dialog).toBeHidden();
    await expect(page.getByText('不限制模型 ID', { exact: true })).toBeVisible();
    expect(state.keys).toHaveLength(1);
    expect(state.keys[0]).toMatchObject({ id, secret, revision: 3, models: [] });
  });
}

test('concurrent model edits keep the original draft and do not overwrite another update', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.keys[0].state = 'paused';
  await page.goto('/?view=keys');
  await page.getByRole('button', { name: '编辑开发客户端' }).click();
  const dialog = page.getByRole('dialog', { name: '编辑 API Key' });
  const models = dialog.getByLabel('允许的模型 ID（选填）');
  await models.fill('draft');
  state.keys[0].models = ['saved'];
  state.keys[0].revision++;
  await dialog.getByRole('button', { name: '保存修改' }).click();
  await expect(dialog.getByRole('button', { name: '关闭后重新编辑' })).toBeVisible();
  await expect(models).toHaveValue('draft');
  await expect(dialog.getByRole('button', { name: '保存修改' })).toBeDisabled();
  expect(state.keys[0]).toMatchObject({ state: 'paused', models: ['saved'] });
});

for (const width of [390, 1440]) {
  test('group and key lists jointly filter suggestions at ' + width, async ({ page }, info) => {
    await page.setViewportSize({ width, height: 880 });
    const state = await mockConsole(page);
    state.data.operations.modelMappings = [{ source: 'alias', target: 'blocked' }];
    await page.goto('/?view=groups');
    await page.getByRole('button', { name: '分组设置：默认分组' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel(/白名单/).fill('shared,blocked，alias,restricted,shared');
    const deny = dialog.getByLabel(/黑名单/);
    await deny.fill('bad*');
    const save = dialog.getByRole('button', { name: '保存设置' });
    await expect(save).toBeDisabled();
    await deny.fill('blocked');
    await dialog.screenshot({ path: info.outputPath('group-models.png') });
    await save.click();
    await expect(page.getByText('模型黑名单 1')).toBeVisible();
    expect(state.data.operations.groups[0]).toMatchObject({
      models: ['alias', 'blocked', 'restricted', 'shared'],
      deniedModels: ['blocked'],
    });
    await page.goto('/?view=keys');
    await page.getByRole('button', { name: '编辑开发客户端' }).click();
    await expect(dialog.getByText(/分组黑名单/)).toContainText('blocked');
    await dialog.getByLabel(/白名单/).fill('shared,blocked,restricted,alias,outside');
    await deny.fill('restricted');
    await dialog.getByRole('button', { name: '保存修改' }).click();
    await expect(dialog).toBeHidden();
    expect(state.keys[0].deniedModels).toEqual(['restricted']);
    await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
    await expect(dialog.getByLabel('模型 ID', { exact: true }).locator('option')).toHaveText([
      'shared',
    ]);
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: '编辑开发客户端' }).click();
    await expect(deny).toHaveValue('restricted');
    await deny.clear();
    await dialog.getByLabel(/白名单/).fill('outside');
    await dialog.getByRole('button', { name: '保存修改' }).click();
    await expect(dialog).toBeHidden();
    await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
    await expect(dialog.getByText(/没有共同允许的模型/)).toBeVisible();
    await expect(dialog.getByRole('button', { name: '复制配置', exact: true })).toBeDisabled();
    expect(state.keys[0].deniedModels).toEqual([]);
  });
}

test('blacklists apply to custom models and aliases even without an allowlist', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.data.operations.groups[0].deniedModels = ['gpt-6.1-sol', 'blocked'];
  state.data.operations.modelMappings = [{ source: 'alias', target: 'blocked' }];
  await page.goto('/?view=keys');
  await page.getByRole('button', { name: '创建 API Key', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('密钥名称', { exact: true }).fill('限制测试');
  await dialog.getByLabel(/黑名单/).fill('private');
  await dialog.getByRole('button', { name: '创建密钥', exact: true }).click();
  await page.getByRole('button', { name: '使用密钥：限制测试' }).click();
  const model = dialog.getByLabel('模型 ID', { exact: true });
  await expect(model).not.toHaveValue('gpt-6.1-sol');
  for (const id of ['alias', 'private', 'blocked']) {
    await model.fill(id);
    await expect(model).toHaveAttribute('aria-invalid', 'true');
  }
  await model.fill('free');
  await expect(model).toHaveAttribute('aria-invalid', 'false');
});
