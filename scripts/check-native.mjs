// Each run prepares a fresh installation. Never use the running relay's cache or account homes.
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { parseArgs } from 'node:util';

const root = dirname(import.meta.dirname);
const windows = process.platform === 'win32';
const python = process.env.PYTHON || (windows ? 'python' : 'python3');
const wrapper = 'scripts/cargo-with-memory.mjs';

function run(command, args, env, cwd = root) {
  const result = spawnSync(command, args, {
    cwd,
    env,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
    maxBuffer: 16 * 1024 * 1024,
    windowsHide: true,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    if (result.stdout) process.stderr.write(result.stdout);
    throw new Error([command, ...args].join(' ') + ' 执行失败');
  }
  return result.stdout;
}

function check(work, codexPath, upgrade) {
  const env = Object.fromEntries(
    Object.entries(process.env).filter(
      ([key]) => !/^(CODEX_|OPENAI_|CHATGPT_|BRIDGE_NATIVE_)/i.test(key),
    ),
  );
  env.CODEX_HOME = join(work, 'home');
  mkdirSync(env.CODEX_HOME);
  env.BRIDGE_NATIVE_TEST_CACHE = join(work, '.cache');
  env.BRIDGE_NATIVE_INSTALLATION = join(env.BRIDGE_NATIVE_TEST_CACHE, 'launch-config.json');
  const probe = (script, ...args) => run(python, ['-E', '-B', '-X', 'utf8', script, ...args], env);
  probe('-c', 'import sys; assert sys.version_info >= (3, 11), "Python 3.11+ required"');

  console.log('构建并在临时目录校验 Codex 安装…');
  const artifacts = run(
    process.execPath,
    [
      wrapper,
      'build',
      '--locked',
      '--bin',
      'codex-relay',
      '--message-format=json-render-diagnostics',
    ],
    env,
  );
  const binary = artifacts
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line))
    .find(
      (item) =>
        item.reason === 'compiler-artifact' &&
        item.target.name === 'codex-relay' &&
        item.executable,
    )?.executable;
  if (!binary) throw new Error('未找到本次构建的 codex-relay 程序');
  run(binary, ['prepare', ...(codexPath ? ['--codex-path', resolve(codexPath)] : [])], env, work);
  const install = JSON.parse(readFileSync(env.BRIDGE_NATIVE_INSTALLATION, 'utf8'));
  const version = codexPath ? '独立模式' : '桌面 ' + install.nativeClientInfo.version;
  console.log(version, install.appServerVersion);
  process.stdout.write(probe('scripts/verify_native_protocol.py'));

  // Only run named, isolated tests. Other ignored cases can require a real account.
  const cases = {
    oauth_accounts: [
      'native_reads_imported_credentials_and_external_auth_stays_in_its_process',
      'native_access_enables_without_inference_and_diagnostic_failure_preserves_route',
    ],
    native_direct: [
      'native_owns_model_connection_and_client_executes_dynamic_tool',
      'native_namespaces_preserve_callback_identity',
      'oauth_credentials_drive_native_model_connections_and_tools',
    ],
    native_responses: ['responses_preserve_native_transport_and_stateless_tool_history'],
    native_cancellation: ['native_cancel_and_interrupt_release_processes'],
  };
  if (!codexPath)
    cases.installation = ['automatic_setup_reuses_cache_and_refreshes_changed_installations'];
  if (!windows)
    cases.native_lifecycle = ['native_command_descendants_are_reaped_on_stop_drop_and_parent_exit'];
  const names = Object.values(cases).flat();
  console.log('验证 getAuthStatus、合成 OAuth、原生工具和请求生命周期…');
  const results = run(
    process.execPath,
    [
      wrapper,
      'test',
      '--locked',
      '--no-fail-fast',
      ...Object.keys(cases).flatMap((name) => ['--test', name]),
      '--',
      '--ignored',
      '--exact',
      '--test-threads=1',
      '--color=never',
      '--format=pretty',
      ...names,
    ],
    env,
  );
  process.stdout.write(results);
  for (const name of names) {
    if (!results.includes('test ' + name + ' ... ok')) throw new Error('未验证用例 ' + name);
  }
  console.log('getAuthStatus 实际调用通过（合成凭据）');

  const scenarios = [
    ['管理台配置 HTTP / WebSocket', '--client-startup-only'],
    ['多轮续聊', '--desktop-cache-only', '--desktop-case', 'text'],
    ['命名空间工具回调和续聊', '--desktop-cache-only', '--desktop-case', 'namespace'],
  ];
  if (upgrade) scenarios.push(['同路径升级和文件缺失恢复', '--upgrade-only']);
  for (const [label, ...args] of scenarios) {
    console.log(label + '…');
    const output = probe('scripts/test_account_concurrency.py', '--binary', binary, ...args);
    const result = JSON.parse(output.trim().split('\n').at(-1));
    if (result.real_model_calls !== 0) throw new Error(label + ' 缺少隔离检查结果');
  }
  console.log('原生兼容检查通过', version, install.appServerVersion, '（本地模拟上游）');
}

let work;
try {
  const { values } = parseArgs({
    options: {
      'codex-path': { type: 'string' },
      upgrade: { type: 'boolean' },
      help: { type: 'boolean', short: 'h' },
    },
  });
  if (values.help) {
    console.log('pnpm check:native [--codex-path <Codex 可执行文件>] [--upgrade]');
    console.log('Windows/macOS 默认检测官方桌面安装。Linux 需要 --codex-path。');
    console.log('--upgrade 在 macOS/Linux 加测同路径升级和后台恢复。');
    process.exit(0);
  }
  if (values['codex-path']?.trim() === '') throw new Error('Codex 路径不能为空');
  if (values.upgrade && windows) throw new Error('--upgrade 仅支持 macOS 和 Linux');
  if (!values['codex-path'] && process.platform === 'linux')
    throw new Error('请使用 --codex-path 指定独立 Codex 程序');
  work = mkdtempSync(join(tmpdir(), 'relay-native-check-'));
  check(work, values['codex-path'], values.upgrade);
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
} finally {
  if (work) rmSync(work, { recursive: true, force: true, maxRetries: 5 });
}
