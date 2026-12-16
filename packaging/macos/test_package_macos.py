#!/usr/bin/env python3
"""Assemble the .app with dummy binaries and validate its shape.

Runs anywhere (no macOS needed): the bundle layout, Info.plist
contents, and .icns container are all checked structurally. Real
Finder/LaunchServices behaviour still needs a real Mac (DOC-20).

Usage: python3 packaging/macos/test_package_macos.py
"""

import os
import plistlib
import struct
import subprocess
import sys
import tempfile

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))


def main() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        bin_dir = os.path.join(tmp, "bin")
        out_dir = os.path.join(tmp, "out")
        os.makedirs(bin_dir)
        for name in ("openrecorder", "openrecorder-launcher"):
            with open(os.path.join(bin_dir, name), "wb") as fh:
                fh.write(b"\xcf\xfa\xed\xfe dummy mach-o")
        subprocess.run(
            ["sh", os.path.join(REPO, "scripts", "package-macos.sh"),
             bin_dir, out_dir],
            check=True, capture_output=True, text=True,
        )
        app = os.path.join(out_dir, "OpenMacroRecorder.app")
        contents = os.path.join(app, "Contents")

        for rel in ("MacOS/openrecorder", "MacOS/openrecorder-launcher",
                    "Info.plist", "PkgInfo", "Resources/AppIcon.icns"):
            path = os.path.join(contents, rel)
            assert os.path.isfile(path), f"missing {rel}"
        for rel in ("MacOS/openrecorder", "MacOS/openrecorder-launcher"):
            assert os.access(os.path.join(contents, rel), os.X_OK), rel
        with open(os.path.join(contents, "PkgInfo"), "rb") as fh:
            assert fh.read() == b"APPL????"

        with open(os.path.join(contents, "Info.plist"), "rb") as fh:
            plist = plistlib.load(fh)
        assert plist["CFBundleExecutable"] == "openrecorder"
        assert plist["CFBundlePackageType"] == "APPL"
        assert "__VERSION__" not in plist["CFBundleShortVersionString"]
        assert "__BUILD_VERSION__" not in plist["CFBundleVersion"]
        # CFBundleVersion is the numeric core of the package version
        # (prerelease/build-metadata suffix stripped); the short
        # version keeps the full string.
        import re

        core = re.split(r"[-+]", plist["CFBundleShortVersionString"])[0]
        assert plist["CFBundleVersion"] == core
        assert re.fullmatch(r"\d+(\.\d+)*", plist["CFBundleVersion"])
        doc = plist["CFBundleDocumentTypes"][0]
        assert doc["CFBundleTypeExtensions"] == ["mcr"]
        assert doc["CFBundleTypeRole"] == "Editor"
        uti = plist["UTExportedTypeDeclarations"][0]
        assert uti["UTTypeIdentifier"] == doc["LSItemContentTypes"][0]
        assert uti["UTTypeTagSpecification"]["public.filename-extension"] == ["mcr"]

        with open(os.path.join(contents, "Resources", "AppIcon.icns"), "rb") as fh:
            icns = fh.read()
        assert icns[:4] == b"icns"
        assert struct.unpack(">I", icns[4:8])[0] == len(icns)
        assert icns[8:12] == b"ic08"  # 256x256 PNG payload
        entry_len = struct.unpack(">I", icns[12:16])[0]
        assert entry_len == len(icns) - 8
        assert icns[16:24] == b"\x89PNG\r\n\x1a\n"

        # A missing binary must fail loudly, not ship a broken bundle.
        os.remove(os.path.join(bin_dir, "openrecorder-launcher"))
        result = subprocess.run(
            ["sh", os.path.join(REPO, "scripts", "package-macos.sh"),
             bin_dir, out_dir],
            capture_output=True, text=True,
        )
        assert result.returncode != 0
        assert "openrecorder-launcher" in result.stderr

    print("test_package_macos: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
