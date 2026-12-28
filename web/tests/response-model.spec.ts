import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [1440, 390]) {
  test(`request and response models remain distinct at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    const state = await mockConsole(page);
    state.records[0].model = 'gpt-6-astra';
    state.records[0].responseModel = 'gpt-6.1-sol';
    await page.goto('/?view=requests');
    const cell = page.locator('.record-model').first();
    await expect(cell.locator('strong')).toHaveText('gpt-6-astra');
    await expect(cell.locator('.record-response-model')).toHaveText('实际响应模型：gpt-6.1-sol');
    await expect(cell).not.toContainText('推理强度');
    await expect(page.locator('.record-effort').first()).toHaveText('默认');
    if (width > 760) await expect(page.getByRole('columnheader', { name: '推理强度', exact: true })).toBeVisible();
    await page.screenshot({ path: `../.cache/response-model-${width}.png`, fullPage: true });
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.screenshot({ path: `../.cache/response-model-dark-${width}.png`, fullPage: true });
    await page.getByRole('button', { name: '查看请求详情 40000000', exact: true }).click();
    await expect(page.locator('.request-fields > div').filter({ has: page.getByText('请求模型', { exact: true }) })).toContainText('gpt-6-astra');
    await expect(page.locator('.request-fields > div').filter({ has: page.getByText('实际响应模型', { exact: true }) })).toContainText('gpt-6.1-sol');
  });
}

test('same, missing and historical response models are displayed honestly', async ({ page }) => {
  const state = await mockConsole(page);
  state.records[0].responseModel = 'test-model';
  state.records.push({ ...state.records[0], id: 'missing', responseModel: null });
  const old = { ...state.records[0], id: 'historical' };
  delete old.responseModel;
  state.records.push(old);
  state.records.push({ ...old, id: 'management', kind: 'management', model: null });
  await page.goto('/?view=requests');
  const cells = page.locator('.record-model');
  await expect(cells).toHaveCount(4);
  await expect(cells.nth(0).locator('.record-response-model')).toHaveCount(0);
  await expect(cells.nth(1).locator('.record-response-model')).toHaveCount(0);
  await expect(cells.nth(2).locator('.record-response-model')).toHaveCount(0);
  await expect(cells.nth(3).locator('.record-response-model')).toHaveCount(0);
});

for (const width of [1440, 390]) {
  test(`request history shows the saved mapping separately from upstream model changes at ${width}px`, async ({ page }, info) => {
    await page.setViewportSize({width, height: 1000});
    const state = await mockConsole(page);
    const first = state.records[0];
    Object.assign(first, {originalModel: 'A', model: 'B', responseModel: 'B'});
    state.records.push(
      { ...first, id: 'rerouted', originalReasoningEffort: 'none', reasoningEffort: 'low', originalModel: 'client-alias', model: 'vendor/target', responseModel: 'vendor/actual', serviceTier: 'priority' },
      { ...first, id: 'direct', originalModel: null, responseModel: 'actual' },
      { ...first, id: 'pending', status: 'queued', responseModel: null },
    );
    state.data.operations.modelMappings = [{source:'A', target:'different'}];
    await page.goto('/?view=requests');
    const cells = page.locator('.record-model');
    await expect(cells.nth(0).locator('strong')).toHaveText('A');
    const target = cells.nth(0).locator('.record-mapped-model');
    await expect(target).toHaveText('映射后模型：B');
    const sourceBox = await cells.nth(0).locator('strong').boundingBox();
    expect((await target.boundingBox())!.y).toBeGreaterThanOrEqual(sourceBox!.y + sourceBox!.height);
    await expect(cells.nth(0).locator('.record-response-model')).toHaveCount(0);
    await expect(page.locator('.record-effort').nth(1)).toHaveText('none → low');
    await expect(cells.nth(1).locator('strong')).toHaveText('client-alias');
    await expect(cells.nth(1).locator('.record-mapped-model')).toHaveText('映射后模型：vendor/target');
    await expect(cells.nth(1).locator('.record-fast-mode')).toBeVisible();
    await expect(cells.nth(1).locator('.record-response-model')).toHaveText('实际响应模型：vendor/actual');
    await expect(cells.nth(2).locator('strong')).toHaveText('B');
    await expect(cells.nth(2).locator('.record-mapped-model')).toHaveCount(0);
    await expect(cells.nth(3).locator('strong')).toHaveText('A');
    await expect(cells.nth(3).locator('.record-mapped-model')).toHaveText('映射后模型：B');
    await cells.nth(0).screenshot({path: info.outputPath('mapped.png')});
    await cells.nth(1).screenshot({path: info.outputPath('mapping-cell.png')});
    await page.getByRole('button', {name: '查看请求详情 rerouted', exact: true}).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText('none → low', {exact: true})).toBeVisible();
    await expect(dialog.locator('.request-detail-heading')).toContainText('client-alias → vendor/target');
    const field = (label: string) => dialog.locator('.request-fields > div').filter({has: page.getByText(label,{exact:true})}).locator('dd');
    await expect(field('原始请求模型')).toHaveText('client-alias');
    await expect(field('映射后模型')).toHaveText('vendor/target');
    await expect(field('实际响应模型')).toHaveText('vendor/actual');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  });
}
