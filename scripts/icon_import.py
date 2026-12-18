"""What both icon importers share: checking each SVG, and replacing an
asset folder only once everything for it has been read and checked."""

import ctypes
import errno
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path


def check_svg(name: str, svg: bytes, max_bytes: int) -> str:
    """Refuses anything that isn't a small, self-contained SVG; returns its
    text."""
    if not re.fullmatch(r"[a-z0-9][a-z0-9_.-]*", name):
        sys.exit(f"unexpected icon name {name!r}")
    if len(svg) > max_bytes:
        sys.exit(f"{name}.svg is {len(svg)} bytes, more than expected")
    try:
        text = svg.decode("utf-8")
    except UnicodeDecodeError:
        sys.exit(f"{name}.svg isn't UTF-8")
    if "<svg" not in text:
        sys.exit(f"{name}.svg isn't an SVG")
    for ref in re.findall(r"""(?:href|src)\s*=\s*["']([^"']*)["']""", text):
        if not ref.startswith("#"):
            sys.exit(f"{name}.svg refers to an outside resource: {ref!r}")
    return text


def replace_folder(folder: Path, files: dict[str, bytes]) -> None:
    """Makes `folder` hold exactly `files`, by path within it. They're
    written beside it first, then swapped in, so a failure partway leaves
    the old folder as it was."""
    folder.parent.mkdir(parents=True, exist_ok=True)
    backup = folder.with_name(f".{folder.name}.previous")
    if backup.exists() and not folder.exists():
        os.rename(backup, folder)
    staging = Path(tempfile.mkdtemp(prefix=f".{folder.name}.", dir=folder.parent))
    try:
        for relative, data in files.items():
            path = staging / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        if not folder.exists():
            os.rename(staging, folder)
        elif not _exchange(staging, folder):
            # Platforms without an exchange operation get a recoverable swap.
            if backup.exists():
                shutil.rmtree(backup)
            os.rename(folder, backup)
            try:
                os.rename(staging, folder)
            except BaseException:
                os.rename(backup, folder)
                raise
            shutil.rmtree(backup)
    finally:
        shutil.rmtree(staging, ignore_errors=True)


def _exchange(source: Path, dest: Path) -> bool:
    """Atomically exchanges two directories where the platform supports it."""
    libc = ctypes.CDLL(None, use_errno=True)
    paths = (os.fsencode(source), os.fsencode(dest))
    if sys.platform == "darwin":
        rename = libc.renamex_np
        rename.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
        result = rename(*paths, 2)  # RENAME_SWAP
    elif sys.platform == "linux" and hasattr(libc, "renameat2"):
        rename = libc.renameat2
        rename.argtypes = [
            ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint
        ]
        result = rename(-100, paths[0], -100, paths[1], 2)  # AT_FDCWD, RENAME_EXCHANGE
    else:
        return False
    if result == 0:
        return True
    error = ctypes.get_errno()
    if error in (errno.ENOSYS, errno.EINVAL, errno.ENOTSUP, errno.EOPNOTSUPP):
        return False
    raise OSError(error, os.strerror(error), str(dest))
