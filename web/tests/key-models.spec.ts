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
    await expect(page.locator('.key-table-secret code')).toHaveText(secret!);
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
