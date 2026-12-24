import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

test('all seven sections save in one request and a single revision', async ({ page }) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const save = page.getByRole('button', { name: '保存更改' });
  await expect(page.locator('.connection-settings button[type=submit]')).toHaveCount(1);
  await expect(save).toBeDisabled();
  await page.getByLabel('总并发模式').selectOption('manual');
  await page.getByLabel('同时执行上限').fill('7');
  await page.getByLabel('最多等待请求数').fill('80');
  await page.getByLabel('等待超时（秒）').fill('55');
  await expect(page.getByText('已修改 2 项')).toBeVisible();
  await page.getByLabel('账户亲和等待时间').fill('0');
  await page.getByLabel('请求记录保存时长').fill('60');
  await page.getByLabel('单次上限').selectOption('adaptive');
  await page.getByLabel('定时自动检测').uncheck();
  await page.getByRole('button', { name: '添加映射' }).click();
  await expect(save).toBeDisabled();
  await page.getByLabel('请求模型 ID').fill('alias');
  await page.getByLabel('目标模型 ID').fill('model');
  await expect(page.getByText('已修改 7 项')).toBeVisible();
  expect(state.writes).toEqual([]);
  await save.click();
  await expect(page.getByText('暂无更改')).toBeVisible();
  expect(state.writes).toEqual([
    {
      path: '/settings/connection',
      body: {
        revision: 1,
        globalLimitAuto: false,
        globalLimit: 7,
        queueLimit: 80,
        queueTimeoutSeconds: 55,
        nativeAffinityTtlHours: 24,
        nativeAffinityWaitSeconds: 0,
        retentionDays: 60,
        requestBodyLimitMiB: 0,
        schedule: {
          enabled: false,
          intervalHours: 24,
          model: 'gpt-6.3-astra',
          reasoningEffort: 'low',
        },
        autoUpdate: true,
        modelMappings: [{ source: 'alias', target: 'model' }],
      },
    },
  ]);
  expect(state.data.operations.revision).toBe(2);
  await page.getByLabel('等待超时（秒）').fill('56');
  await save.click();
  await expect
    .poll(() => state.writes[1])
    .toEqual({
      path: '/settings/connection',
      body: { revision: 2, queueLimit: 80, queueTimeoutSeconds: 56 },
    });
});

test('conflicts keep every edit and undo loads the latest snapshot without writing', async ({
  page,
}) => {
  const state = await mockConsole(page);
  await page.goto('/?view=settings');
  const limit = page.getByLabel('自定义上限');
  const hours = page.getByLabel('账户亲和时间');
  await limit.fill('512');
  await hours.fill('48');
  state.data.operations.requestBodyLimitMiB = 256;
  state.data.operations.revision++;
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect(page.getByText('配置已更新，请刷新后重试。')).toBeVisible();
  await page.getByRole('button', { name: '刷新状态', exact: true }).click();
  await expect(page.getByText(/请求体大小上限已在其他页面更新/)).toBeVisible();
  await expect(limit).toHaveValue('512');
  await expect(hours).toHaveValue('48');
  await expect(page.getByRole('button', { name: '保存更改' })).toBeDisabled();
  await page.getByRole('button', { name: '撤销更改' }).click();
  await expect(limit).toHaveValue('256');
  await expect(hours).toHaveValue('24');
  expect(state.writes).toHaveLength(1);
});

test('dirty drafts guard links, history traversal and unloading until saved or discarded', async ({
  page,
}) => {
  await mockConsole(page);
  await page.goto('/?view=keys');
  await page.getByRole('link', { name: '系统设置' }).click();
  const input = page.getByLabel('自定义上限');
  await input.fill('400');
  const unloadAllowed = () =>
    page.evaluate(() => window.dispatchEvent(new Event('beforeunload', { cancelable: true })));
  expect(await unloadAllowed()).toBe(false);
  const messages: string[] = [];
  page.on('dialog', async (dialog) => {
    messages.push(dialog.message());
    if (messages.length === 3) await dialog.accept();
    else await dialog.dismiss();
  });
  await page.getByRole('link', { name: '访问安全' }).click();
  await expect(input).toHaveValue('400');
  await page.goBack();
  await expect(page).toHaveURL(/view=settings/);
  await expect(input).toHaveValue('400');
  await page.getByRole('link', { name: '设置 API Key 并发' }).click();
  await expect(page).toHaveURL(/view=keys/);
  expect(messages).toHaveLength(3);
  await page.goBack();
  await expect(input).toHaveValue('128');
  await input.fill('300');
  await page.getByRole('button', { name: '撤销更改' }).click();
  expect(await unloadAllowed()).toBe(true);
  await page.goForward();
  await expect(page).toHaveURL(/view=keys/);
  expect(messages).toHaveLength(3);
});

for (const width of [320, 390, 1024, 1440]) {
  test('save bar sticks below the topbar at ' + width + 'px', async ({ page }, info) => {
    await mockConsole(page);
    await page.emulateMedia({ colorScheme: width === 1440 ? 'dark' : 'light' });
    await page.setViewportSize({ width, height: 600 });
    await page.goto('/?view=settings');
    await page.getByLabel('等待超时（秒）').fill('45');
    await page.getByLabel('自定义上限').fill('256');
    await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
    const bar = page.locator('.connection-save-bar');
    const top = (await page.locator('.topbar').boundingBox())!;
    await expect.poll(async () => (await bar.boundingBox())!.y).toBeCloseTo(top.y + top.height, 0);
    await expect(bar.getByText('已修改 2 项')).toBeInViewport({ ratio: 1 });
    await expect(bar.getByRole('button', { name: '保存更改' })).toBeInViewport({ ratio: 1 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(
      true,
    );
    await page.screenshot({ path: info.outputPath('sticky.png') });
    await bar.getByRole('button', { name: '撤销更改' }).click();
    await expect(bar.getByRole('button', { name: '保存更改' })).toBeDisabled();
  });
}
