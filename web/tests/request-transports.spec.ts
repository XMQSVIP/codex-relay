import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [375, 1024, 1280, 1440, 1920]) {
  test(`request transport columns distinguish both connections at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    const state = await mockConsole(page);
    const original = state.records[0];
    Object.assign(original, { inputTokens: 999_994, outputTokens: 999_994, cachedInputTokens: 999_994, reasoningOutputTokens: 999_994 });
    state.records.splice(0, state.records.length,
      { ...original, upstreamTransport: 'ws', clientTransport: 'sse' },
      { ...original, id: 'http', endpoint: '/v1/responses/compact', upstreamTransport: 'http', clientTransport: 'http' },
      { ...original, id: 'trigger', action: 'responses.compact', upstreamTransport: 'http', clientTransport: 'ws' },
      { ...original, id: 'native', upstreamTransport: 'native', clientTransport: 'ws' },
      { ...original, id: 'unknown', endpoint: null, upstreamTransport: null, clientTransport: null },
    );
    await page.goto('/?view=requests');
    const table = page.locator('.records-table');
    if (width > 760) for (const name of ['连接信息']) await expect(table.getByRole('columnheader', { name, exact: true })).toBeAttached();
    await expect(table.locator('thead')).not.toContainText('响应类型');
    const rows = table.locator('tbody tr');
    await expect(rows).toHaveCount(5);
    await expect(table.locator('.record-endpoint code')).toHaveText(['/v1/responses', '/v1/responses/compact', '/v1/responses', '/v1/responses', '未知']);
    await expect(table.locator('.record-connection .record-compaction')).toHaveText(['压缩', '压缩']);
    for (const index of [1, 2]) await expect(rows.nth(index).getByTitle('上下文压缩')).toBeVisible();
    await expect(table.locator('.record-upstream')).toHaveText(['WS', 'HTTP', 'HTTP', '原生', '未知']);
    await expect(table.locator('.record-client')).toHaveText(['SSE', 'HTTP', 'WS', 'WS', '未知']);
    const tokens = rows.first().locator('.record-tokens');
    const layout = await tokens.locator('.token-flow').evaluate(grid => {
      const [input, output, cache, reasoning, rate] = Array.from(grid.children, el => el.getBoundingClientRect());
      return {
        aligned: input.left === cache.left && output.left === reasoning.left && rate.left === input.left,
        threeRows: input.top === output.top && cache.top === reasoning.top && input.bottom <= cache.top && cache.bottom <= rate.top,
        fits: grid.scrollWidth <= grid.clientWidth + 1 && cache.right <= reasoning.left,
      };
    });
    expect(layout).toEqual({ aligned: true, threeRows: true, fits: true });
    if (width > 760) {
      const latency = rows.first().locator('.record-latency');
      expect((await tokens.boundingBox())!.width).toBeLessThanOrEqual(168);
      if (width === 1920) {
        const connection = table.getByRole('columnheader', { name: '连接信息' });
        expect((await connection.boundingBox())!.width).toBeGreaterThan((await tokens.boundingBox())!.width);
      }
      expect(await latency.locator('div').evaluateAll(items => items.every(item =>
        item.children[0].getBoundingClientRect().bottom > item.children[1].getBoundingClientRect().top
      ))).toBe(true);
    }
    const scroll = page.locator('.records-scroll');
    if (width >= 1280 || width <= 760) {
      expect(await scroll.evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
    } else {
      await scroll.evaluate(el => { el.scrollLeft = el.scrollWidth; });
      await expect(rows.first().getByRole('button')).toBeInViewport();
    }
    await table.locator('.record-client').first().scrollIntoViewIfNeeded();
    await expect(table.locator('.record-client').first()).toBeInViewport();
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(1);
    await page.screenshot({ path: `../.cache/ui-tests/request-transports-${width}.png`, fullPage: true });
  });
}

test('background generation and response lookups show distinct outcomes and transport details', async ({ page }) => {
  const state = await mockConsole(page);
  const original = state.records[0];
  original.modelOutcome = 'queued';
  original.inputTokens = original.outputTokens = original.cachedInputTokens = null;
  for (const action of ['responses.retrieve', 'responses.delete']) {
    state.records.push({
      ...original, id: action, kind: 'response_access', action, modelOutcome: null,
      upstreamTransport: 'http', clientTransport: 'http', streaming: false,
    });
  }
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await rows.first().getByRole('button').click();
  await expect(page.getByRole('dialog')).toContainText('上游排队中');
  await page.keyboard.press('Escape');
  await page.goto('/?view=requests&kind=response_access');
  await expect(rows).toHaveCount(2);
  await expect(rows.first()).toContainText('响应管理');
  await expect(rows.locator('.record-upstream')).toHaveText(['HTTP', 'HTTP']);
  for (const [index, label] of ['查询响应', '删除响应'].entries()) {
    await rows.nth(index).getByRole('button').click();
    await expect(page.getByRole('dialog')).toContainText(label);
    await page.keyboard.press('Escape');
  }
});
