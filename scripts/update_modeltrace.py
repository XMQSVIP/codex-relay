"""Update the vendored ModelTrace bundle without executing any downloads."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
DEST = ROOT / 'crates/relay/modeltrace'
REPOSITORY = 'xqy2006/ModelTrace'
FILES = {
    'static/challenge-browser.js': 64 * 1024,
    'static/fingerprint-core.js': 1024 * 1024,
    'data/gpt_bank.json': 16 * 1024 * 1024,
    'LICENSE': 8192,
}


def read_url(url, limit):
    return subprocess.check_output([
        'curl', '--fail', '--silent', '--show-error', '--max-time', '180',
        '--retry', '2', '--max-filesize', str(limit), '--proto', '=https', url,
    ])


def blob_id(content):
    return hashlib.sha1(f'blob {len(content)}\0'.encode() + content, usedforsecurity=False).hexdigest()


def validate(bundle):
    if bundle['LICENSE'] != (ROOT / 'web/public/modeltrace-LICENSE.txt').read_bytes():
        raise ValueError('Upstream license changed. Review it before updating.')
    bank = json.loads(bundle['gpt_bank.json'])
    models = [m['id'] for m in bank['models']]
    if (bank.get('schema') != 'absolute-dominance-v6-bank' or not bank.get('v6_portable')
            or bank['method']['range'] != [1, 355] or not 2 <= len(models) <= 128
            or len(models) != len(set(models)) or 'gpt-6.3-astra' not in models
            or not all(re.fullmatch(r'gpt-[a-zA-Z0-9._-]{1,120}', m) for m in models)):
        raise ValueError('Incompatible GPT bank. Review the adapter and defaults.')
    for source, entries in [('challenge-browser.js', ['generateChallenges']),
                            ('fingerprint-core.js', ['parseNumbers', 'analyzeGlobalOutputs'])]:
        for name in entries:
            if f'export function {name}(' not in bundle[source].decode():
                raise ValueError(f'Missing entry point {name}')


def sync(ref, check=False):
    if ref != 'main' and not re.fullmatch('[0-9a-f]{40}', ref):
        raise ValueError('Expected main or a full upstream commit ID')
    tree = json.loads(read_url(
        f'https://api.github.com/repos/{REPOSITORY}/git/trees/{ref}?recursive=1', 4194304))
    sha = tree['sha']
    if tree.get('truncated') or not re.fullmatch('[0-9a-f]{40}', sha) or ref not in ('main', sha):
        raise ValueError('Unusable ModelTrace revision')
    entries = {item['path']: item for item in tree['tree'] if item['type'] == 'blob'}
    bundle = {}
    changed = False
    for path, limit in FILES.items():
        item = entries[path]
        name = Path(path).name
        content = (DEST / name).read_bytes()
        if not 0 < item['size'] <= limit:
            raise ValueError(f'Unexpected upstream size for {name}')
        if blob_id(content) != item['sha']:
            changed = True
            content = read_url(f'https://raw.githubusercontent.com/{REPOSITORY}/{sha}/{path}', limit)
        if len(content) != item['size'] or blob_id(content) != item['sha']:
            raise ValueError(f'Invalid download for {name}')
        bundle[name] = content
    # Ignore commits changing only the demo, reference data or unrelated banks.
    validate(bundle)
    if not changed:
        print('ModelTrace source files match upstream', sha)
        return
    if check:
        raise SystemExit(f'ModelTrace update available: {sha}')
    for name, content in bundle.items():
        (DEST / name).write_bytes(content)
    (DEST / 'revision').write_text(sha + '\n', encoding='ascii')
    print('Updated ModelTrace to', sha)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--revision', default='main')
    parser.add_argument('--check', action='store_true', help='Compare without modifying the checkout')
    args = parser.parse_args()
    sync(args.revision, args.check)
