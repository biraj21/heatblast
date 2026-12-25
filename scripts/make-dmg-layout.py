#!/usr/bin/env python3
# /// script
# dependencies = ["ds_store==1.3.4"]
# ///
"""Writes assets/macos/dmg.DS_Store: how the disk image's window looks.

It's the file Finder keeps a folder's view in: the window's size, and
Heatblast on the left with Applications on the right. scripts/make-dmg.sh
copies it into every disk image, so a release needs neither this script nor
Finder. Run it only to change the layout:

    uv run scripts/make-dmg-layout.py
"""

from pathlib import Path

from ds_store import DSStore

OUT = Path(__file__).resolve().parent.parent / "assets" / "macos" / "dmg.DS_Store"

WIDTH, HEIGHT = 540, 360
ICON = 128
# The centre of each icon, in points from the window's top left.
APP = (145, 150)
APPLICATIONS = (395, 150)

OUT.unlink(missing_ok=True)
with DSStore.open(str(OUT), "w+") as store:
    store["."]["vSrn"] = ("long", 1)
    store["."]["bwsp"] = {
        "WindowBounds": f"{{{{200, 200}}, {{{WIDTH}, {HEIGHT}}}}}",
        "ContainerShowSidebar": False,
        "ShowPathbar": False,
        "ShowSidebar": False,
        "ShowStatusBar": False,
        "ShowTabView": False,
        "ShowToolbar": False,
    }
    store["."]["icvp"] = {
        "viewOptionsVersion": 1,
        # Finder's own background, which follows light and dark mode.
        "backgroundType": 0,
        "backgroundColorRed": 1.0,
        "backgroundColorGreen": 1.0,
        "backgroundColorBlue": 1.0,
        "arrangeBy": "none",
        "gridOffsetX": 0.0,
        "gridOffsetY": 0.0,
        "gridSpacing": 100.0,
        "iconSize": float(ICON),
        "labelOnBottom": True,
        "showIconPreview": True,
        "showItemInfo": False,
        "textSize": 13.0,
    }
    store["Heatblast.app"]["Iloc"] = APP
    store["Applications"]["Iloc"] = APPLICATIONS

print(OUT)
