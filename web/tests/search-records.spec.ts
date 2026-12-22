import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

test('queue and history label known actions and preserve unknown ones', async ({ page }) => {
  const state = await mockConsole(page);
  const actions = [
    ['inference', 'responses', '客户端推理'],
    ['inference', 'web.search', '网页搜索'],
    ['inference', 'images.edits', '图片编辑'],
    ['response_access', 'responses.retrieve', '查询响应'],
    ['diagnostic', 'chat_test', '账户测试对话'],
    ['diagnostic', 'future.action', 'future.action'],
  ];
  const records = actions.map(([kind, action], index) => ({
    ...state.records[0],
    id: 'queue-' + index,
    kind,
    action,
    position: index + 1,
    waitMs: 1000,
    remainingMs: 29000,
  }));
  state.data.operations.queued = records.length;
  await page.route('**/api/queue?*', (route) =>
    route.fulfill({
      json: { page: 1, pageSize: 50, total: records.length, totalQueued: records.length, records },
    }),
  );
  await page.goto('/?view=requests&tab=queue');
  await expect(page.locator('.queue-table tbody strong')).toHaveText(
    actions.map(([, , label]) => label),
  );

  Object.assign(state.records[0], { kind: 'management', model: null, action: 'restart' });
  await page.goto('/?view=requests&kind=management');
  await expect(page.locator('.record-model strong')).toHaveText('重启账户');
});

test('search and rejected API requests have readable actions and failure details', async ({ page }) => {
  const state = await mockConsole(page);
  Object.assign(state.records[0], { action: 'web.search', status: 'failed', errorCode: 'UPSTREAM_REQUEST_REJECTED' });
  state.records.push({ ...state.records[0], id: '50000000-0000-0000-0000-000000000001', action: 'api.rejected', status: 'rejected', errorCode: 'ENDPOINT_NOT_SUPPORTED' });
  await page.route('**/api/requests/*/content', route => route.fulfill({ json: {
    id: state.records[0].id,
    request: { body: { model: 'test-model', input: '[已省略搜索指令与上下文]' }, textOmitted: true, truncated: false },
    response: { transport: 'http', statusCode: 405, truncated: false, body: { error: { message: '上游搜索接口不支持此请求。' } } },
  } }));
  await page.goto('/?view=requests');
  await expect(page.locator('.records-table')).toContainText('上游拒绝了请求');
  await expect(page.locator('.records-table')).toContainText('此接口不受支持');
  await page.getByRole('button', { name: '查看请求详情 40000000', exact: true }).click();
  await expect(page.getByRole('dialog').getByText('网页搜索', { exact: true })).toBeVisible();
  await expect(page.getByRole('dialog').getByText('UPSTREAM_REQUEST_REJECTED', { exact: true })).toBeVisible();
  const content = page.getByRole('dialog').getByRole('region', { name: '请求与响应内容' });
  await expect(content).toContainText('HTTP 405');
  await expect(content.getByLabel('响应 JSON')).toContainText('上游搜索接口不支持此请求');
  await page.getByRole('button', { name: '关闭请求详情', exact: true }).click();
  await page.getByRole('button', { name: '查看请求详情 50000000', exact: true }).click();
  await expect(page.getByRole('dialog').getByText('接口拒绝', { exact: true })).toBeVisible();
});
