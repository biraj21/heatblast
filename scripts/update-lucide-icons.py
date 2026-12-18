#!/usr/bin/env python3
"""Copies the Lucide icons Heatblast uses into assets/lucide.

Lucide (ISC): https://github.com/lucide-icons/lucide

Download a release's icon zip and its licence, then run:

    gh release download <version> -R lucide-icons/lucide -p "lucide-icons-<version>.zip"
    gh api "repos/lucide-icons/lucide/contents/LICENSE?ref=<version>" \\
      -H "Accept: application/vnd.github.raw" > LICENSE
    python3 scripts/update-lucide-icons.py lucide-icons-<version>.zip LICENSE

Only the icons named below are copied. To use another icon, add it here and
to `Icon` in src/icons.rs, then run the script again.
"""

import re
import shutil
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets" / "lucide"

# Heatblast's own icons.
HEATBLAST = [
    "arrow-up",
    "chevron-down",
    "chevron-right",
    "ellipsis-vertical",
    "files",
    "git-branch",
    "house",
    "link",
    "panel-left",
    "panel-right",
    "plus",
    "refresh-cw",
    "settings",
    "trash",
    "x",
]

# Icons gpui-component draws in the parts Heatblast uses: the editor's
# search bar and gutter, the dropdown, lists and menus.
# src/icons.rs tests that these match the library's own names.
EDITOR = [
    "asterisk",
    "case-sensitive",
    "check",
    "chevron-left",
    "copy",
    "delete",
    "external-link",
    "eye",
    "eye-off",
    "file",
    "inbox",
    "minus",
    "replace",
    "search",
    "whole-word",
]

MAX_SVG_BYTES = 16 * 1024


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    zip_path, licence = sys.argv[1], Path(sys.argv[2])
    if not licence.read_text().startswith("ISC License"):
        sys.exit(f"{licence} doesn't look like Lucide's ISC licence")

    names = sorted(set(HEATBLAST + EDITOR))
    if ASSETS.exists():
        shutil.rmtree(ASSETS)
    (ASSETS / "icons").mkdir(parents=True)
    with zipfile.ZipFile(zip_path) as release:
        for name in names:
            svg = release.read(f"icons/{name}.svg")
            _check_svg(name, svg)
            (ASSETS / "icons" / f"{name}.svg").write_bytes(svg)
    shutil.copyfile(licence, ASSETS / "LICENSE")
    print(f"Copied {len(names)} Lucide icons from {zip_path}")


def _check_svg(name: str, svg: bytes) -> None:
    """Refuses anything that isn't a small, self-contained SVG."""
    if len(svg) > MAX_SVG_BYTES:
        sys.exit(f"{name}.svg is {len(svg)} bytes, more than expected")
    text = svg.decode("utf-8")
    if "<svg" not in text:
        sys.exit(f"{name}.svg isn't an SVG")
    for ref in re.findall(r"""(?:href|src)\s*=\s*["']([^"']*)["']""", text):
        if not ref.startswith("#"):
            sys.exit(f"{name}.svg refers to an outside resource: {ref!r}")


if __name__ == "__main__":
    main()
