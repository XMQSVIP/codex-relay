"""Offline update checks with a real bundled bank and a synthetic upstream tree."""
import json
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import patch

import update_modeltrace as updater


class ModelTraceUpdateTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dest = Path(temp.name) / 'bundle'
        shutil.copytree(updater.DEST, self.dest)
        self.assets = {p: (self.dest / Path(p).name).read_bytes() for p in updater.FILES}
        self.commit = '1' * 40
        self.original = self.files()
        self.corrupt = False

    def files(self):
        return {p.name: p.read_bytes() for p in self.dest.iterdir()}

    def fetch(self, url, _limit):
        if url.startswith('https://api.github.com/'):
            items = [{'type': 'blob', 'path': p, 'size': len(b), 'sha': updater.blob_id(b)}
                     for p, b in self.assets.items()]
            return json.dumps({'sha': self.commit, 'tree': items}).encode()
        prefix = f'https://raw.githubusercontent.com/{updater.REPOSITORY}/{self.commit}/'
        self.assertTrue(url.startswith(prefix))
        return b'' if self.corrupt else self.assets[url[len(prefix):]]

    def sync(self, check=False):
        with patch.object(updater, 'DEST', self.dest), patch.object(updater, 'read_url', self.fetch):
            updater.sync('main', check)

    def test_only_bundle_changes_update_revision(self):
        self.sync()
        self.assertEqual(self.files(), self.original)
        self.assets['static/fingerprint-core.js'] += b'\n'
        self.assets['data/gpt_bank.json'] += b'\n'
        with self.assertRaises(SystemExit):
            self.sync(check=True)
        self.assertEqual(self.files(), self.original)
        self.sync()
        self.assertEqual((self.dest / 'revision').read_text().strip(), self.commit)
        for path, data in self.assets.items():
            self.assertEqual((self.dest / Path(path).name).read_bytes(), data)

    def test_invalid_download_schema_or_license_preserves_entire_bundle(self):
        self.assets['static/challenge-browser.js'] += b'\n'
        self.corrupt = True
        with self.assertRaises(ValueError):
            self.sync()
        self.corrupt = False
        self.assets['data/gpt_bank.json'] = b'{"models":[], "schema":"unknown"}'
        with self.assertRaises(ValueError):
            self.sync()
        self.assets['LICENSE'] = b'changed'
        with self.assertRaises(ValueError):
            self.sync()
        self.assertEqual(self.files(), self.original)


if __name__ == '__main__':
    unittest.main()
