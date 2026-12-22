import { expect, test } from '@playwright/test';
import { mockConsole, nativeId } from './fixtures';

for (const action of ['单个账户删除', '分组删除']) {
  test(action + ' requires fresh confirmation after polling', async ({ page }) => {
    await page.clock.install();
    const state = await mockConsole(page);
    const ops = state.data.operations;
    const group = action === '分组删除';
    const path = group ? '/groups/' + ops.groups[1].id : '/accounts/' + nativeId;
    const writes: unknown[] = [];
    await page.route('**/api' + path, async (route) => {
      if (route.request().method() !== 'DELETE') return route.fallback();
      writes.push(route.request().postDataJSON());
      await route.fulfill({ json: { deleted: true } });
    });
    const open = async () => {
      if (group) {
        await page
          .getByRole('button', { name: '分组操作：' + ops.groups[1].name, exact: true })
          .click();
        await page.getByRole('menuitem', { name: '删除分组', exact: true }).click();
      } else {
        await page.getByRole('button', { name: /^删除账户 本机 Codex/ }).click();
      }
    };
    await page.goto('/?view=' + (group ? 'groups' : 'accounts'));
    await open();
    const dialog = page.getByRole('dialog');
    const confirm = dialog.getByRole('button', {
      name: group ? '删除分组' : '确认删除',
      exact: true,
    });
    await expect(confirm).toBeEnabled();
    const calls = state.overviewCalls;
    await page.clock.fastForward(31_000);
    await expect.poll(() => state.overviewCalls).toBeGreaterThan(calls);
    await expect(confirm).toBeEnabled();
    ops.revision++;
    if (group) ops.groups[1].name = '线上服务';
    else ops.accounts[0].maxConcurrency = 12;
    await page.clock.fastForward(31_000);
    if (group) await expect(page.locator('button[aria-label="分组操作：线上服务"]')).toBeAttached();
    else await expect(page.locator('#account-' + nativeId)).toContainText('12');
    await expect(confirm).toBeDisabled();
    await expect(dialog.getByRole('alert')).toContainText('重新确认');
    await dialog.getByRole('button', { name: group ? '保留' : '取消', exact: true }).click();
    await expect(dialog).not.toBeVisible();
    expect(writes).toEqual([]);
    await open();
    if (group) await expect(dialog).toContainText('线上服务');
    await confirm.click();
    await expect(dialog).not.toBeVisible();
    expect(writes).toEqual([{ revision: ops.revision }]);
  });
}

test('密钥删除 requires fresh confirmation after polling', async ({ page }) => {
  await page.clock.install();
  const state = await mockConsole(page);
  const key = state.keys[0];
  const writes: unknown[] = [];
  page.on('request', (request) => {
    if (request.method() === 'DELETE' && request.url().endsWith('/api/api-keys/' + key.id)) {
      writes.push(request.postDataJSON());
    }
  });
  const poll = async () => {
    const read = page.waitForResponse((r) => r.url().endsWith('/api/api-keys'));
    await page.clock.fastForward(31_000);
    await read;
  };
  await page.goto('/?view=keys');
  const open = page.getByRole('button', { name: '删除开发客户端', exact: true });
  const confirm = page.getByRole('button', { name: '确认删除', exact: true });
  await open.click();
  await poll();
  await expect(confirm).toBeEnabled();
  key.maxConcurrency = 22;
  key.revision++;
  await poll();
  await expect(confirm).toBeDisabled();
  await expect(page.getByRole('alert')).toContainText('重新确认');
  await page.getByRole('button', { name: '保留密钥' }).click();
  expect(writes).toEqual([]);
  await open.click();
  await confirm.click();
  await expect(open).not.toBeVisible();
  expect(writes).toEqual([{ revision: key.revision }]);
  expect(state.keys).toHaveLength(0);
});

test('key deletion submits the original revision if a change precedes the next poll', async ({
  page,
}) => {
  await page.clock.install();
  const state = await mockConsole(page);
  const key = state.keys[0];
  await page.goto('/?view=keys');
  await page.getByRole('button', { name: '删除开发客户端', exact: true }).click();
  const revision = key.revision++;
  const result = page.waitForResponse((r) => r.request().method() === 'DELETE');
  const confirm = page.getByRole('button', { name: '确认删除', exact: true });
  await confirm.click();
  const response = await result;
  expect(response.request().postDataJSON()).toEqual({ revision });
  expect(response.status()).toBe(409);
  await expect(confirm).not.toBeVisible();
  expect(state.keys).toHaveLength(1);
});
