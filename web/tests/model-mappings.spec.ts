import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [390, 1440]) {
  test(`model mappings can be added, corrected and cleared at ${width}px`, async ({
    page,
  }, testInfo) => {
    await page.setViewportSize({ width, height: 1000 });
    const state = await mockConsole(page);
    await page.goto('/?view=settings');
    const panel = page.getByRole('region', { name: '模型映射', exact: true });
    const add = panel.getByRole('button', { name: '添加映射' });
    const save = page.getByRole('button', { name: '保存更改' });
    const sources = panel.getByLabel('请求模型 ID');
    const targets = panel.getByLabel('目标模型 ID');
    await expect(save).toBeDisabled();
    await add.click();
    await sources.first().fill('model-a');
    await targets.first().fill('model-a');
    await expect(panel.getByRole('alert')).toContainText('不能相同');
    await targets.first().fill('bad id');
    await expect(save).toBeDisabled();
    await targets.first().fill('vendor/model-b:1');
    await add.click();
    await sources.last().fill('model-a');
    await targets.last().fill('model-c');
    await expect(panel.getByRole('alert')).toContainText('重复');
    await expect(save).toBeDisabled();
    await sources.last().fill('model-b');
    await expect(save).toBeEnabled();
    await panel.screenshot({ path: testInfo.outputPath('model-mappings.png') });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
    await save.click();
    await expect
      .poll(() => state.data.operations.modelMappings)
      .toEqual([
        { source: 'model-a', target: 'vendor/model-b:1' },
        { source: 'model-b', target: 'model-c' },
      ]);
    await page.reload();
    await expect(targets.first()).toHaveValue('vendor/model-b:1');
    await panel.getByRole('button', { name: '删除第 1 条映射' }).click();
    await expect(sources.first()).toHaveValue('model-b');
    await panel.getByRole('button', { name: '删除第 1 条映射' }).click();
    await expect(panel.getByText('保存后将清空所有映射。')).toBeVisible();
    await save.click();
    await expect.poll(() => state.data.operations.modelMappings).toEqual([]);
  });
}

test('refresh preserves model mapping drafts and prevents overwriting concurrent changes', async ({
  page,
}) => {
  const state = await mockConsole(page);
  state.data.operations.modelMappings = [{ source: 'A', target: 'B' }];
  await page.goto('/?view=settings');
  const target = page.getByLabel('目标模型 ID');
  await target.fill('C');
  state.data.operations.modelMappings = [{ source: 'A', target: 'D' }];
  state.data.operations.revision++;
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(page.getByText(/模型映射已在其他页面更新/)).toBeVisible();
  await expect(target).toHaveValue('C');
  await expect(page.getByRole('button', { name: '保存更改' })).toBeDisabled();
  await page.getByRole('button', { name: '撤销编辑并载入最新值' }).click();
  await expect(target).toHaveValue('D');
});
