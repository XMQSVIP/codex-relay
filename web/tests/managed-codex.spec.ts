import { test, expect } from '@playwright/test';
import { mockConsole } from './fixtures';

const downloadUrl =
  'https://github.com/openai/codex/releases/download/rust-v0.166.0/codex-x86_64-unknown-linux-musl.zst';
async function managed(page: Parameters<typeof mockConsole>[0]) {
  const state = await mockConsole(page);
  Object.assign(state.data.installation!, {
    manuallyConfigured: true,
    desktopExecutable: null,
    archive: null,
    appServerVersion: 'codex-cli 0.166.0',
    appServerExecutable: '/srv/relay/data/native-codex/versions/0.166.0/bin/codex',
  });
  state.data.managedCodex = {
    supported: true,
    autoUpgrade: false,
    platform: 'linux',
    architecture: 'x64',
    latestVersion: '0.166.0',
    activeVersion: '0.166.0',
    downloadUrl,
    checkedAt: Date.now(),
    lastAttemptAt: Date.now(),
    operation: null,
    error: null,
    versions: [
      { version: '0.166.0', installedAt: 1, inUse: true, needsRepair: false },
      { version: '0.165.0', installedAt: 1, inUse: false, needsRepair: false },
      { version: '0.164.0', installedAt: 1, inUse: true, needsRepair: false },
    ],
  };
  return state;
}

test('switching from managed to automatic waits for confirmed desktop detection', async ({ page }) => {
  const { data } = await managed(page);
  data.managedCodex.platform = 'macos';
  const path = data.installation!.appServerExecutable;
  const jobs: unknown[] = [];
  await page.route('**/api/jobs', async (route) => {
    jobs.push(route.request().postDataJSON());
    data.busy = true;
    data.jobs.push({
      id: 'detect', kind: 'prepare', state: 'running', createdAt: Date.now(), report: null, error: null,
    });
    await route.fulfill({ status: 202, json: { id: 'detect' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const panel = page.getByRole('region', { name: '原生运行环境' });
  const mode = panel.getByLabel('运行模式');
  await mode.selectOption('standalone');
  await expect(panel.getByLabel('Codex 路径', { exact: true })).toHaveValue('');
  await expect(panel.getByRole('button', { name: '校验并保存路径' })).toBeDisabled();
  await panel.getByRole('button', { name: '取消切换' }).click();
  await expect(mode).toHaveValue('managed');
  await mode.selectOption('automatic');
  await expect(mode).toHaveAccessibleDescription(/待启用.*当前仍为托管安装/);
  expect(jobs).toEqual([]);
  await panel.getByRole('button', { name: '检测并启用' }).click();
  await expect(panel.getByText('正在校验原生安装…')).toBeVisible();
  await expect(panel.getByRole('button', { name: '取消切换' })).toBeDisabled();
  await expect(panel.getByText('当前生效 · 托管安装')).toBeVisible();
  await expect(panel.getByText(path, { exact: true })).toBeVisible();
  expect(jobs).toEqual([{ kind: 'prepare' }]);
  data.busy = false;
  data.jobs[0].state = 'completed';
  data.managedCodex.activeVersion = null;
  Object.assign(data.installation!, {
    manuallyConfigured: false,
    appServerExecutable: '/Applications/Codex.app/Contents/Resources/codex',
    desktopExecutable: '/Applications/Codex.app/Contents/MacOS/Codex',
  });
  await expect(panel.getByText('当前生效 · 自动模式')).toBeVisible();
  await expect(panel.getByText('待启用')).toHaveCount(0);
  await expect(panel.getByText(path, { exact: true })).toHaveCount(0);
  await expect(panel.getByRole('button', { name: '重新检测安装' })).toBeEnabled();
});

test('activation only shows feedback when cleanup needs attention', async ({ page }) => {
  const { data } = await managed(page);
  const runtime = data.managedCodex;
  runtime.operation = {
    id: 'activated',
    action: 'activate',
    phase: 'completed',
    startedAt: Date.now(),
    finishedAt: Date.now(),
    downloadedBytes: 0,
    totalBytes: null,
    message: '',
  };
  await page.goto('/?view=settings&tab=diagnostics');
  await expect(page.getByText(/当前 .*已是最新版本/)).toBeVisible();
  const feedback = page.locator('.managed-codex .runtime-feedback');
  await expect(feedback).toHaveCount(0);
  runtime.operation.message = '旧版本仍在使用，空闲后自动清理。';
  await page.reload();
  await expect(feedback).toHaveText(runtime.operation.message);
});

test('an up-to-date single version shows one status without extra actions', async ({ page }) => {
  const { data } = await managed(page);
  const runtime = data.managedCodex;
  runtime.versions = runtime.versions.slice(0, 1);
  runtime.operation = {
    id: 'checked',
    action: 'check',
    phase: 'completed',
    startedAt: 1,
    finishedAt: 2,
    downloadedBytes: 0,
    totalBytes: null,
    message: '检查完成，官方稳定版为 0.166.0。',
  };
  await page.goto('/?view=settings&tab=diagnostics');
  await expect(page.getByText('当前 0.166.0 · 已是最新版本')).toBeVisible();
  await expect(page.getByText(runtime.operation.message)).toHaveCount(0);
  await expect(page.getByText(/^已安装版本/)).toHaveCount(0);
  await expect(page.getByText(downloadUrl)).toBeHidden();
});

test('an older update source never offers a downgrade as an upgrade', async ({ page }) => {
  const { data } = await managed(page);
  const runtime = data.managedCodex;
  const actions: unknown[] = [];
  await page.route('**/api/native-runtime/actions', async (route) => {
    actions.push(route.request().postDataJSON());
    await route.fulfill({ status: 202, json: { id: 'action' } });
  });
  for (const version of ['0.165.0', '0.99.9']) {
    runtime.latestVersion = version;
    await page.goto('/?view=settings&tab=diagnostics');
    await expect(page.getByText(/当前版本高于更新源版本/)).toBeVisible();
    await expect(page.getByRole('button', { name: /启用最新版本|下载并启用新版/ })).toHaveCount(0);
  }
  await page.getByText(/^已安装版本/).click();
  expect(actions).toEqual([]);
  await page.getByRole('button', { name: '启用 Codex 0.165.0' }).click();
  await expect.poll(() => actions).toEqual([{ action: 'activate', version: '0.165.0' }]);
  runtime.latestVersion = '0.1000.0';
  await page.reload();
  await expect(page.getByRole('button', { name: '下载并启用新版' })).toBeEnabled();
});

test('a damaged current version can be repaired when its worker has exited', async ({ page }) => {
  const { data } = await managed(page);
  const current = data.managedCodex.versions[0];
  current.needsRepair = true;
  await page.route('**/api/native-runtime/actions', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ action: 'repair', version: '0.166.0' });
    current.needsRepair = false;
    await route.fulfill({ status: 202, json: { id: 'repair' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const repair = page.getByRole('button', { name: '修复 Codex 0.166.0' });
  await expect(repair).toBeDisabled();
  await expect(page.getByRole('button', { name: '删除 Codex 0.166.0' })).toBeDisabled();
  current.inUse = false;
  await page.reload();
  await repair.click();
  await expect(repair).toHaveCount(0);
  await expect(page.getByText(/当前 .*已是最新版本/)).toBeVisible();
});

test('auto upgrade is opt-in, persists, and keeps the saved value on failure', async ({ page }) => {
  const { data } = await managed(page);
  const settings: unknown[] = [];
  const actions: unknown[] = [];
  await page.route('**/api/native-runtime/actions', async (route) => {
    actions.push(route.request().postDataJSON());
    await route.fulfill({ status: 202, json: { id: 'check' } });
  });
  await page.route('**/api/native-runtime/settings', async (route) => {
    const body = route.request().postDataJSON();
    settings.push(body);
    if (settings.length === 2) {
      await route.fulfill({
        status: 409,
        json: { error: { code: 'BUSY', message: '已有安装任务在运行。' } },
      });
      return;
    }
    data.managedCodex.autoUpgrade = body.autoUpgrade;
    await route.fulfill({ json: body });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const toggle = page.getByRole('switch', { name: '自动升级' });
  await page.getByText(/^已安装版本/).click();
  await expect(page.getByText(/手动切换版本会中断原生请求/)).toBeVisible();
  await expect(toggle).not.toBeChecked();
  await toggle.click();
  await expect(toggle).toBeChecked();
  await page.reload();
  await expect(toggle).toBeChecked();
  await expect(toggle).toHaveAccessibleDescription(/每日检查并下载新版，原生账户空闲时启用/);
  expect(actions).toEqual([]);
  await toggle.click();
  await expect(page.getByRole('alert')).toContainText('已有安装任务在运行');
  await expect(toggle).toBeChecked();
  await toggle.click();
  await expect(toggle).not.toBeChecked();
  await expect(page.getByRole('alert')).toHaveCount(0);
  expect(settings).toEqual([{ autoUpgrade: true }, { autoUpgrade: false }, { autoUpgrade: false }]);
  await page.getByLabel('运行模式').selectOption('standalone');
  await expect(toggle).toHaveCount(0);
});

test('an automatic upgrade stays cancellable while editing a standalone path', async ({ page }) => {
  const { data } = await managed(page);
  const runtime = data.managedCodex;
  runtime.autoUpgrade = true;
  await page.route('**/api/native-runtime/cancel', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ id: 'scheduled' });
    data.busy = false;
    runtime.operation = null;
    await route.fulfill({ json: { id: 'scheduled' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const mode = page.getByLabel('运行模式');
  const path = page.getByLabel('Codex 路径', { exact: true });
  await mode.selectOption('standalone');
  await path.fill('/opt/draft/codex');

  data.busy = true;
  runtime.operation = {
    id: 'scheduled',
    action: 'install',
    phase: 'waiting',
    startedAt: Date.now(),
    finishedAt: null,
    downloadedBytes: 4096,
    totalBytes: 4096,
    message: '自动升级正在等待原生账户空闲。',
  };
  await expect(page.getByText(runtime.operation.message)).toBeVisible();
  await expect(mode).toBeDisabled();
  await expect(path).toHaveValue('/opt/draft/codex');
  await expect(page.getByRole('switch', { name: '自动升级' })).toHaveCount(0);
  const cancel = page.getByRole('button', { name: '取消操作', exact: true });
  await cancel.click();
  await expect(cancel).toHaveCount(0);
  await expect(mode).toHaveValue('standalone');
  await expect(path).toBeEditable();
  await expect(path).toHaveValue('/opt/draft/codex');
});

test('cancelling an automatic wait allows forced manual activation without downloading again', async ({
  page,
}) => {
  const { data } = await managed(page);
  const runtime = data.managedCodex;
  runtime.autoUpgrade = true;
  runtime.latestVersion = '0.167.0';
  runtime.versions.unshift({
    version: '0.167.0',
    installedAt: Date.now(),
    inUse: false,
    needsRepair: false,
  });
  data.busy = true;
  runtime.operation = {
    id: 'scheduled',
    action: 'install',
    phase: 'waiting',
    startedAt: Date.now(),
    finishedAt: null,
    downloadedBytes: 4096,
    totalBytes: 4096,
    message: '自动升级正在等待原生账户的请求、登录、维护和工具回调结束。可取消等待后手动强制切换。',
  };
  await page.route('**/api/native-runtime/cancel', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ id: 'scheduled' });
    data.busy = false;
    runtime.operation = null;
    await route.fulfill({ json: { id: 'scheduled' } });
  });
  const actions: unknown[] = [];
  await page.route('**/api/native-runtime/actions', async (route) => {
    actions.push(route.request().postDataJSON());
    data.busy = true;
    runtime.operation = {
      id: 'manual',
      action: 'install',
      phase: 'activating',
      startedAt: Date.now(),
      finishedAt: null,
      downloadedBytes: 0,
      totalBytes: 0,
      message: '校验通过，正在中断原生请求并停止旧版实例…',
    };
    await route.fulfill({ status: 202, json: { id: 'manual' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  const activate = page.getByRole('button', { name: '启用最新版本' });
  await expect(page.getByText(/自动升级正在等待原生账户的请求/)).toBeVisible();
  await expect(activate).toBeDisabled();
  await page.getByRole('button', { name: '取消操作', exact: true }).click();
  await activate.click();
  await expect(page.getByText(/正在中断原生请求并停止旧版实例/)).toBeVisible();
  await expect(page.getByRole('button', { name: '取消操作', exact: true })).toHaveCount(0);
  await expect(activate).toBeDisabled();
  data.busy = false;
  runtime.operation = null;
  runtime.activeVersion = '0.167.0';
  runtime.versions = runtime.versions.map((v) => ({
    ...v,
    inUse: v.version === runtime.activeVersion,
  }));
  await page.reload();
  await expect(page.getByText(/当前 .*已是最新版本/)).toBeVisible();
  expect(actions).toEqual([{ action: 'install', version: '0.167.0' }]);
  await page.getByText(/^已安装版本/).click();
  await expect(page.getByRole('button', { name: '删除 Codex 0.166.0', exact: true })).toBeEnabled();
});

test('Linux download link can be copied and standalone paths never submit downloads', async ({
  page,
}) => {
  const state = await managed(page);
  state.data.installation = null;
  state.data.managedCodex.activeVersion = null;
  let copied = '';
  await page.exposeFunction('recordCopy', (value: string) => {
    copied = value;
  });
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: (value: string) => (window as any).recordCopy(value) },
    });
  });
  const downloads: unknown[] = [];
  await page.route('**/api/native-runtime/actions', async (route) => {
    downloads.push(route.request().postDataJSON());
    await route.fulfill({ status: 202, json: { id: 'download' } });
  });
  let prepared: unknown;
  await page.route('**/api/jobs', async (route) => {
    prepared = route.request().postDataJSON();
    await route.fulfill({ status: 202, json: { id: 'path' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  await expect(page.getByLabel('运行模式').locator('option')).toHaveText(['托管安装', '独立模式']);
  await page.getByText('手动下载 Codex').click();
  await expect(page.getByText('GitHub 单文件压缩包 · 0.166.0')).toBeVisible();
  await expect(page.getByRole('link', { name: downloadUrl })).toHaveAttribute('href', downloadUrl);
  await page.getByRole('button', { name: '复制下载链接' }).click();
  await expect(page.getByText('下载链接已复制。')).toBeVisible();
  expect(copied).toBe(downloadUrl);
  await page.getByLabel('运行模式').selectOption('standalone');
  await page.getByLabel('Codex 路径', { exact: true }).fill('/opt/codex/bin/codex');
  await page.getByRole('button', { name: '校验并保存路径' }).click();
  await expect
    .poll(() => prepared)
    .toEqual({ kind: 'prepare', paths: { appServerExecutable: '/opt/codex/bin/codex' } });
  expect(downloads).toEqual([]);
  await expect(page.getByRole('link', { name: downloadUrl })).toBeVisible();
});

test('rollback keeps the last active version; current and in-use versions cannot be deleted', async ({
  page,
}) => {
  const state = await managed(page);
  const actions: any[] = [];
  await page.route('**/api/native-runtime/actions', async (route) => {
    const action = route.request().postDataJSON();
    actions.push(action);
    if (action.action === 'activate' || action.action === 'install') {
      const runtime = state.data.managedCodex;
      const previous = runtime.activeVersion;
      runtime.activeVersion = action.version;
      runtime.versions = runtime.versions
        .filter((v) => v.version === previous || v.version === action.version)
        .map((v) => ({ ...v, inUse: v.version === action.version }));
    }
    if (action.action === 'remove')
      state.data.managedCodex.versions = state.data.managedCodex.versions.filter(
        (v) => v.version !== action.version,
      );
    await route.fulfill({ status: 202, json: { id: 'action' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  await page.getByText(/^已安装版本/).click();
  await expect(
    page.getByRole('button', { name: '删除 Codex 0.166.0', exact: true }),
  ).toBeDisabled();
  await expect(
    page.getByRole('button', { name: '删除 Codex 0.164.0', exact: true }),
  ).toBeDisabled();
  await expect(page.getByText(/切换成功后只保留当前版和上一版/)).toBeVisible();
  await page.getByRole('button', { name: '启用 Codex 0.165.0' }).click();
  await expect(page.getByRole('button', { name: '启用 Codex 0.165.0' })).toBeDisabled();
  expect(actions[0]).toEqual({ action: 'activate', version: '0.165.0' });
  await expect(page.getByRole('button', { name: '删除 Codex 0.164.0', exact: true })).toHaveCount(
    0,
  );
  await page.getByRole('button', { name: '启用最新版本' }).click();
  await expect(page.getByText(/当前 .*已是最新版本/)).toBeVisible();
  expect(actions[1]).toEqual({ action: 'install', version: '0.166.0' });
  await page.getByRole('button', { name: '删除 Codex 0.165.0', exact: true }).click();
  expect(actions).toHaveLength(2);
  await page.getByRole('button', { name: '确认删除 Codex 0.165.0' }).click();
  await expect(page.getByText('0.165.0', { exact: true })).toHaveCount(0);
  expect(actions[2]).toEqual({ action: 'remove', version: '0.165.0' });
});

test('download progress, cancellation and failure recover without changing current selection', async ({
  page,
}) => {
  const state = await managed(page);
  state.data.managedCodex.latestVersion = '0.167.0';
  state.data.managedCodex.downloadUrl = downloadUrl.replace('0.166.0', '0.167.0');
  let action: unknown;
  await page.route('**/api/native-runtime/actions', async (route) => {
    action = route.request().postDataJSON();
    state.data.busy = true;
    state.data.managedCodex.operation = {
      id: 'download',
      action: 'install',
      phase: 'downloading',
      downloadedBytes: 1024,
      totalBytes: 4096,
      startedAt: Date.now(),
      finishedAt: null,
      message: '正在下载官方 Codex…',
    };
    await route.fulfill({ status: 202, json: { id: 'download' } });
  });
  await page.route('**/api/native-runtime/cancel', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ id: 'download' });
    state.data.busy = false;
    Object.assign(state.data.managedCodex.operation!, {
      phase: 'cancelled',
      finishedAt: Date.now(),
      message: '操作已取消，当前运行版本未改变。',
    });
    await route.fulfill({ json: { id: 'download' } });
  });
  await page.goto('/?view=settings&tab=diagnostics');
  await page.getByRole('button', { name: '下载并启用新版' }).click();
  await expect(page.getByRole('progressbar', { name: 'Codex 下载进度' })).toHaveAttribute(
    'value',
    '1024',
  );
  expect(action).toEqual({ action: 'install', version: '0.167.0' });
  await expect(page.getByRole('switch', { name: '自动升级' })).toBeDisabled();
  await expect(page.getByRole('button', { name: '检查更新', exact: true })).toBeDisabled();
  await page.getByRole('button', { name: '取消操作', exact: true }).click();
  await expect(page.getByText('操作已取消，当前运行版本未改变。')).toBeVisible();
  await expect(page.getByRole('button', { name: '下载并启用新版' })).toBeEnabled();
  state.data.managedCodex.error = {
    code: 'CODEX_INTEGRITY',
    message: '下载文件校验失败，已丢弃下载内容；请重试。',
  };
  await expect(page.getByRole('alert')).toContainText('下载文件校验失败');
  expect(state.data.managedCodex.activeVersion).toBe('0.166.0');
  await page.setViewportSize({ width: 390, height: 844 });
  await page.reload();
  await expect(page.getByRole('alert')).toContainText('下载文件校验失败');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(
    true,
  );
  await page
    .getByRole('region', { name: '原生运行环境' })
    .screenshot({ path: '../.cache/managed-codex-mobile.png' });
});

for (const [platform, label, architecture, suffix] of [
  ['macos', 'macOS ARM64', 'arm64', 'darwin-arm64'],
  ['windows', 'Windows x64', 'x64', 'win32-x64'],
] as const) {
  test(
    platform + ' keeps automatic discovery and switches only on explicit install',
    async ({ page }) => {
      const { data } = await mockConsole(page);
      const runtime = data.managedCodex;
      Object.assign(runtime, { platform, architecture });
      const actions: unknown[] = [];
      const link = 'https://registry.npmjs.org/@openai/codex/-/codex-0.180.0-' + suffix + '.tgz';
      await page.route('**/api/native-runtime/actions', async (route) => {
        const action = route.request().postDataJSON();
        actions.push(action);
        if (action.action === 'check') {
          Object.assign(runtime, {
            latestVersion: '0.180.0',
            checkedAt: Date.now(),
            downloadUrl: link,
          });
        } else {
          data.busy = true;
          runtime.operation = {
            id: 'upgrade',
            action: 'install',
            phase: 'starting',
            downloadedBytes: 0,
            totalBytes: null,
            startedAt: Date.now(),
            finishedAt: null,
            message: '正在隔离启动 Codex，校验版本和协议…',
          };
        }
        await route.fulfill({ status: 202, json: { id: 'upgrade' } });
      });
      await page.route('**/api/native-runtime/cancel', async (route) => {
        expect(route.request().postDataJSON()).toEqual({ id: 'upgrade' });
        data.busy = false;
        runtime.operation = null;
        await route.fulfill({ status: 200, json: { id: 'upgrade' } });
      });
      await page.goto('/?view=settings&tab=diagnostics');
      const mode = page.getByLabel('运行模式');
      await expect(mode).toHaveValue('automatic');
      await mode.selectOption('managed');
      await expect(page.getByRole('heading', { name: '官方 Codex · ' + label })).toBeVisible();
      expect(actions).toEqual([]);
      await page.getByRole('button', { name: '检查更新', exact: true }).click();
      await page.getByText('手动下载 Codex').click();
      await expect(page.getByText('官方 npm 平台包 · 0.180.0')).toBeVisible();
      await expect(page.getByRole('link', { name: link })).toBeVisible();
      await expect(page.getByText('当前生效 · 自动模式')).toBeVisible();
      await expect(page.getByText('待启用')).toBeVisible();
      expect(actions).toEqual([{ action: 'check' }]);
      await page.getByRole('button', { name: '安装并启用 Codex' }).click();
      await expect(page.getByText('正在隔离启动 Codex，校验版本和协议…')).toBeVisible();
      await expect(page.getByText('待启用')).toBeVisible();
      expect(actions.at(-1)).toEqual({ action: 'install', version: '0.180.0' });
      await page.reload();
      await expect(mode).toHaveValue('managed');
      await page.getByRole('button', { name: '取消操作', exact: true }).click();
      await mode.selectOption('automatic');
      await expect(page.getByRole('button', { name: '重新检测安装' })).toBeEnabled();
      await expect(page.getByRole('link', { name: link })).toHaveCount(0);
      Object.assign(runtime, {
        activeVersion: '0.180.0',
        versions: [
          { version: '0.180.0', installedAt: Date.now(), inUse: false, needsRepair: false },
        ],
      });
      Object.assign(data.installation!, {
        manuallyConfigured: true,
        desktopExecutable: null,
        archive: null,
      });
      await page.reload();
      await expect(mode).toHaveValue('managed');
      await expect(page.getByText('当前生效 · 托管安装')).toBeVisible();
      await expect(page.getByText(/当前 .*已是最新版本/)).toBeVisible();
      await mode.selectOption('automatic');
      await expect(page.getByRole('button', { name: '检测并启用' })).toBeEnabled();
    },
  );
}
