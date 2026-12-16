#!/usr/bin/env python3
"""Build an .icns file from a PNG app icon, stdlib only.

The recorder icon ships as a 256x256 PNG (assets/recorder/Icons/
app_icon.png). Modern macOS accepts PNG payloads inside .icns
containers, so no iconutil/sips (macOS-only) is needed to assemble
the bundle on any host: the 256px image is stored under the `ic08`
(256x256) type and Finder/Dock scale it for other sizes. If a
larger source icon appears later, add its type here (`ic09` 512,
`ic10` 1024) — never upscale, a fabricated large entry looks worse
than a scaled 256.

Usage: make_icns.py <input.png> <output.icns>
"""

import struct
import sys

# PNG pixel size -> icns OSType for PNG payloads.
PNG_TYPES = {
    16: b"icp4",
    32: b"icp5",
    64: b"icp6",
    128: b"ic07",
    256: b"ic08",
    512: b"ic09",
    1024: b"ic10",
}


def png_size(data: bytes) -> tuple[int, int]:
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("input is not a PNG file")
    width, height = struct.unpack(">II", data[16:24])
    return width, height


def make_icns(png: bytes) -> bytes:
    width, height = png_size(png)
    if width != height or width not in PNG_TYPES:
        raise ValueError(
            f"icon must be square with a known icns size "
            f"{sorted(PNG_TYPES)}, got {width}x{height}"
        )
    entry = PNG_TYPES[width] + struct.pack(">I", len(png) + 8) + png
    return b"icns" + struct.pack(">I", len(entry) + 8) + entry


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    with open(argv[1], "rb") as fh:
        png = fh.read()
    try:
        icns = make_icns(png)
    except ValueError as exc:
        print(f"make_icns: {exc}", file=sys.stderr)
        return 1
    with open(argv[2], "wb") as fh:
        fh.write(icns)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
