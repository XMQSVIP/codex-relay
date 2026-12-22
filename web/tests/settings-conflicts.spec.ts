import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('idle queue inputs track refreshed limits and edited settings never overwrite newer values', async ({
  page,
}) => {
  const state = await mockConsole(page);
  const ops = state.data.operations;
  await page.goto('/?view=settings');
  const refresh = page.getByRole('button', { name: '刷新状态', exact: true });
  const length = page.getByLabel('最多等待请求数');
  const timeout = page.getByLabel('等待超时（秒）');
  await expect(length).toHaveValue('64');
  ops.queueLimit = 80;
  ops.revision++;
  await refresh.click();
  await expect(length).toHaveValue('80');
  await expect(page.getByRole('button', { name: '保存队列' })).toBeDisabled();
  await length.fill('90');
  await page.getByLabel('账户亲和时间').fill('48');
  await page.getByLabel('请求记录保存时长').fill('7');
  await page.getByLabel('总并发模式').selectOption('manual');
  await page.getByLabel('同时执行上限').fill('10');

  ops.revision++;
  ops.queueTimeoutSeconds = 70;
  ops.nativeAffinityTtlHours = 8;
  ops.retentionDays = 60;
  ops.globalLimitAuto = false;
  ops.manualGlobalLimit = 23;
  await refresh.click();
  for (const [section, save] of [
    ['等待队列', '保存队列'],
    ['账户亲和', '保存亲和时间'],
    ['请求记录', '保存时长'],
    ['服务总并发', '保存并发'],
  ]) {
    const panel = page.getByRole('region', { name: section, exact: true });
    await expect(panel.getByRole('button', { name: save })).toBeDisabled();
    await expect(panel.getByText(/已在其他页面更新/)).toBeVisible();
    await panel.getByRole('button', { name: '撤销编辑并载入最新值' }).click();
  }
  await expect(length).toHaveValue('80');
  await expect(timeout).toHaveValue('70');
  await expect(page.getByLabel('账户亲和时间')).toHaveValue('8');
  await expect(page.getByLabel('请求记录保存时长')).toHaveValue('60');
  await expect(page.getByLabel('同时执行上限')).toHaveValue('23');
  await length.fill('100');
  await page.getByRole('button', { name: '保存队列' }).click();
  await expect.poll(() => ops.queueLimit).toBe(100);
  expect(ops.queueTimeoutSeconds).toBe(70);
});

test('settings after editing back to the original value follow new server data', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const value = page.getByLabel('自定义上限', { exact: true });
  await value.fill('192');
  await value.fill('128');
  await expect(page.getByRole('button', { name: '保存上限' })).toBeDisabled();
  state.data.operations.requestBodyLimitMiB = 256;
  state.data.operations.revision++;
  state.data.operations.nativeAffinityTtlHours = 48;
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(page.getByLabel('账户亲和时间')).toHaveValue('48');
  await expect(value).toHaveValue('256');
});
test('queue draft matched by another page must not reappear on next server update', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const value = page.getByLabel('最多等待请求数');
  await value.fill('90');
  for (const n of [90, 64]) {
    state.data.operations.queueLimit = n;
    state.data.operations.revision++;
    state.data.operations.nativeAffinityTtlHours = n;
    await page.getByRole('button', { name: '刷新状态', exact: true }).click();
    await expect(page.getByLabel('账户亲和时间')).toHaveValue(String(n));
    await expect(value).toHaveValue(String(n));
  }
});
