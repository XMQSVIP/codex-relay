"""Shared portable payload verification and cleanup."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import zipfile


# Portable runtime only; full documentation and examples stay in the source tree.
SHARED_FILES = ("relay.config.json",)


def prune_previous_packages(destination, archive, platform):
    """Keep the new release and remove only recognized outputs for this platform."""
    destination = destination.resolve()
    pattern = re.compile(r"CodexRelay-.+-" + re.escape(platform)
                         + r"-\d{8}T\d{6}(?:\d{6})?Z(?:\.zip(?:\.(?:sha256|validation\.json))?)?")
    current = {archive.name, archive.name + '.sha256', archive.name + '.validation.json'}
    candidates = [path for path in destination.iterdir()
                  if pattern.fullmatch(path.name) and path.name not in current]
    # Validate every deletion before removing anything; never follow links out of dist.
    for path in candidates:
        if path.is_symlink() or path.resolve().parent != destination:
            raise RuntimeError(f"Refusing to remove package outside output directory: {path}")
    for path in candidates:
        # Python/Windows can enumerate a long cache path but fail to unlink it
        # without the extended-length prefix. Add it only after the safety checks.
        if os.name == 'nt':
            absolute = str(path)
            if not absolute.startswith('\\\\?\\'):
                absolute = ('\\\\?\\UNC\\' + absolute[2:] if absolute.startswith('\\\\')
                            else '\\\\?\\' + absolute)
            path = Path(absolute)
        if path.is_dir() and path.name.endswith('Z'):
            shutil.rmtree(path)
        elif path.is_file():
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
