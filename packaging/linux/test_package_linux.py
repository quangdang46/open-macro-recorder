#!/usr/bin/env python3
"""Assemble the Linux staging tree/tarball with dummy binaries and
validate its shape.

Runs anywhere: layout, desktop-entry contents, mime package, icon
dimensions and tarball members are all checked structurally, and the
packaged ids are cross-checked against the runtime registration
constants in crates/app/src/file_assoc.rs (and the launcher icon name
in crates/ui/src/launcher_dialogs.rs) so the packaged handler cannot
drift from the one the app registers itself. Real GNOME/KDE
behaviour (menu entry, double-click .mcr, icon theme lookup) still
needs a real desktop (DOC-20).

Usage: python3 packaging/linux/test_package_linux.py
"""

import configparser
import os
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import xml.etree.ElementTree as ET

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))


def rust_const(path, name):
    with open(os.path.join(REPO, path), encoding="utf-8") as fh:
        match = re.search(rf'{name}: &str = "([^"]+)"', fh.read())
    assert match, f"{name} not found in {path}"
    return match.group(1)


def png_size(path):
    with open(path, "rb") as fh:
        header = fh.read(24)
    assert header[:8] == b"\x89PNG\r\n\x1a\n", path
    return struct.unpack(">II", header[16:24])


def main() -> int:
    mime_type = rust_const("crates/app/src/file_assoc.rs", "MCR_MIME_TYPE")
    desktop_file = rust_const("crates/app/src/file_assoc.rs", "MCR_DESKTOP_FILE")
    mime_package = rust_const(
        "crates/app/src/file_assoc.rs", "MCR_MIME_PACKAGE_FILE")
    icon_rel = rust_const("crates/app/src/file_assoc.rs", "MCR_ICON_REL_PATH")
    launcher_icon_rel = rust_const(
        "crates/ui/src/launcher_dialogs.rs", "AUTOSTART_ICON_REL_PATH")

    with open(os.path.join(REPO, "Cargo.toml"), encoding="utf-8") as fh:
        version = re.search(
            r'\[workspace\.package\][^[]*?^version = "([^"]+)"',
            fh.read(), re.M | re.S).group(1)

    with tempfile.TemporaryDirectory() as tmp:
        bin_dir = os.path.join(tmp, "bin")
        out_dir = os.path.join(tmp, "out")
        os.makedirs(bin_dir)
        for name in ("openrecorder", "openrecorder-launcher"):
            with open(os.path.join(bin_dir, name), "wb") as fh:
                fh.write(b"\x7fELF dummy")
        subprocess.run(
            ["sh", os.path.join(REPO, "scripts", "package-linux.sh"),
             bin_dir, out_dir],
            check=True, capture_output=True, text=True,
        )
        stage = os.path.join(out_dir, f"open-macro-recorder-{version}-linux")
        expected = (
            "usr/bin/openrecorder",
            "usr/bin/openrecorder-launcher",
            f"usr/share/applications/{desktop_file}",
            f"usr/share/mime/packages/{mime_package}",
            f"usr/share/{icon_rel}",
            f"usr/share/{launcher_icon_rel}",
            "usr/share/doc/open-macro-recorder/LICENSE",
            "usr/share/doc/open-macro-recorder/NOTICE",
        )
        for rel in expected:
            assert os.path.isfile(os.path.join(stage, rel)), f"missing {rel}"
        for rel in expected[:2]:
            assert os.access(os.path.join(stage, rel), os.X_OK), rel

        # Desktop entry parses and agrees with the runtime handler.
        parser = configparser.ConfigParser(interpolation=None)
        parser.optionxform = str
        parser.read(os.path.join(stage, "usr/share/applications", desktop_file))
        entry = parser["Desktop Entry"]
        assert entry["Type"] == "Application"
        assert entry["Name"] == "OpenMacroRecorder"
        assert entry["Exec"] == "openrecorder %f"
        assert entry["Icon"] + ".png" == os.path.basename(icon_rel)
        assert entry["Terminal"] == "false"
        assert "Utility" in entry["Categories"].rstrip(";").split(";")
        assert entry["MimeType"] == mime_type + ";"

        # Mime package declares the same type for *.mcr.
        ns = {"m": "http://www.freedesktop.org/standards/shared-mime-info"}
        root = ET.parse(os.path.join(
            stage, "usr/share/mime/packages", mime_package)).getroot()
        types = root.findall("m:mime-type", ns)
        assert [t.get("type") for t in types] == [mime_type]
        assert types[0].find("m:glob", ns).get("pattern") == "*.mcr"

        # Icons are real PNGs whose size matches their hicolor dir.
        for rel in (icon_rel, launcher_icon_rel):
            size = int(re.search(r"hicolor/(\d+)x\d+/", rel).group(1))
            assert png_size(os.path.join(stage, "usr/share", rel)) == (size, size), rel

        # Tarball mirrors the staging tree, with only relative usr/ paths.
        with tarfile.open(stage + ".tar.gz") as tar:
            members = {m.name.rstrip("/") for m in tar.getmembers() if m.isfile()}
        assert members == set(expected), members
        assert all(not m.startswith(("/", "..")) for m in members)

        # A missing binary must fail loudly, not ship a broken tree.
        os.remove(os.path.join(bin_dir, "openrecorder-launcher"))
        result = subprocess.run(
            ["sh", os.path.join(REPO, "scripts", "package-linux.sh"),
             bin_dir, out_dir],
            capture_output=True, text=True,
        )
        assert result.returncode != 0
        assert "openrecorder-launcher" in result.stderr

    print("test_package_linux: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
