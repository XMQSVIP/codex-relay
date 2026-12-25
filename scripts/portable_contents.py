"""Shared portable payload verification and cleanup."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import zipfile


# Portable runtime only; full documentation and examples stay in the source tree.
SHARED_FILES = ("relay.config.json",)


def portable_version(root, binary):
    """Reject a stale --skip-build executable before creating or pruning archives."""
    if sys.version_info >= (3, 11):
        from check_versions import check_versions
        version = check_versions(root)
    else:
        # Python 3.9/3.10 packaging hosts have Cargo but no standard TOML reader.
        metadata = subprocess.check_output(
            ["cargo", "metadata", "--format-version", "1", "--locked", "--no-deps"],
            cwd=root, encoding="utf-8")
        packages = json.loads(metadata)["packages"]
        version, = (p["version"] for p in packages if p["name"] == "codex-relay")
    reported = subprocess.check_output([str(binary), "--version"], cwd=root,
                                       encoding="utf-8", timeout=10).strip()
    if reported != f"codex-relay {version}":
        raise RuntimeError(f"程序版本与源码不一致（{reported}，预期 codex-relay {version}），请重新构建。")
    pin = root / "experiments/official-transport/upstream.json"
    expected = json.loads(pin.read_text(encoding="utf-8"))["version"]
    try:
        core = subprocess.check_output([str(binary), "transport-version"], cwd=root,
                                       encoding="utf-8", timeout=10).strip()
    except subprocess.CalledProcessError as error:
        raise RuntimeError("程序缺少 B 方案，请重新构建便携版。") from error
    if core != expected:
        raise RuntimeError(f"B 方案核心版本不符（{core}，预期 {expected}），请重新构建便携版。")
    return version


def prune_previous_packages(destination, archive, platform):
    """Prune only archives and sidecars. Extracted directories may hold live data."""
    destination = destination.resolve()
    pattern = re.compile(r"CodexRelay-.+-" + re.escape(platform)
                         + r"-\d{8}T\d{6}(?:\d{6})?Z\.zip(?:\.(?:sha256|validation\.json))?")
    current = {archive.name, archive.name + '.sha256', archive.name + '.validation.json'}
    candidates = [path for path in destination.iterdir()
                  if pattern.fullmatch(path.name) and path.name not in current]
    # Validate every deletion before removing anything; never follow links out of dist.
    for path in candidates:
        if path.is_symlink() or path.resolve().parent != destination:
            raise RuntimeError(f"Refusing to remove package outside output directory: {path}")
    for path in candidates:
        # Python/Windows can enumerate a long archive path but fail to unlink it
        # without the extended-length prefix. Add it only after the safety checks.
        if os.name == 'nt':
            absolute = str(path)
            if not absolute.startswith('\\\\?\\'):
                absolute = ('\\\\?\\UNC\\' + absolute[2:] if absolute.startswith('\\\\')
                            else '\\\\?\\' + absolute)
            path = Path(absolute)
        if path.is_file():
            path.unlink()


def verify_payload(stage, archive, check_modes=True):
    """Compare the ZIP with the private staging tree before publishing it."""
    files = {f"{stage.name}/{p.relative_to(stage).as_posix()}": p
             for p in stage.rglob("*") if p.is_file()}
    with zipfile.ZipFile(archive) as bundle:
        if len(files) != len(bundle.namelist()) or set(files) != set(bundle.namelist()):
            raise RuntimeError("ZIP 文件与打包目录不一致。")
        for name, path in files.items():
            info = bundle.getinfo(name)
            if (path.name in {"manifest.json", "LICENSES.txt"} or
                    info.file_size != path.stat().st_size or
                    hashlib.sha256(bundle.read(info)).digest() != hashlib.sha256(path.read_bytes()).digest()):
                raise RuntimeError(f"ZIP 文件校验失败：{name}")
            if check_modes and stat.S_IMODE(info.external_attr >> 16) != stat.S_IMODE(path.stat().st_mode):
                raise RuntimeError(f"ZIP 文件权限不匹配：{name}")
