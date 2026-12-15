#!/usr/bin/env python3

import json
import math
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MASTER = ROOT / "assets" / "icon.svg"
# The cut drawn for small sizes: sturdier ears, thicker grooves and a wider spindle hole.
SMALL = ROOT / "assets" / "icon-small.svg"
# The glyph alone, drawn larger since no container stands around it.
TRAY = ROOT / "assets" / "icon-tray.svg"

LINUX_SIZES = [16, 22, 24, 32, 48, 64, 128, 256, 512]
WINDOWS_SIZES = [16, 20, 24, 32, 40, 48, 64, 80, 96, 128, 256]
TRAY_SIZES = [18, 36]

ICNS_TYPES = [
    ("icp4", 16, 1),
    ("icp5", 32, 1),
    ("ic11", 16, 2),
    ("ic12", 32, 2),
    ("ic07", 128, 1),
    ("ic13", 128, 2),
    ("ic08", 256, 1),
    ("ic14", 256, 2),
    ("ic09", 512, 1),
    ("ic10", 512, 2),
]

SQUIRCLE_FILL = 824 / 1024
SQUIRCLE_RADIUS = 185.4 / 824
SQUIRCLE_SMOOTHING = 0.6
WINDOWS_RADIUS = 0.1875

# The largest displayed size, before any Retina scaling, that takes the small cut.
SMALL_UNTIL = 24
# How much of its drawn size the glyph keeps in the circle, whose corners cut closer to the ears.
ROUND_GLYPH = 0.93

ICON_CANVAS = 1024
NAMED_COLORS = {"white": "#ffffff", "black": "#000000"}


class Master:
    """Reads the background and the one filled glyph path of a master drawing."""

    def __init__(self, path):
        if not path.exists():
            sys.exit(f"icons: {path} is missing")

        svg = ET.parse(path).getroot()
        ns = "{http://www.w3.org/2000/svg}"

        box = svg.get("viewBox")
        if box is None:
            sys.exit(f"icons: {path.name} has no viewBox")

        _, _, width, height = (float(n) for n in box.split())
        if width != height:
            sys.exit(f"icons: {path.name} viewBox is not square")
        self.span = width

        rect = svg.find(f"{ns}rect")
        self.background = rect.get("fill") if rect is not None else "white"

        paths = svg.findall(f"{ns}path")
        if len(paths) != 1:
            sys.exit(f"icons: {path.name} needs exactly one glyph path, found {len(paths)}")
        self.outline = paths[0].get("d").strip()
        self.foreground = paths[0].get("fill", "black")
        self.rule = paths[0].get("fill-rule", "nonzero")

    def glyph(self, scale=1.0):
        """Draws the glyph, scaled about the middle of the canvas."""
        transform = ""
        if scale != 1.0:
            half = self.span / 2
            transform = (
                f' transform="translate({half:g} {half:g}) scale({scale:g})'
                f' translate({-half:g} {-half:g})"'
            )
        return (
            f'  <path d="{self.outline}" fill="{self.foreground}"'
            f' fill-rule="{self.rule}"{transform}/>'
        )


class Masters:
    """The drawing for large sizes, the cut for small ones and the tray glyph."""

    def __init__(self):
        self.large = Master(MASTER)
        self.small = Master(SMALL)
        self.tray = Master(TRAY)
        if self.small.span != self.large.span:
            sys.exit("icons: the small cut and the master differ in size")
        self.span = self.large.span
        self.background = self.large.background

    def at(self, pixels):
        """The drawing to show at `pixels` displayed pixels."""
        return self.small if pixels <= SMALL_UNTIL else self.large


def squircle(side, radius, smoothing):
    """Builds a square with smooth corners, keeping each corner within half its side."""
    budget = side / 2
    reach = (1 + smoothing) * radius
    if reach > budget:
        smoothing = budget / radius - 1
        reach = budget

    arc_measure = 90 * (1 - smoothing)
    arc = math.sin(math.radians(arc_measure / 2)) * radius * math.sqrt(2)
    alpha = (90 - arc_measure) / 2
    beta = 45 * smoothing
    span = radius * math.tan(math.radians(alpha / 2))
    c = span * math.cos(math.radians(beta))
    d = c * math.tan(math.radians(beta))
    b = (reach - arc - c - d) / 3
    a = 2 * b
    ab = a + b
    long = a + b + c
    mid = b + c

    def n(value):
        return f"{value:.4f}"

    return " ".join(
        [
            f"M{n(side - reach)} 0",
            f"c{n(a)} 0 {n(ab)} 0 {n(long)} {n(d)}",
            f"a{n(radius)} {n(radius)} 0 0 1 {n(arc)} {n(arc)}",
            f"c{n(d)} {n(c)} {n(d)} {n(mid)} {n(d)} {n(long)}",
            f"L{n(side)} {n(side - reach)}",
            f"c0 {n(a)} 0 {n(ab)} {n(-d)} {n(long)}",
            f"a{n(radius)} {n(radius)} 0 0 1 {n(-arc)} {n(arc)}",
            f"c{n(-c)} {n(d)} {n(-mid)} {n(d)} {n(-long)} {n(d)}",
            f"L{n(reach)} {n(side)}",
            f"c{n(-a)} 0 {n(-ab)} 0 {n(-long)} {n(-d)}",
            f"a{n(radius)} {n(radius)} 0 0 1 {n(-arc)} {n(-arc)}",
            f"c{n(-d)} {n(-c)} {n(-d)} {n(-mid)} {n(-d)} {n(-long)}",
            f"L0 {n(reach)}",
            f"c0 {n(-a)} 0 {n(-ab)} {n(d)} {n(-long)}",
            f"a{n(radius)} {n(radius)} 0 0 1 {n(arc)} {n(-arc)}",
            f"c{n(c)} {n(-d)} {n(mid)} {n(-d)} {n(long)} {n(-d)}",
            "Z",
        ]
    )


def round_svg(master, pixels):
    half = master.span / 2
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{master.span:g}"'
        f' height="{master.span:g}" viewBox="0 0 {master.span:g} {master.span:g}">\n'
        f'  <circle cx="{half:g}" cy="{half:g}" r="{half:g}"'
        f' fill="{master.background}"/>\n'
        f"{master.at(pixels).glyph(ROUND_GLYPH)}\n"
        f"</svg>\n"
    )


def squircle_svg(master, pixels):
    """Draws the macOS icon with its Dock margin at the requested logical size."""
    canvas = 1024.0
    side = canvas * SQUIRCLE_FILL
    inset = (canvas - side) / 2
    scale = side / master.span
    path = squircle(side, side * SQUIRCLE_RADIUS, SQUIRCLE_SMOOTHING)
    glyph = master.at(pixels * SQUIRCLE_FILL).glyph()
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{canvas:g}"'
        f' height="{canvas:g}" viewBox="0 0 {canvas:g} {canvas:g}">\n'
        f'  <g transform="translate({inset:g} {inset:g})">\n'
        f'    <path d="{path}" fill="{master.background}"/>\n'
        f'    <g transform="scale({scale:g})">\n'
        f"{glyph}\n"
        f"    </g>\n"
        f"  </g>\n"
        f"</svg>\n"
    )


def readme_svg(master):
    """Draws the squircle edge to edge in the master's own viewBox, without the macOS margin."""
    path = squircle(master.span, master.span * SQUIRCLE_RADIUS, SQUIRCLE_SMOOTHING)
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{master.span:g}"'
        f' height="{master.span:g}" viewBox="0 0 {master.span:g} {master.span:g}">\n'
        f'  <path d="{path}" fill="{master.background}"/>\n'
        f"{master.large.glyph()}\n"
        f"</svg>\n"
    )


def template_svg(master):
    tray = master.tray
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{tray.span:g}"'
        f' height="{tray.span:g}" viewBox="0 0 {tray.span:g} {tray.span:g}">\n'
        f"{tray.glyph()}\n"
        f"</svg>\n"
    )


def rounded_svg(master, pixels):
    radius = master.span * WINDOWS_RADIUS
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{master.span:g}"'
        f' height="{master.span:g}" viewBox="0 0 {master.span:g} {master.span:g}">\n'
        f'  <rect width="{master.span:g}" height="{master.span:g}"'
        f' rx="{radius:g}" ry="{radius:g}" fill="{master.background}"/>\n'
        f"{master.at(pixels).glyph()}\n"
        f"</svg>\n"
    )


def layer_svg(master):
    """Draws the glyph alone on the Icon Composer canvas, leaving the background to icon.json."""
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{ICON_CANVAS}"'
        f' height="{ICON_CANVAS}" viewBox="0 0 {master.span:g} {master.span:g}">\n'
        f"{master.large.glyph()}\n"
        f"</svg>\n"
    )


def srgb(color):
    """Converts a master color to the opaque sRGB string icon.json expects."""
    hex_color = NAMED_COLORS.get(color, color).lstrip("#")
    if not re.fullmatch(r"[0-9a-fA-F]{6}", hex_color):
        sys.exit(f"icons: unsupported color {color!r}")
    channels = ",".join(
        f"{int(hex_color[i:i + 2], 16) / 255:.5f}" for i in (0, 2, 4)
    )
    return f"srgb:{channels},1.00000"


def write_icon_bundle(master, path):
    """Writes the Icon Composer bundle macOS 26 derives its dark, clear and tinted icons from.

    Returns whether anything changed, since actool never compiles the same Assets.car twice.
    """
    background = {"solid": srgb(master.background)}
    # actool swaps any dark background for its own system-dark, so only the glyph varies.
    manifest = {
        "fill": background,
        "groups": [
            {
                "layers": [
                    {
                        "image-name": "glyph.svg",
                        "name": "glyph",
                        # Clear and tinted both draw the "tinted" variant, lit by luminance.
                        "fill-specializations": [
                            {"appearance": appearance, "value": background}
                            for appearance in ("dark", "tinted")
                        ],
                    }
                ],
                "shadow": {"kind": "neutral", "opacity": 0.5},
                "translucency": {"enabled": True, "value": 0.5},
            }
        ],
        "supported-platforms": {"squares": ["macOS"]},
    }
    files = {
        path / "icon.json": json.dumps(manifest, indent=2) + "\n",
        path / "Assets" / "glyph.svg": layer_svg(master),
    }
    if all(
        file.exists() and file.read_text(encoding="utf-8") == text
        for file, text in files.items()
    ):
        return False

    shutil.rmtree(path, ignore_errors=True)
    (path / "Assets").mkdir(parents=True)
    for file, text in files.items():
        file.write_text(text, encoding="utf-8")
    return True


def compile_icon_bundle(bundle, workdir, target):
    """Compiles the bundle with actool, which needs macOS and Xcode 26 or later."""
    out = workdir / "actool"
    out.mkdir()
    run = subprocess.run(
        [
            "xcrun", "actool", str(bundle),
            "--compile", str(out),
            "--app-icon", bundle.stem,
            "--include-all-app-icons",
            "--platform", "macosx",
            "--minimum-deployment-target", "11.0",
            "--output-partial-info-plist", str(out / "partial.plist"),
            "--errors", "--warnings",
            "--output-format", "human-readable-text",
        ],
        capture_output=True,
        text=True,
    )
    # actool reports its errors on stdout, so they are shown only when it fails
    if run.returncode != 0:
        sys.exit(f"icons: actool failed\n{run.stdout}{run.stderr}")
    shutil.copyfile(out / "Assets.car", target)


def rasterize(svg_text, pixels, workdir, name):
    """Renders directly from vector artwork onto a transparent pixel canvas."""
    source = workdir / f"{name}.svg"
    target = workdir / f"{name}.png"
    source.write_text(svg_text, encoding="utf-8")
    subprocess.run(
        [
            "rsvg-convert",
            "--width", str(pixels),
            "--height", str(pixels),
            "--keep-aspect-ratio",
            "--background-color", "none",
            "--output", str(target),
            str(source),
        ],
        check=True,
    )
    return target.read_bytes()


def write_ico(entries, path):
    """Packs RGBA PNGs into a Windows icon family with 32-bit directory entries."""
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = len(header) + 16 * len(entries)
    directory = b""
    payload = b""
    for pixels, blob in entries:
        directory += struct.pack(
            "<BBBBHHII",
            0 if pixels >= 256 else pixels,
            0 if pixels >= 256 else pixels,
            0,
            0,
            1,
            32,
            len(blob),
            offset,
        )
        payload += blob
        offset += len(blob)
    path.write_bytes(header + directory + payload)


def write_icns(entries, path):
    """Packs standard and Retina PNG representations into a macOS icon family."""
    body = b""
    for kind, blob in entries:
        body += kind.encode("ascii") + struct.pack(">I", len(blob) + 8) + blob
    path.write_bytes(b"icns" + struct.pack(">I", len(body) + 8) + body)


def main():
    if not shutil.which("rsvg-convert"):
        sys.exit("icons: rsvg-convert missing, run under `nix shell nixpkgs#librsvg`")

    master = Masters()
    assets = ROOT / "assets"

    with tempfile.TemporaryDirectory() as tmp:
        workdir = Path(tmp)

        scalable = assets / "linux" / "musicat.svg"
        scalable.parent.mkdir(parents=True, exist_ok=True)
        scalable.write_text(round_svg(master, 512), encoding="utf-8")

        (assets / "macos").mkdir(parents=True, exist_ok=True)
        (assets / "macos" / "musicat.svg").write_text(readme_svg(master), encoding="utf-8")
        (assets / "windows").mkdir(parents=True, exist_ok=True)
        (assets / "windows" / "musicat.svg").write_text(
            rounded_svg(master, 512), encoding="utf-8"
        )

        for pixels in LINUX_SIZES:
            blob = rasterize(round_svg(master, pixels), pixels, workdir, f"l{pixels}")
            target = (
                assets
                / "linux"
                / "icons"
                / "hicolor"
                / f"{pixels}x{pixels}"
                / "apps"
                / "musicat.png"
            )
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(blob)

        icns = []
        for kind, points, scale in ICNS_TYPES:
            blob = rasterize(
                squircle_svg(master, points), points * scale, workdir, kind
            )
            icns.append((kind, blob))
        write_icns(icns, assets / "macos" / "musicat.icns")

        ico = [
            (
                pixels,
                rasterize(rounded_svg(master, pixels), pixels, workdir, f"w{pixels}"),
            )
            for pixels in WINDOWS_SIZES
        ]
        windows = assets / "windows"
        windows.mkdir(parents=True, exist_ok=True)
        write_ico(ico, windows / "musicat.ico")

        tray = assets / "tray"
        tray.mkdir(parents=True, exist_ok=True)
        for pixels in TRAY_SIZES:
            blob = rasterize(template_svg(master), pixels, workdir, f"t{pixels}")
            (tray / f"template-{pixels}.png").write_bytes(blob)
        for obsolete in ["template-32.png", "template-64.png", "sonora.png"]:
            (tray / obsolete).unlink(missing_ok=True)

        # Last, so an actool failure leaves every other icon already written.
        bundle = assets / "macos" / "musicat.icon"
        car = assets / "macos" / "Assets.car"
        compiled = False
        if sys.platform != "darwin":
            print("icons: actool needs macOS, musicat.icon and Assets.car left as they were")
        # A catalog compiled under another bundle name lacks the one Info.plist asks for.
        elif (
            write_icon_bundle(master, bundle)
            or not car.exists()
            or bundle.stem.encode() not in car.read_bytes()
        ):
            car.unlink(missing_ok=True)
            compile_icon_bundle(bundle, workdir, car)
            compiled = True

    print(
        f"icons: {len(LINUX_SIZES)} linux png, 1 linux svg, 1 icns, 1 ico,"
        f" {len(TRAY_SIZES)} tray png, 1 macos svg, 1 windows svg"
        f"{', 1 icon bundle, 1 car' if compiled else ''}"
    )


if __name__ == "__main__":
    main()
