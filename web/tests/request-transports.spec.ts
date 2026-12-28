import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

test('direct routes explain the decision without guessing from HTTP alone', async ({ page }) => {
  const state = await mockConsole(page);
  const base = state.records[0];
  const search = { ...base, action: 'web.search', endpoint: '/v1/alpha/search' };
  const reason = '原生搜索无法保留 filters.blocked_domains 限制';
  state.records.splice(0, state.records.length,
    { ...search, upstreamTransport: 'http', directReason: reason },
    { ...search, id: 'native-search', upstreamTransport: 'native' },
    { ...base, id: 'unknown-route', upstreamTransport: 'http' },
    { ...base, id: 'direct-ws', upstreamTransport: 'ws', directReason: '账户配置为直连' },
  );
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await expect(rows.getByText('直连', { exact: true })).toHaveCount(0);
  const upstream = rows.locator('.record-upstream .transport-badge');
  await expect(upstream).toHaveText(['HTTP', '原生', 'HTTP', 'WS']);
  await expect(upstream.first()).toHaveAttribute('title', `直连原因：${reason}`);
  await expect(upstream.nth(1)).toHaveAttribute('title', /原生 app-server/);
  await expect(upstream.nth(2)).not.toHaveAttribute('title');
  await expect(upstream.last()).toHaveAttribute('title', '直连原因：账户配置为直连');
  await expect(rows.locator('.record-client [title^="直连原因"]')).toHaveCount(0);
  await rows.first().getByRole('button').click();
  await expect(page.getByRole('dialog')).toContainText('直连原因');
  await expect(page.getByRole('dialog')).toContainText(reason);
});

for (const width of [375, 1024, 1280, 1440, 1920]) {
  test(`request transport columns distinguish both connections at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    const state = await mockConsole(page);
    const original = state.records[0];
    Object.assign(original, { inputTokens: 999_994, outputTokens: 999_994, cachedInputTokens: 999_994, reasoningOutputTokens: 999_994 });
    state.records.splice(0, state.records.length,
      { ...original, upstreamTransport: 'ws', clientTransport: 'sse' },
      { ...original, id: 'http', endpoint: '/v1/responses/compact', upstreamTransport: 'http', clientTransport: 'http' },
      { ...original, id: 'trigger', action: 'responses.compact', compactionTrigger: 'manual', upstreamTransport: 'http', clientTransport: 'ws' },
      { ...original, id: 'native', upstreamTransport: 'native', clientTransport: 'ws', cachedInputTokens: 0,
        nativeExecution: { thread: 'reused', reason: 'reused_thread', autoCompaction: true } },
      { ...original, id: 'unknown', endpoint: null, upstreamTransport: null, clientTransport: null },
    );
    await page.goto('/?view=requests');
    const table = page.locator('.records-table');
    if (width > 760) for (const name of ['连接信息']) await expect(table.getByRole('columnheader', { name, exact: true })).toBeAttached();
    await expect(table.locator('thead')).not.toContainText('响应类型');
    const rows = table.locator('tbody tr');
    await expect(rows).toHaveCount(5);
    await expect(table.locator('.record-endpoint code')).toHaveText(['/v1/responses', '/v1/responses/compact', '/v1/responses', '/v1/responses', '未知']);
    await expect(table.locator('.record-connection .record-compaction')).toHaveText(['上下文压缩', '手动压缩', '自动压缩']);
    await expect(table.getByText('线程复用')).toHaveCount(0);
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
      expect(await table.locator('thead th').evaluateAll(headers => headers.map(th => getComputedStyle(th).textAlign)))
        .toEqual(['left', 'left', 'left', 'center', 'left', 'center', 'center', 'center', 'center', 'center']);
      const centered = rows.first().locator('.record-effort, .record-result, .record-time, .record-open');
      expect(await centered.evaluateAll(cells => cells.map(cell => getComputedStyle(cell).textAlign)))
        .toEqual(['center', 'center', 'center', 'center']);
      const latency = rows.first().locator('.record-latency');
      expect((await tokens.boundingBox())!.width).toBeLessThanOrEqual(168);
      const effort = table.getByRole('columnheader', { name: '推理强度' });
      const connection = table.getByRole('columnheader', { name: '连接信息' });
      expect((await effort.boundingBox())!.width).toBeLessThanOrEqual(68);
      expect((await connection.boundingBox())!.width).toBeGreaterThan((await tokens.boundingBox())!.width);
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

test('client compaction badges and details distinguish the trigger even while running', async ({ page }) => {
  const state = await mockConsole(page);
  const base = { ...state.records[0], action: 'responses.compact', upstreamTransport: 'http' as const,
    directReason: '客户端压缩通过远程压缩接口执行', nativeExecution: null };
  state.records.splice(0, state.records.length,
    { ...base, id: 'auto', status: 'running', compactionTrigger: 'auto', cachedInputTokens: null },
    { ...base, id: 'manual', endpoint: '/v1/responses/compact', compactionTrigger: 'manual' },
    { ...base, id: 'legacy', compactionTrigger: null },
  );
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await expect(rows.locator('.record-compaction')).toHaveText(['自动压缩', '手动压缩', '上下文压缩']);
  await rows.first().getByRole('button').click();
  await expect(page.getByRole('dialog')).toContainText('自动压缩');
});

test('thread decisions and compaction are independent of zero cached tokens', async ({ page }) => {
  const state = await mockConsole(page);
  const row = { ...state.records[0], cachedInputTokens: 0 };
  state.records.splice(0, state.records.length,
    { ...row, id: 'rebuild', nativeExecution: { thread: 'rebuilt', reason: 'history_changed', autoCompaction: false } },
    { ...row, id: 'first', nativeExecution: { thread: 'new', reason: 'no_candidate', autoCompaction: true } },
    { ...row, id: 'tool', nativeExecution: { thread: 'reused', reason: 'reused_tool', autoCompaction: false } },
    { ...row, id: 'legacy', nativeThreadId: 'existing-thread', nativeExecution: null },
    { ...row, id: 'interrupted', nativeExecution: { thread: 'rebuilt', reason: 'interrupted_thread_closed', autoCompaction: false } },
    { ...row, id: 'timeout', nativeExecution: { thread: 'rebuilt', reason: 'timeout_thread_closed', autoCompaction: false } },
  );
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await expect(rows.locator('.record-thread')).toHaveText(['线程重建', '线程重建', '线程重建']);
  await expect(rows.locator('.record-compaction')).toHaveText(['自动压缩']);
  for (const [index, label] of ['历史内容与原线程不一致', '线程新建', '线程复用（工具回调）', 'existing-thread', '上次中断后，原生线程已关闭', '上次请求超时，原生线程已关闭'].entries()) {
    await rows.nth(index).getByRole('button').click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText(label);
    if (index === 3) {
      await expect(dialog.getByText('上下文压缩').locator('..')).toHaveText('上下文压缩未记录');
      await expect(dialog).not.toContainText('线程处理');
    }
    await page.keyboard.press('Escape');
  }
});

test('thread rebuilds distinguish changed history, settings and lost callbacks', async ({ page }) => {
  const state = await mockConsole(page);
  const cases = [
    ['no_candidate', '未找到可复用的原线程'],
    ['settings_changed', '同一会话的请求设置与原线程不兼容'],
    ['client_compaction', '客户端历史中出现了新的压缩摘要'],
    ['client_audio_trimmed', '客户端历史中原有的音频片段减少'],
    ['tool_wait_expired', '等待客户端工具结果超时，原回调已过期'],
    ['tool_wait_evicted', '资源不足，原工具回调已回收'],
    ['tool_wait_disconnected', '等待工具结果时原生连接已断开'],
  ];
  state.records.splice(0, state.records.length, ...cases.map(([reason]) => ({
    ...state.records[0], id: reason,
    nativeExecution: { thread: 'rebuilt' as const, reason, autoCompaction: false },
  })));
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  for (const [index, [, label]] of cases.entries()) {
    await expect(rows.nth(index).locator('.record-thread')).toHaveAttribute('title', label);
    await rows.nth(index).getByRole('button').click();
    await expect(page.getByRole('dialog')).toContainText(label);
    await page.keyboard.press('Escape');
  }
});

test('a failed native compact is distinct from a normal context overflow and cancellation', async ({ page }) => {
  const state = await mockConsole(page);
  const row = { ...state.records[0], status: 'failed', errorCode: 'UPSTREAM_CONTEXT_LENGTH_EXCEEDED' };
  const native = { thread: 'rebuilt' as const, reason: 'history_shortened_after_compaction', autoCompaction: false,
    rebuild: { historyItems: 1606, injectedItems: 1605, hasAudio: true, hasImages: true } };
  state.records.splice(0, state.records.length,
    { ...row, id: 'over', nativeExecution: { ...native, compactionUnfinished: true } },
    { ...row, id: 'plain', nativeExecution: native },
    { ...row, id: 'cancel', status: 'cancelled', errorCode: 'REQUEST_CANCELLED', nativeExecution: { ...native, compactionUnfinished: true } },
  );
  await page.goto('/?view=requests');
  const rows = page.locator('.records-table tbody tr');
  await expect(rows.locator('.record-compaction')).toHaveText(['压缩超限', '压缩未完成']);
  await rows.first().getByRole('button').click();
  const dialog = page.getByRole('dialog');
  for (const label of ['已压缩线程的原始记录更短', '客户端 1606 项，原生注入 1605 项', '音频、图片', '客户端提前压缩']) {
    await expect(dialog).toContainText(label);
  }
});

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
