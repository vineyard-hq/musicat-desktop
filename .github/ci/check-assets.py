"""Check shipped resources, including assets a host-only build never opens."""

import plistlib
import re
import struct
import sys
from pathlib import Path
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parents[2]
ASSETS = ROOT / "assets"


def required():
    """Fluent syntax and translated keys are checked by the i18n crate."""
    for name in (
        "COPYING", "docs/THIRD-PARTY.md", "packaging/windows/musicat.iss",
        "scripts/install-licenses.sh",
        "assets/linux/musicat.desktop", "assets/macos/Info.plist",
        "assets/macos/musicat.entitlements", "assets/macos/Assets.car",
        "assets/macos/musicat.icns", "assets/windows/musicat.ico",
        "assets/fonts/LICENSE.txt", "assets/icons/LICENSE", "assets/icon.svg",
    ):
        yield ROOT / name
    for family in ("Inter", "Vazirmatn"):
        for face in ("Regular", "Medium", "SemiBold", "Bold"):
            yield ASSETS / "fonts" / f"{family}-{face}.ttf"
    for face in ("Inter-Italic", "MusicatHangul"):
        yield ASSETS / "fonts" / f"{face}.ttf"
    for bundle in ("common", "equalizer", "menus", "pages", "player", "settings", "toasts"):
        yield ASSETS / "i18n/en-US" / f"{bundle}.ftl"
    for pack in ("lucide", "solar", "iconoir", "remix"):
        yield ASSETS / "icons" / pack / "pin.svg"
    for size in (16, 22, 24, 32, 48, 64, 128, 256, 512):
        yield ASSETS / f"linux/icons/hicolor/{size}x{size}/apps/musicat.png"
    for extension in ("svg", "ttf", "ftl", "png"):
        yield from ASSETS.rglob(f"*.{extension}")


def check(path):
    data = path.read_bytes()
    if not data:
        raise ValueError("empty file")
    signatures = {
        ".ttf": (b"\x00\x01\x00\x00", b"OTTO"),
        ".ico": b"\x00\x00\x01\x00",
        ".icns": b"icns",
        ".png": b"\x89PNG\r\n\x1a\n",
    }
    if path.suffix in signatures and not data.startswith(signatures[path.suffix]):
        raise ValueError("incorrect file signature")
    if path.suffix == ".svg" and ElementTree.fromstring(data).tag.split("}")[-1] != "svg":
        raise ValueError("expected SVG root")
    if path.suffix in (".plist", ".entitlements"):
        plistlib.loads(data)
    if path.suffix == ".ftl" and not data.decode("utf-8").strip():
        raise ValueError("empty translation bundle")
    if path.name == "musicat.png":
        size = int(path.parents[1].name.split("x")[0])
        if struct.unpack(">II", data[16:24]) != (size, size):
            raise ValueError(f"expected {size}x{size} icon")


def main():
    paths = set(required())
    # Each icon referenced by the app needs a fallback regardless of the active pack.
    for source in (ROOT / "crates").rglob("*.rs"):
        for icon in re.findall(r'"icons/([\w-]+\.svg)"', source.read_text(encoding="utf-8")):
            if not (ASSETS / "icons/common" / icon).is_file():
                paths.add(ASSETS / "icons/lucide" / icon)
    errors = []
    for path in sorted(paths):
        try:
            check(path)
        except (OSError, ValueError, ElementTree.ParseError, struct.error) as error:
            errors.append(f"{path.relative_to(ROOT)}: {error}")
    if errors:
        sys.exit("\n".join(errors))
    print(f"Checked {len(paths)} resources")


if __name__ == "__main__":
    main()
