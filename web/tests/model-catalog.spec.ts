import { expect, test } from '@playwright/test';
import { readFile } from 'node:fs/promises';
import { modelCatalogSchema } from '../contracts/admin';
import { mockConsole, modelCatalog } from './fixtures';

for (const restricted of [false, true]) {
  test(`downloads the ${restricted ? 'key-scoped' : 'full'} Codex catalog with original metadata`, async ({
    page,
  }) => {
    const state = await mockConsole(page, { emptyKeys: !restricted });
    if (restricted) {
      state.keys[0].models = ['test-model', 'second-model', 'custom'];
      state.data.operations.groups[0].deniedModels = ['test-model'];
    }
    const calls: string[] = [];
    page.on('request', (request) => {
      const url = new URL(request.url());
      if (url.pathname === '/api/model-catalog' || url.pathname.startsWith('/v1/')) {
        calls.push(request.method() + ' ' + url.pathname + url.search);
      }
    });
    await page.goto(restricted ? '/?view=keys' : '/?view=keys&tab=guide');
    if (restricted) await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
    const panel = restricted ? page.getByRole('dialog') : page.locator('#key-connection-settings');
    const button = panel.getByRole('button', { name: '下载模型列表' });
    await expect(button).toBeVisible();
    await expect(panel.getByText('Codex 模型目录', { exact: !restricted })).toBeVisible();
    await expect(
      panel.getByText('model_catalog_json = "models.json"', { exact: true }),
    ).toBeVisible();
    expect(calls).toEqual([]);
    const event = page.waitForEvent('download');
    await button.click();
    const file = await event;
    expect(file.suggestedFilename()).toBe('models.json');
    const content = JSON.parse(await readFile(await file.path(), 'utf8'));
    const expected = modelCatalog();
    if (restricted) expected.models = expected.models.slice(1);
    expect(content).toEqual(expected);
    expect(modelCatalogSchema.parse(content)).toEqual(expected);
    expect(calls).toEqual(['GET /api/model-catalog']);
    expect(state.writes).toEqual([]);
  });
}

test('download failures and unmatched models never produce an empty file', async ({ page }) => {
  const state = await mockConsole(page);
  state.keys[0].models = ['custom-only'];
  const downloads: string[] = [];
  page.on('download', (file) => downloads.push(file.suggestedFilename()));
  await page.goto('/?view=keys');
  await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
  const button = page.getByRole('button', { name: '下载模型列表' });
  await page.route(
    '**/api/model-catalog',
    (route) =>
      route.fulfill({
        status: 503,
        json: { error: { code: 'DESKTOP_INSTALLATION_STALE', message: '请重新检测 Codex' } },
      }),
    { times: 1 },
  );
  await button.click();
  await expect(page.getByRole('alert').filter({ hasText: '请重新检测 Codex' })).toBeVisible();
  await page.route(
    '**/api/model-catalog',
    (route) => route.fulfill({ json: { object: 'list', data: [] } }),
    { times: 1 },
  );
  await button.click();
  await expect(page.getByRole('alert').filter({ hasText: '模型目录格式无效' })).toBeVisible();
  await button.click();
  await expect(
    page.getByRole('alert').filter({ hasText: '均不在当前 Codex 模型目录中' }),
  ).toBeVisible();
  await expect(button).toBeEnabled();
  expect(downloads).toEqual([]);
});

test('closing the key dialog cancels a pending download', async ({ page }) => {
  await mockConsole(page);
  const downloads: string[] = [];
  page.on('download', (file) => downloads.push(file.suggestedFilename()));
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route('**/api/model-catalog', async (route) => {
    await gate;
    await route.fulfill({ json: modelCatalog() });
  });
  await page.goto('/?view=keys');
  await page.getByRole('button', { name: '使用密钥：开发客户端' }).click();
  const started = page.waitForRequest('**/api/model-catalog');
  await page.getByRole('button', { name: '下载模型列表' }).click();
  await started;
  await expect(page.getByRole('button', { name: '正在读取目录…' })).toBeDisabled();
  const cancelled = page.waitForEvent('requestfailed', (request) =>
    request.url().endsWith('/api/model-catalog'),
  );
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toHaveCount(0);
  release();
  await cancelled;
  expect(downloads).toEqual([]);
  await expect(page.locator('.toast-error')).toHaveCount(0);
});
