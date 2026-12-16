#!/usr/bin/env python3
"""Assemble the Windows staging folder/zip with dummy binaries and
validate its shape, plus the embedded GUI application manifest.

Runs anywhere: layout, zip members/contents and the manifest XML
are all checked structurally, and the packaged exe names are
cross-checked against the workspace's bin targets so a renamed bin
cannot silently drop out of the release. Real Windows behaviour
(association, DPI at 125%/200%, long paths, SmartScreen) still
needs a real Windows machine (DOC-20), as does any future
installer.

Usage: python3 packaging/windows/test_package_windows.py
"""

import os
import re
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zipfile

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))

EXES = (
    "openrecorder.exe",
    "openrecorder-launcher.exe",
    "openrecorder-compile.exe",
    "openrecorder-run.exe",
)
DOCS = ("LICENSE", "NOTICE", "README.md")


def workspace_bin_names():
    """Bin target names from the product crates' Cargo.toml files
    plus the ui crate's src/bin/ (autodiscovered launcher)."""
    names = set()
    for crate in ("crates/ui", "crates/app"):
        with open(os.path.join(REPO, crate, "Cargo.toml"),
                  encoding="utf-8") as fh:
            names.update(re.findall(
                r'\[\[bin\]\]\s*\nname = "([^"]+)"', fh.read()))
    bin_dir = os.path.join(REPO, "crates/ui/src/bin")
    for entry in os.listdir(bin_dir):
        if entry.endswith(".rs"):
            names.add(entry[:-len(".rs")])
    return names


def check_manifest():
    path = os.path.join(REPO, "crates/ui/app.manifest")
    root = ET.parse(path).getroot()

    def texts(local):
        return [(e.text or "").strip() for e in root.iter()
                if e.tag.rsplit("}", 1)[-1] == local]

    # PerMonitorV2 is authoritative on Windows 10 1703+; the legacy
    # dpiAware True/PM stays as the older-Windows fallback.
    assert texts("dpiAwareness") == ["PerMonitorV2"], texts("dpiAwareness")
    assert texts("dpiAware") == ["True/PM"], texts("dpiAware")
    assert texts("longPathAware") == ["true"], texts("longPathAware")

    supported = {e.get("Id") for e in root.iter()
                 if e.tag.rsplit("}", 1)[-1] == "supportedOS"}
    assert supported == {
        "{35138b9a-5d96-4fbd-8e2d-a2440225f93a}",  # Windows 7
        "{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}",  # Windows 8
        "{1f676c76-80e1-4239-95bb-83d0f6d0da78}",  # Windows 8.1
        "{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}",  # Windows 10/11
    }, supported

    levels = [e for e in root.iter()
              if e.tag.rsplit("}", 1)[-1] == "requestedExecutionLevel"]
    assert len(levels) == 1
    assert levels[0].get("level") == "asInvoker"

    # The manifest only matters if build.rs embeds it into BOTH GUI
    # exes (recorder + launcher).
    with open(os.path.join(REPO, "crates/ui/build.rs"),
              encoding="utf-8") as fh:
        build_rs = fh.read()
    assert build_rs.count("set_manifest_file") == 2
    for bin_name in ("openrecorder", "openrecorder-launcher"):
        assert f'compile_for("{bin_name}")' in build_rs, bin_name


def main() -> int:
    check_manifest()

    # Every packaged exe is a real workspace bin, and every product
    # bin is packaged (the four must stay together: recorder ->
    # launcher sibling, compile -> run sibling template).
    assert {e[:-len(".exe")] for e in EXES} == workspace_bin_names(), \
        workspace_bin_names()

    with open(os.path.join(REPO, "Cargo.toml"), encoding="utf-8") as fh:
        version = re.search(
            r'\[workspace\.package\][^[]*?^version = "([^"]+)"',
            fh.read(), re.M | re.S).group(1)

    script = os.path.join(REPO, "scripts", "package-windows.sh")
    with tempfile.TemporaryDirectory() as tmp:
        bin_dir = os.path.join(tmp, "bin")
        out_dir = os.path.join(tmp, "out")
        os.makedirs(bin_dir)
        for name in EXES:
            with open(os.path.join(bin_dir, name), "wb") as fh:
                fh.write(b"MZ dummy pe " + name.encode())
        subprocess.run(["sh", script, bin_dir, out_dir],
                       check=True, capture_output=True, text=True)

        stage_name = f"open-macro-recorder-{version}-windows"
        stage = os.path.join(out_dir, stage_name)
        assert sorted(os.listdir(stage)) == sorted(EXES + DOCS)
        for name in EXES:
            with open(os.path.join(stage, name), "rb") as fh:
                assert fh.read() == b"MZ dummy pe " + name.encode(), name
        for name in DOCS:
            with open(os.path.join(stage, name), "rb") as fh:
                staged = fh.read()
            with open(os.path.join(REPO, name), "rb") as fh:
                assert staged == fh.read(), name
        # No sidecar manifest: the embedded RT_MANIFEST must not be
        # overridden by an external one.
        assert not any(n.endswith(".manifest")
                       for n in os.listdir(stage))

        # Zip mirrors the staging folder under one top-level dir,
        # with only relative paths and identical contents.
        with zipfile.ZipFile(stage + ".zip") as zf:
            assert zf.testzip() is None
            members = zf.namelist()
            assert members == sorted(
                f"{stage_name}/{n}" for n in EXES + DOCS), members
            assert all(not m.startswith(("/", "..")) for m in members)
            for name in EXES + DOCS:
                with open(os.path.join(stage, name), "rb") as fh:
                    assert zf.read(f"{stage_name}/{name}") == fh.read(), name

        # A missing binary must fail loudly, not ship a broken zip.
        os.remove(os.path.join(bin_dir, "openrecorder-run.exe"))
        result = subprocess.run(["sh", script, bin_dir, out_dir],
                                capture_output=True, text=True)
        assert result.returncode != 0
        assert "openrecorder-run.exe" in result.stderr

        # A non-PE binary (e.g. a Linux build) must be refused.
        with open(os.path.join(bin_dir, "openrecorder-run.exe"), "wb") as fh:
            fh.write(b"\x7fELF dummy")
        result = subprocess.run(["sh", script, bin_dir, out_dir],
                                capture_output=True, text=True)
        assert result.returncode != 0
        assert "not a Windows PE binary" in result.stderr

    print("test_package_windows: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
