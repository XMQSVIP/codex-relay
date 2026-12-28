"""Packaging regressions: payload boundaries and cleanup."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import package_portable
import package_source
import test_macos_portable
from portable_contents import SHARED_FILES, verify_payload


class PackageLayoutTests(unittest.TestCase):
    def test_source_archive_regenerates_manifest_without_historical_snapshots(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            # A source-only handoff must also work without Git or installed tools.
            files = (
                'Cargo.toml', 'Cargo.lock', 'package.json', 'pnpm-lock.yaml',
                'experiments/official-transport/upgrade.mjs',
                'experiments/official-transport/upstream.json', 'crates/relay/build.rs',
                'crates/relay/src/profiles/oauth/official/original_models.rs',
                'pnpm-workspace.yaml', 'crates/relay/src/platform.rs',
                'crates/relay/src/platform/macos.rs', 'web/src/App.tsx',
                'scripts/Start-Relay.ps1', '启动中转站.cmd',
                'docs/WINDOWS-DEVELOPMENT.md', 'docs/MACOS-DEVELOPMENT.md',
                'docs/MACOS-PORTABLE.md', '打包便携版.command', '启动中转站.command',
                'scripts/package_macos.py', 'scripts/test_macos_portable.py',
                'scripts/Start-Relay.sh', 'scripts/Prepare-Relay.sh',
                '打包便携版.sh',
            )
            for relative in files:
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b'current source')
            for name in ('SOURCE-MANIFEST.json', 'SOURCE-ORIGIN-MANIFEST.json'):
                (root / name).write_text('{"historical":true}')
            with patch.object(package_source, 'ROOT', root), \
                 patch.object(package_source, 'git_output', return_value=None), \
                 contextlib.redirect_stdout(io.StringIO()):
                package_source.main()
            archive, = (root / 'dist').glob('*.zip')
            self.assertEqual(list((root / 'dist').iterdir()), [archive])
            with zipfile.ZipFile(archive) as bundle:
                manifest = json.loads(bundle.read('codex-relay/SOURCE-MANIFEST.json'))
                self.assertEqual(manifest['collectionMethod'], 'filesystem-source-snapshot')
                self.assertNotIn('codex-relay/SOURCE-ORIGIN-MANIFEST.json', bundle.namelist())
                self.assertEqual({entry['path'] for entry in manifest['files']}, set(files))
                for entry in manifest['files']:
                    self.assertEqual(entry['sha256'], hashlib.sha256(b'current source').hexdigest())
                    self.assertEqual(bundle.read('codex-relay/' + entry['path']), b'current source')
                    if entry['path'] == '打包便携版.sh':
                        self.assertEqual(entry['mode'], '0o755')
            # Packaging never rewrites the input checkout or its imported records.
            self.assertEqual((root / 'SOURCE-MANIFEST.json').read_text(), '{"historical":true}')

    def test_macos_verifier_accepts_minimal_package_without_development_scripts(self):
        # Exercise the complete ZIP verifier on every CI platform. Only native
        # extraction/launch and HTTP are simulated; absent scripts must fail.
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / 'macos.zip'
            payload = {
                'codex-relay': b'binary fixture',
                '启动中转站.command': b'launcher fixture',
                'relay.config.json': b'{"port":4317}',
                '使用说明.md': b'readme',
                'web/dist/index.html': b'<div id="root"></div>',
                'web/dist/assets/index.js': b'console.log("fixture")',
            }
            with zipfile.ZipFile(archive, 'w') as bundle:
                for name, data in payload.items():
                    mode = 0o755 if name in {'codex-relay', '启动中转站.command'} else 0o644
                    info = zipfile.ZipInfo('CodexRelay/' + name)
                    info.create_system = 3
                    info.external_attr = (stat.S_IFREG | mode) << 16
                    bundle.writestr(info, data)

            launches = []
            stopped = []

            def native_run(command, **kwargs):
                if command[0] == '/usr/bin/ditto':
                    with zipfile.ZipFile(command[3]) as bundle:
                        bundle.extractall(command[4])
                elif Path(command[0]).name == '启动中转站.command':
                    launcher = Path(command[0])
                    self.assertTrue(launcher.is_file())
                    self.assertFalse((launcher.parent / 'scripts').exists())
                    self.assertEqual(kwargs['env']['PATH'], '/usr/bin:/bin:/usr/sbin:/sbin')
                    port = json.loads((launcher.parent / 'relay.config.json').read_text())['port']
                    cache = launcher.parent / '.cache'
                    cache.mkdir(exist_ok=True)
                    (cache / f'launcher-{port}.pid').write_text('12345', encoding='ascii')
                    launches.append(command)
                else:
                    return subprocess.CompletedProcess(command, 1, '', 'Missing portable command')
                return subprocess.CompletedProcess(command, 0, '', '')

            def http_open(request, **kwargs):
                path = request.full_url.split('/', 3)[3]
                responses = {
                    'healthz': (200, b'{}'),
                    'api/settings/transport': (200, b'{"accounts":[],"coreVersion":"1.0.0","settings":{"enabled":false}}'),
                    'api/overview':  (200, json.dumps({'accounts': [], 'installation': None,
                        'operations': {'active': 0, 'queued': 0}, 'inferenceEnabled': False}).encode()),
                    'api/api-keys': (200, b'{"keys":[]}'),
                    'v1/models': (401, b'{}'),
                    '': (200, payload['web/dist/index.html']),
                    'assets/index.js': (200, payload['web/dist/assets/index.js']),
                    'api/service/stop': (202, b'{}'),
                }
                if path == 'api/service/stop':
                    stopped.append(request.data)
                status, body = responses[path]
                response = io.BytesIO(body)
                response.status = status
                return response

            with patch.object(test_macos_portable.subprocess, 'run', side_effect=native_run), \
                 patch.object(test_macos_portable.urllib.request, 'build_opener') as opener:
                opener.return_value.open.side_effect = http_open
                report = test_macos_portable.verify_archive(archive)
            self.assertEqual(len(launches), 2)
            self.assertEqual(stopped, [b'{}'])
            self.assertTrue(report['portableLauncher'])
            self.assertTrue(report['gracefulShutdown'])
            self.assertNotIn('portableShellScripts', report)

    def test_corrupted_payload_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            stage = root / 'stage'
            stage.mkdir()
            (stage / 'app').write_bytes(b'original')
            archive = root / 'bad.zip'
            with zipfile.ZipFile(archive, 'w') as bundle:
                bundle.writestr('stage/app', b'modified')
            with self.assertRaises(RuntimeError):
                verify_payload(stage, archive, check_modes=False)

    def make_root(self, root):
        files = (*SHARED_FILES, 'target/release/codex-relay.exe', 'web/dist/index.html',
                 'web/dist/assets/index.js', '启动中转站.cmd', '首次准备.cmd', 'scripts/Open-Relay.ps1',
                 'scripts/Prepare-Relay.ps1', 'scripts/Start-Relay.ps1',
                 'docs/PORTABLE-README.md', 'examples/private-future-example.json',
                 'data/auth.json', '.cache/private.log', 'docs/GATEWAY-EVOLUTION.md')
        for relative in files:
            path = root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text('fixture', encoding='utf-8')
        for path in ('package.json', 'web/package.json'):
            (root / path).write_text('{"private":true}', encoding='utf-8')
        pin = root / 'experiments/official-transport/upstream.json'
        pin.parent.mkdir(parents=True)
        pin.write_text('{"version":"1.0.0"}', encoding='utf-8')
        (root / 'crates/relay').mkdir(parents=True)
        package = 'name = "codex-relay"\nversion = "1.2.3"\n'
        (root / 'crates/relay/Cargo.toml').write_text('[package]\n' + package, encoding='utf-8')
        (root / 'Cargo.lock').write_text('version = 4\n[[package]]\n' + package, encoding='utf-8')

    def run_package(self, root, reported='codex-relay 1.2.3', core='1.0.0'):
        with patch.object(package_portable, 'ROOT', root), \
             patch.object(package_portable, 'imports', return_value=[]), \
             patch.object(subprocess, 'check_output', side_effect=[reported, core]), \
             contextlib.redirect_stdout(io.StringIO()):
            package_portable.main()

    def test_windows_package_reads_utf8_metadata_with_gbk_default(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            metadata = {'private': True, 'description': '打包便携版'}
            (root / 'package.json').write_text(
                json.dumps(metadata, ensure_ascii=False), encoding='utf-8')
            original_read_text = Path.read_text

            def read_text_with_gbk_default(path, encoding=None, errors=None):
                return original_read_text(path, encoding=encoding or 'gbk', errors=errors)

            # Reproduce Chinese Windows defaults on every CI platform, including
            # runners with UTF-8 mode enabled. Explicit encodings still apply.
            with patch.object(Path, 'read_text', read_text_with_gbk_default):
                self.run_package(root)
            archive, = (root / 'dist').glob('*.zip')
            with zipfile.ZipFile(archive) as bundle:
                self.assertIn("CodexRelay-1.2.3-windows-", archive.name)
                self.assertNotIn(f'{archive.stem}/manifest.json', bundle.namelist())

    def test_same_version_without_transport_cannot_be_packaged(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            with self.assertRaisesRegex(RuntimeError, 'B 方案核心版本不符'):
                self.run_package(root, core='unavailable')
            self.assertFalse((root / 'dist').exists())

    def test_wrong_binary_version_is_rejected_before_writing_the_zip(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            with self.assertRaisesRegex(RuntimeError, '程序版本与源码不一致'):
                self.run_package(root, reported='codex-relay 1.2.2')
            self.assertFalse((root / 'dist').exists())

    def test_payload_allowlist_and_no_unpacked_copy(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            self.run_package(root)
            archive, = (root / 'dist').glob('*.zip')
            self.assertEqual(list((root / 'dist').iterdir()), [archive])
            with zipfile.ZipFile(archive) as bundle:
                names = {'/'.join(Path(name).parts[1:]) for name in bundle.namelist()}
                self.assertTrue(set(SHARED_FILES) <= names)
                self.assertNotIn('LICENSES.txt', names)
                self.assertNotIn('manifest.json', names)
                for relative in ('web/dist/assets/index.js', '使用说明.md', 'codex-relay.exe'):
                    self.assertEqual(bundle.read(f'{archive.stem}/{relative}'), b'fixture')
                self.assertNotIn('dependencies.json', names)
                self.assertFalse(any(name.startswith('third-party/') for name in names))
                self.assertIn('使用说明.md', names)
                self.assertIn('relay.config.json', names)
                self.assertFalse(any(name.startswith(('docs/', 'examples/')) for name in names))
                self.assertEqual({name for name in names if name.startswith('scripts/')},
                                 {'scripts/Open-Relay.ps1'})
                self.assertTrue(names.isdisjoint({'docs/PORTABLE-README.md',
                    'docs/GATEWAY-EVOLUTION.md', 'examples/private-future-example.json',
                    'data/auth.json', '.cache/private.log', '首次准备.cmd',
                    'scripts/Prepare-Relay.ps1'}))

    def test_archive_failure_removes_partial_and_stage(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            destination = root / 'dist'
            destination.mkdir()
            previous = destination / 'CodexRelay-0.1.0-windows-x64-20260101T000000Z.zip'
            previous.write_bytes(b'previous release')
            with patch.object(zipfile.ZipFile, 'write', side_effect=OSError('disk full')):
                with self.assertRaisesRegex(OSError, 'disk full'):
                    self.run_package(root)
            self.assertEqual(list(destination.iterdir()), [previous])
            self.assertEqual(previous.read_bytes(), b'previous release')

    def test_cleanup_removes_only_current_format_archives_for_same_platform(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            destination = root / 'dist'
            destination.mkdir()
            stem = 'CodexRelay-0.1.0-windows-x64-20260101T000000Z'
            old = destination / stem
            old.mkdir()
            database = old / 'data/accounts/operations/operations.sqlite3'
            database.parent.mkdir(parents=True)
            database.write_bytes(b'active database')
            unpacked = destination / 'CodexRelay-0.1.0-windows-x64-20260101T000000123456Z'
            unpacked.mkdir()
            archive = destination / (unpacked.name + '.zip')
            archive.write_bytes(b'old')
            preserved = (stem + '.zip', stem + '.zip.sha256', stem + '.zip.validation.json',
                         archive.name + '.sha256', archive.name + '.validation.json',
                         'CodexRelay-0.1.0-macos-arm64-20260101T000000123456Z.zip',
                         'CodexRelay-source.zip', 'notes.txt')
            for name in preserved:
                (destination / name).write_bytes(b'keep')
            self.run_package(root)
            self.assertEqual(database.read_bytes(), b'active database')
            self.assertTrue(unpacked.is_dir())
            self.assertFalse(archive.exists())
            self.assertEqual(len(list(destination.iterdir())), len(preserved) + 3)
            for name in preserved:
                self.assertEqual((destination / name).read_bytes(), b'keep')

    @unittest.skipUnless(os.name == 'nt', 'Windows extended-length paths')
    def test_cleanup_preserves_extracted_package_with_long_cache_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_root(root)
            stem = 'CodexRelay-0.1.0-windows-x64-20260101T000000Z'
            old = root / 'dist' / stem
            # Extracted releases can contain nested native probe/skill caches.
            cached = (old / stem / '.cache/probes' / ('rust-shared-' + 'a' * 36)
                      / 'skills/.system/skill-installer/scripts/install-skill-from-github.py')
            self.assertGreater(len(str(cached)), 260)
            extended = Path('\\\\?\\' + str(cached))
            extended.parent.mkdir(parents=True)
            extended.write_text('cached skill', encoding='utf-8')
            try:
                self.run_package(root)
                self.assertEqual(extended.read_text(encoding='utf-8'), 'cached skill')
                self.assertEqual(len(list((root / 'dist').iterdir())), 2)
            finally:
                # Keep a failing regression from leaving an undeletable fixture.
                self.assertEqual(old.resolve().parent, (root / 'dist').resolve())
                extended_old = Path('\\\\?\\' + str(old))
                if extended_old.exists():
                    shutil.rmtree(extended_old)


if __name__ == '__main__':
    unittest.main()
