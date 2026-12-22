import { spawnSync } from 'node:child_process';
import { closeSync, mkdirSync, mkdtempSync, openSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { stripVTControlCharacters } from 'node:util';

// 只列关键断言。任一阶段的其他用例失败也会使审查失败。
export const dimensions = {
  全链路一致性: [
    'delivery::first_sse_terminal_wins_even_when_output_storage_or_trailers_fail',
    'delivery::settlement_failure_returns_the_result_and_releases_capacity',
    'websocket::websocket_disconnect_is_never_replayed_and_releases_capacity',
    'websocket::reused_socket_does_not_deliver_or_settle_the_previous_turn_twice',
  ],
  故障注入: [
    'operations::quota::tests::failed_probe_claim_never_activates_immediate_or_queued_requests',
    'delivery::storage_failure_does_not_lose_a_completed_generation_or_fabricate_ownership',
    'rpc::tests::cancellation_timeout_and_disconnect_release_slots_without_replay',
  ],
  并发正确性: [
    'bounded_fifo_releases_without_duplicate_records_or_lost_wakeups',
    'revoke_or_disable_while_queued_prevents_dispatch_and_releases_capacity',
    'operations::storage::tests::a_history_snapshot_does_not_block_admission_or_settlement',
  ],
  资源生命周期: [
    'operations::admission::tests::queued_bytes_follow_pending_entries_on_cancel_drop_dispatch_and_shutdown',
    'websocket::both_delete_paths_close_the_cached_upstream_websocket',
    'websocket::revoking_or_deleting_a_key_retires_only_its_cached_sockets',
    'upstream::transport::tests::http_upload_releases_bytes_before_response_headers',
    'upstream::transport::tests::waiting_websocket_submission_rechecks_current_key_group_and_account_permissions',
    'responses::body_limit::tests::concurrent_ten_image_turns_reserve_encoded_bytes_until_the_last_owner_drops',
  ],
  协议兼容性: [
    'upstream::wire::tests::split_sse_signature_and_gzip_body_preserve_bytes',
    'websocket::downstream_websocket_bridges_both_upstream_transports',
    'websocket::error_sse_without_a_terminal_finishes_the_websocket_lane_once',
    'delivery::diagnostic_chat_recovers_missing_text_and_does_not_repeat_deltas',
    'delivery::diagnostic_chat_preserves_part_order_during_terminal_recovery',
    'http::direct_json_reuses_original_wire_bytes_and_preserves_large_images_on_conversion',
  ],
  数据一致性: [
    'operations::quota_reset::tests::deletion_keeps_only_manual_reconciliation_for_the_original_identity_and_route',
    'operations::rate_limit::tests::late_results_from_a_previous_proxy_cannot_reisolate_the_account',
    'responses::storage::disk::tests::revocation_and_account_deletion_clear_persisted_state_without_cross_key_access',
    'native_session::history::tests::later_turns_remain_queryable_when_replay_becomes_unavailable',
  ],
  容量与性能: [
    'operations::batch::tests::batch_checks_do_not_wait_for_quota_aggregation',
    'upstream::dispatch::tests::direct_only_admission_skips_native_input_copy_but_mixed_groups_keep_matching',
    'upstream::passthrough::tests::routing_borrows_large_fields_but_rewrites_restore_the_entire_request',
  ],
  回归保障: [
    'native_session::tests::rate_limit_settles_both_native_auth_modes_without_waiting_for_client_close',
    'native_session::tests::rejected_turn_keeps_native_session_open_for_explicit_client_close',
    'operations::rate_limit::tests::api_credentials_receive_account_local_cooldown_and_recover',
  ],
};

export const measurements = [
  ['direct', 'upstream::dispatch::tests::measure_direct_preview'],
  ['mixed', 'upstream::dispatch::tests::measure_mixed_preview'],
  ['batch', 'operations::batch::tests::measure_batch_revision_reads'],
  ['images-one', 'delivery::measure_one_ten_image_turn', 'api_key_upstreams'],
  ['images-four', 'delivery::measure_four_ten_image_turns', 'api_key_upstreams'],
  [
    'history',
    'hundred_requests_with_large_history_and_concurrent_statistics',
    'account_concurrency',
  ],
];

const contracts =
  'PASS: real Rust management responses match console account, quota and statistics contracts';
const browserCases = {
  'account-batch.spec.ts': ['批量配置', '批量删除'].map(
    (action) => action + ' locks the confirmed revision when polling detects a concurrent change',
  ),
  'delete-confirmation.spec.ts': ['单个账户删除', '分组删除', '密钥删除'].map(
    (action) => action + ' requires fresh confirmation after polling',
  ),
  'key-usage.spec.ts': ['audio suggestions resolve only one mapping regardless of rule order'],
};
const web = new Map(
  Object.entries(browserCases).flatMap(([file, titles]) => titles.map((title) => [title, file])),
);

export function plan(capacityOnly = false) {
  const stages = capacityOnly
    ? []
    : [
        { id: 'rust', script: 'check:rust', checks: dimensions },
        { id: 'contracts', script: 'test:contracts', checks: { 数据一致性: [contracts] } },
        { id: 'web', script: 'check:web', checks: { 回归保障: [...web.keys()] } },
      ];
  for (const [id, name, target] of measurements) {
    const selection = target ? ['--test', target] : ['--lib'];
    stages.push({
      id,
      args: [
        'scripts/cargo-with-memory.mjs',
        'test',
        '--locked',
        ...selection,
        name,
        '--',
        '--ignored',
        '--exact',
        '--show-output',
      ],
      checks: { 容量与性能: [name] },
    });
  }
  return stages;
}

export function evaluate(stage, status, log) {
  const lines = stripVTControlCharacters(log)
    .split(/\r?\n/)
    .map((line) => line.trim());
  const records = new Set(lines);
  function passed(name) {
    if (stage.id === 'contracts') return records.has(name);
    if (stage.id === 'web')
      return lines.some(
        (line) =>
          /^(✓|ok)\s+\d+\s/.test(line) &&
          line.includes('tests/' + web.get(name) + ':') &&
          line.includes('› ' + name + ' ('),
      );
    return records.has('test ' + name + ' ... ok');
  }
  const checks = Object.entries(stage.checks).flatMap(([dimension, names]) =>
    names.map((name) => ({ dimension, name, passed: passed(name) })),
  );
  return { id: stage.id, status, ok: status === 0 && checks.every((c) => c.passed), checks };
}

function execute(stage, path) {
  const args = stage.args ?? [process.env.npm_execpath, stage.script];
  const fd = openSync(path, 'wx', 0o600);
  try {
    return spawnSync(process.execPath, args, { stdio: ['ignore', fd, fd] });
  } finally {
    closeSync(fd);
  }
}

export function run(stages, dir, executeStage = execute) {
  const results = [];
  for (const stage of stages) {
    const path = join(dir, stage.id + '.log');
    console.log('运行 ' + stage.id + ' → ' + path);
    const { status, signal, error } = executeStage(stage, path);
    const result = evaluate(stage, status, readFileSync(path, 'utf8'));
    results.push({ ...result, signal, error: error?.message });
    if (!result.ok) {
      const missing = result.checks.filter((c) => !c.passed).map((c) => c.name);
      console.error(stage.id + ' 未通过，退出状态 ' + (error?.message ?? signal ?? status));
      if (missing.length) console.error('缺少成功记录 ' + missing.join(', '));
    }
    if (signal || error) break;
  }
  const ok = results.length === stages.length && results.every((r) => r.ok);
  const report = {
    ok,
    platform: process.platform,
    arch: process.arch,
    node: process.version,
    planned: stages.map((s) => s.id),
    results,
  };
  writeFileSync(join(dir, 'report.json'), JSON.stringify(report, null, 2) + '\n', { flag: 'wx' });
  return report;
}

function main(args) {
  if (args.length > 1 || (args.length && !['--list', '--capacity'].includes(args[0])))
    throw Error('用法 pnpm quality:review [--list | --capacity]');
  const stages = plan(args[0] === '--capacity');
  if (args[0] === '--list') {
    for (const dimension of Object.keys(dimensions)) {
      console.log(dimension);
      for (const stage of stages)
        for (const name of stage.checks[dimension] ?? [])
          console.log('  ' + stage.id + '  ' + name);
    }
    return;
  }
  if (!process.env.npm_execpath && stages.some((s) => s.script))
    throw Error('请使用 pnpm quality:review 启动');
  const root = join('.cache', 'quality-review');
  mkdirSync(root, { recursive: true });
  const dir = mkdtempSync(join(root, new Date().toISOString().replaceAll(':', '-') + '-'));
  const report = run(stages, dir);
  console.log(
    (report.ok ? '自动检查通过' : '自动检查未通过') + '，报告位于 ' + join(dir, 'report.json'),
  );
  if (!report.ok) process.exitCode = 1;
}

if (import.meta.main) main(process.argv.slice(2));
