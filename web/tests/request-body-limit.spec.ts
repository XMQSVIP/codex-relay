import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('Responses limit supports only custom values and adaptive mode, preserving drafts on conflict', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const mode = page.getByLabel('单次上限', { exact: true });
  const custom = page.getByLabel('自定义上限', { exact: true });
  const save = page.getByRole('button', { name: '保存上限' });
  await expect(mode.locator('option')).toHaveText(['自定义', '按内存自动调整']);
  await expect(mode).toHaveValue('custom');
  await expect(custom).toHaveValue('128');
  await expect(save).toBeDisabled();
  for (const value of ['', '0', '-1', '1.5', '4294967296']) {
    await custom.fill(value);
    await expect(custom).toHaveAttribute('aria-invalid', 'true');
    await expect(save).toBeDisabled();
  }
  await custom.fill('192');
  state.conflict = true;
  await save.click();
  await expect(page.getByText('配置已更新，请刷新后重试。', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(custom).toHaveValue('192');
  await save.click();
  await expect.poll(() => state.data.operations.requestBodyLimitMiB).toBe(192);
  await page.reload();
  await expect(mode).toHaveValue('custom');
  await expect(custom).toHaveValue('192');
  await mode.selectOption({ label: '按内存自动调整' });
  await expect(custom).toHaveCount(0);
  await expect(page.getByText(/余量不足时返回 503/)).toBeVisible();
  await save.click();
  await expect.poll(() => state.data.operations.requestBodyLimitMiB).toBe(0);
  await page.reload();
  await expect(mode).toHaveValue('adaptive');
  await mode.selectOption('custom');
  await expect(custom).toHaveValue('128');
  await save.click();
  await expect.poll(() => state.data.operations.requestBodyLimitMiB).toBe(128);
});

test('refresh keeps the draft and blocks saving over another body limit change', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const panel = page.getByRole('region', { name: '请求体大小上限' });
  const custom = panel.getByLabel('自定义上限');
  const save = panel.getByRole('button', { name: '保存上限' });
  const refresh = page.getByRole('button', { name: '刷新状态', exact: true });
  await custom.fill('192');
  state.data.operations.revision++;
  state.data.operations.nativeAffinityTtlHours = 37;
  await refresh.click();
  await expect(page.getByLabel('账户亲和时间', { exact: true })).toHaveValue('37');
  await expect(save).toBeEnabled();
  state.data.operations.requestBodyLimitMiB = 0;
  state.data.operations.revision++;
  await refresh.click();
  await expect(panel.getByText(/请求体大小上限已在其他页面更新/)).toBeVisible();
  await expect(custom).toHaveValue('192');
  await expect(save).toBeDisabled();
  await panel.getByRole('button', { name: '撤销编辑并载入最新值' }).click();
  await expect(panel.getByLabel('单次上限')).toHaveValue('adaptive');
  await expect(save).toBeDisabled();
});

for (const width of [390, 1024, 1440]) {
  test(`body limit controls fit at ${width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize({ width, height: 960 });
    await mockConsole(page);
    await page.goto('/?view=settings');
    const section = page.getByRole('region', { name: '请求体大小上限' });
    await expect(section.getByLabel('单次上限')).toHaveValue('custom');
    await section.getByLabel('自定义上限').fill('192');
    const mappings = page.getByRole('region', { name: '模型映射', exact: true });
    const left = await section.boundingBox();
    const right = await mappings.boundingBox();
    expect(left!.y + left!.height).toBeLessThanOrEqual(right!.y + 1);
    expect(Math.abs(left!.width - right!.width)).toBeLessThan(2);
    for (let i = 0; i < 10; i++) {
      await mappings.getByRole('button', { name: '添加映射' }).click();
    }
    expect((await section.boundingBox())!.height).toBe(left!.height);
    await expect(mappings.getByLabel('请求模型 ID').last()).toBeFocused();
    await expect(mappings.getByLabel('请求模型 ID').last()).toBeInViewport();
    await expect(mappings.getByLabel('请求模型 ID').first()).not.toBeInViewport();
    await mappings.getByRole('button', { name: '撤销编辑' }).click();
    await page
      .locator('.connection-settings-sections')
      .screenshot({ path: testInfo.outputPath('limit.png') });
    await section.getByLabel('单次上限').selectOption('adaptive');
    await section.screenshot({ path: testInfo.outputPath('adaptive.png') });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
  });
}
