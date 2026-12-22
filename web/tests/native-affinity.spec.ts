import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('affinity settings default to 24 hours and persist whole hours', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const input = page.getByLabel('账户亲和时间', { exact: true });
  const save = page.getByRole('button', { name: '保存亲和时间', exact: true });
  await expect(input).toHaveValue('24');
  await expect(save).toBeDisabled();
  await input.fill('36');
  await save.click();
  await expect.poll(() => state.data.operations.nativeAffinityTtlHours).toBe(36);
  await page.reload();
  await expect(input).toHaveValue('36');
  await input.fill('30');
  await save.click();
  await expect.poll(() => state.data.operations.nativeAffinityTtlHours).toBe(30);
  await page.reload();
  await expect(input).toHaveValue('30');
});

test('affinity waits default to five seconds and accept whole seconds including zero', async ({ page }) => {
  const { data } = await mockConsole(page);
  await page.goto('/?view=settings');
  const wait = page.getByLabel('账户亲和等待时间', { exact: true });
  const hours = page.getByLabel('账户亲和时间', { exact: true });
  const save = page.getByRole('button', { name: '保存亲和时间' });
  await expect(wait).toHaveValue('5');
  for (const value of ['', '-1', '0.5', '301']) {
    await wait.fill(value);
    await expect(wait).toHaveAttribute('aria-invalid', 'true');
    await expect(hours).toHaveAttribute('aria-invalid', 'false');
    await expect(save).toBeDisabled();
  }
  for (const value of [0, 300]) {
    await wait.fill(String(value));
    await save.click();
    await expect.poll(() => data.operations.nativeAffinityWaitSeconds).toBe(value);
    await page.reload();
    await expect(wait).toHaveValue(String(value));
    await expect(hours).toHaveValue('24');
  }
});

test('invalid values cannot save and conflicts preserve the draft across refresh', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const input = page.getByLabel('账户亲和时间', { exact: true });
  const save = page.getByRole('button', { name: '保存亲和时间', exact: true });
  for (const value of ['', '0', '721']) {
    await input.fill(value);
    await expect(input).toHaveAttribute('aria-invalid', 'true');
    await expect(save).toBeDisabled();
  }
  await input.fill('1.5');
  await expect(save).toBeDisabled();
  await input.fill('90');
  const wait = page.getByLabel('账户亲和等待时间', { exact: true });
  await wait.fill('8');
  state.conflict = true;
  await save.click();
  await expect(page.getByText('配置已更新，请刷新后重试。', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(input).toHaveValue('90');
  await expect(wait).toHaveValue('8');
  await save.click();
  await expect.poll(() => state.data.operations.nativeAffinityTtlHours).toBe(90);
  expect(state.data.operations.nativeAffinityWaitSeconds).toBe(8);
});

for (const width of [320, 390, 1024, 1440]) test(`numeric settings stay compact at ${width}px`, async ({ page }, testInfo) => {
  await page.setViewportSize({ width, height: 1000 });
  await mockConsole(page);
  await page.goto('/?view=settings');
  await page.getByLabel('总并发模式').selectOption('manual');
  const section = page.getByRole('region', { name: '账户亲和', exact: true });
  const bounds = async (name: string) => {
    const input = page.getByLabel(name, { exact: true });
    await expect(input).toBeVisible();
    const field = (await input.boundingBox())!;
    expect(field.width).toBeLessThanOrEqual(120);
    expect(field.width).toBeGreaterThanOrEqual(70);
    return field;
  };
  for (const [left, right] of [
    ['账户亲和时间', '账户亲和等待时间'],
    ['最多等待请求数', '等待超时（秒）'],
  ]) {
    const a = await bounds(left);
    const b = await bounds(right);
    expect(b.x).toBeGreaterThan(a.x + a.width);
    expect(Math.abs(a.y - b.y)).toBeLessThan(2);
    expect(Math.abs(a.width - b.width)).toBeLessThan(2);
  }
  await bounds('同时执行上限');
  for (const [name, unit] of [['账户亲和时间', '小时'], ['账户亲和等待时间', '秒'], ['请求记录保存时长', '天']]) {
    const field = await bounds(name);
    const label = (await page.getByText(name, { exact: true }).boundingBox())!;
    const suffix = (await page.getByText(unit, { exact: true }).boundingBox())!;
    expect(label.y + label.height).toBeLessThan(field.y);
    expect(field.x + field.width).toBeLessThan(suffix.x);
    expect(Math.abs(suffix.y + suffix.height / 2 - (field.y + field.height / 2))).toBeLessThan(2);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  await section.screenshot({ path: testInfo.outputPath('native-affinity.png') });
});
