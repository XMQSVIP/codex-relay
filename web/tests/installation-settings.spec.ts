import { test, expect } from '@playwright/test';
import { installationSchema } from '../contracts/admin';
import { mockConsole } from './fixtures';

test('standalone Codex needs only one path and disables desktop-only actions', async ({ page }) => {
  const state = await mockConsole(page);
  const initial = state.data.installation!;
  state.data.installation = null;
  let submitted: any;
  await page.route('**/api/jobs', route => {
    submitted = route.request().postDataJSON();
    state.data.installation = { ...initial, ...submitted.paths, manuallyConfigured: true, desktopExecutable: null, archive: null };
    state.data.jobs.push({ id: 'standalone', kind: 'prepare', state: 'completed', createdAt: Date.now(), report: null, error: null });
    return route.fulfill({ status: 202, json: { id: 'standalone' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await page.getByLabel('运行模式').selectOption('standalone');
  await expect(page.getByLabel('运行模式')).toHaveValue('standalone');
  await expect(page.getByLabel('运行模式').locator('option')).toHaveText(['自动模式', '托管安装', '独立模式']);
  await expect(page.getByLabel('桌面程序路径', { exact: true })).toHaveCount(0);
  await expect(page.getByLabel('应用归档路径（app.asar）')).toHaveCount(0);
  await page.getByLabel('Codex 路径', { exact: true }).fill('D:\\tools\\codex.exe');
  await panel.getByRole('button', { name: '校验并保存路径', exact: true }).click();
  await expect(panel.getByRole('status')).toHaveText('安装路径已校验并保存。');
  expect(submitted).toEqual({ kind: 'prepare', paths: { appServerExecutable: 'D:\\tools\\codex.exe' } });
  await expect(page.getByRole('button', { name: '启动桌面调试', exact: true })).toBeDisabled();
  await expect(page.getByRole('button', { name: '检查桌面：桌面检查', exact: true })).toBeDisabled();
  await expect(page.getByRole('button', { name: '读取配置：读取提供方', exact: true })).toBeEnabled();
  await page.reload();
  await expect(panel.getByText('D:\\tools\\codex.exe', { exact: true })).toBeVisible();
  await expect(panel.getByText('原生后端版本')).toBeVisible();
  await expect(panel.getByText('官方桌面版本')).toHaveCount(0);
  await expect(panel).not.toContainText('26.1209.22210');
  await expect(panel).not.toContainText('应用归档路径');
});

test('installation paths are visible and manual settings survive reload without losing drafts to polling', async ({ page }) => {
  const state = await mockConsole(page);
  const original = installationSchema.parse(state.data.installation);
  let submitted: any;
  await page.route('**/api/jobs', async route => {
    submitted = route.request().postDataJSON();
    state.data.installation = { ...original, ...submitted.paths, manuallyConfigured: true, desktopExecutable: null, archive: null };
    state.data.jobs.push({ id: 'manual', kind: 'prepare', state: 'completed', createdAt: Date.now(), report: null, error: null });
    await route.fulfill({ status: 202, json: { id: 'manual' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await expect(panel.getByText('官方桌面版本')).toBeVisible();
  await expect(panel.getByText('26.1209.22210')).toBeVisible();
  await expect(panel.getByText('内置后端版本')).toBeVisible();
  await expect(panel.getByText('0.177.1', { exact: true })).toBeVisible();
  await expect(panel.getByText(original.desktopExecutable!, { exact: true })).toBeVisible();
  await expect(panel.getByText(original.appServerExecutable, { exact: true })).toBeVisible();
  await expect(panel.getByText(original.archive!, { exact: true })).toBeVisible();
  await page.getByLabel('运行模式').selectOption('standalone');
  await expect(page.getByLabel('Codex 路径', { exact: true })).toHaveValue(original.appServerExecutable);
  await expect(panel.getByText('待启用')).toBeVisible();
  await expect(panel.getByText('当前生效 · 自动模式')).toBeVisible();
  await expect(panel.getByText(original.archive!, { exact: true })).toBeVisible();
  const desktop = 'D:\\自定义安装\\codex.exe';
  await page.getByLabel('Codex 路径', { exact: true }).fill(`  ${desktop}  `);
  const calls = state.overviewCalls;
  await expect.poll(() => state.overviewCalls, { timeout: 7000 }).toBeGreaterThan(calls);
  await expect(page.getByLabel('Codex 路径', { exact: true })).toHaveValue(`  ${desktop}  `);
  await panel.getByRole('button', { name: '校验并保存路径', exact: true }).click();
  await expect(panel.getByRole('status')).toHaveText('安装路径已校验并保存。');
  await expect(panel.getByText('待启用')).toHaveCount(0);
  await expect(panel.getByText('当前生效 · 独立模式')).toBeVisible();
  await expect(panel).not.toContainText('应用归档路径');
  expect(submitted).toEqual({ kind: 'prepare', paths: { appServerExecutable: desktop } });
  await page.reload();
  await expect(panel.getByText(desktop, { exact: true })).toBeVisible();
  await expect(panel).toContainText('独立模式');
});

test('a rejected startup cache shows its saved mode and recovery message', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.installationError = { code: 'DESKTOP_SIGNATURE', message: '官方安装签名校验失败。' };
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await expect(panel.getByRole('alert')).toContainText('官方安装签名校验失败');
  await expect(panel).toContainText('上次保存 · 自动模式');
  await expect(panel).not.toContainText('当前生效');
  await expect(panel.getByRole('button', { name: '重新检测安装' })).toBeEnabled();
});

test('invalid paths show inline errors, preserve saved paths and allow retry', async ({ page }) => {
  const state = await mockConsole(page);
  const original = state.data.installation!;
  await page.route('**/api/jobs', route => route.fulfill({ status: 400, json: { error: { code: 'INVALID_INPUT', message: 'Codex 路径必须是已存在的文件绝对路径。' } } }));
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await page.getByLabel('运行模式').selectOption('standalone');
  await page.getByLabel('Codex 路径', { exact: true }).fill('missing');
  await panel.getByRole('button', { name: '校验并保存路径', exact: true }).click();
  await expect(panel.getByRole('alert')).toContainText('文件绝对路径');
  await expect(panel.getByText('待启用')).toBeVisible();
  await expect(panel.getByText(original.appServerExecutable, { exact: true })).toBeVisible();
  await expect(panel.getByRole('button', { name: '校验并保存路径', exact: true })).toBeEnabled();
  await page.getByLabel('Codex 路径', { exact: true }).fill('   ');
  await expect(panel.getByRole('button', { name: '校验并保存路径', exact: true })).toBeDisabled();
  await panel.getByRole('button', { name: '取消切换' }).click();
  await expect(page.getByLabel('运行模式')).toHaveValue('automatic');
  await expect(panel.getByText('待启用')).toHaveCount(0);
  await expect(panel.getByRole('alert')).toHaveCount(0);
});

test('automatic detection omits overrides and reports asynchronous validation failure', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.installation = null;
  let submitted: any;
  await page.route('**/api/jobs', route => {
    submitted = route.request().postDataJSON();
    state.data.jobs.push({ id: 'auto', kind: 'prepare', state: 'running', createdAt: Date.now(), report: null, error: null });
    state.data.busy = true;
    return route.fulfill({ status: 202, json: { id: 'auto' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await expect(page.getByLabel('运行模式')).toHaveAccessibleDescription(/优先使用已校验的安装路径.*自动查找 Codex，无需启动官方桌面/);
  await panel.getByRole('button', { name: '检测安装', exact: true }).click();
  await expect(panel.getByRole('status')).toHaveText('正在校验原生安装…');
  await expect(page.getByLabel('运行模式')).toBeDisabled();
  expect(submitted).toEqual({ kind: 'prepare' });
  state.data.jobs[0].state = 'failed';
  state.data.jobs[0].error = { code: 'DESKTOP_SELECTION', message: '未找到官方 Codex 安装。' };
  state.data.busy = false;
  await expect(panel.getByRole('alert')).toContainText('未找到官方 Codex 安装');
  await expect(page.getByLabel('运行模式')).toBeEnabled();
});

test('long installation paths fit mobile screens and shutdown disables editing', async ({ page }) => {
  const state = await mockConsole(page);
  state.data.installation!.appServerExecutable = `C:\\${'long directory\\'.repeat(25)}codex.exe`;
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await page.getByLabel('运行模式').selectOption('standalone');
  await expect(page.getByLabel('Codex 路径', { exact: true })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  await panel.screenshot({ path: '../.cache/installation-settings-mobile.png' });
  state.data.operations.draining = true;
  await page.reload();
  await expect(page.getByLabel('运行模式')).toBeDisabled();
  await expect(panel.getByRole('button', { name: '重新检测安装', exact: true })).toBeDisabled();
});

test('runtime versions distinguish draining instances even when version labels match', async ({ page }) => {
  const { data } = await mockConsole(page);
  const install = data.installation!;
  const client = { pid: 81, appServerVersion: install.appServerVersion, appServerSha256: install.appServerSha256,
    clientInfo: install.nativeClientInfo!, userAgent: null };
  data.accounts[0].clients = [client, { ...client, pid: 82, appServerSha256: 'replaced' },
    { ...client, pid: 83, appServerVersion: 'codex-cli 0.176.0', appServerSha256: 'earlier' }];
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  const checked = panel.locator('.runtime-check-time');
  await expect(checked).toContainText('上次安装校验');
  await expect(checked).toContainText(await page.evaluate(at => new Date(at).toLocaleString(), data.installationCheckedAt!));
  const time = (await checked.boundingBox())!;
  const button = (await panel.getByRole('button', { name: '重新检测安装' }).boundingBox())!;
  expect(time.x + time.width).toBeLessThan(button.x);
  expect(time.y + time.height / 2).toBeCloseTo(button.y + button.height / 2, 0);
  await expect(panel.getByText('0.176.0 / 0.177.1')).toBeVisible();
  await expect(panel.getByText(/2 个旧实例等待退出/)).toBeVisible();
  data.accounts[0].clients = [client];
  await page.reload();
  await expect(panel.getByText(/个旧实例等待退出/)).toHaveCount(0);
});

test('diagnostics show native upstream UAs grouped by live instance without guessing', async ({ page }) => {
  const { data, writes } = await mockConsole(page);
  const copied: string[] = [];
  await page.exposeFunction('recordCopy', (value: string) => { copied.push(value); });
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: (value: string) => (window as any).recordCopy(value) },
    });
  });
  const install = data.installation!;
  const agent = 'Codex Desktop/0.177.1 (Mac OS; arm64) unknown (Codex Desktop; 26.1209)';
  const client = { pid: 81, appServerVersion: install.appServerVersion, appServerSha256: install.appServerSha256,
    clientInfo: install.nativeClientInfo!, userAgent: agent };
  await page.setViewportSize({ width: 375, height: 900 });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  await expect(panel.getByText('原生实例启动后显示')).toBeVisible();
  data.accounts[0].clients = [client, { ...client, pid: 82 }];
  data.accounts[1].clients = [{ ...client, pid: 83, userAgent: 'old-agent/1' }, { ...client, pid: 84, userAgent: null }];
  await page.reload();
  await expect(panel.getByText(agent, { exact: true })).toBeVisible();
  await expect(panel).toContainText('PID 81、82');
  await expect(panel).toContainText('old-agent/1');
  await expect(panel).toContainText('实例未上报 UA');
  await panel.getByRole('button', { name: '复制原生上游 UA（PID 81、82）' }).click();
  await panel.getByRole('button', { name: '复制Codex 路径' }).click();
  await expect.poll(() => copied).toEqual([agent, install.appServerExecutable]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  expect(writes).toEqual([]);
});
