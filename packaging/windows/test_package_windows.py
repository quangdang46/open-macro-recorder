#!/usr/bin/env python3
"""Assemble the Windows staging folder/zip (and, when makensis is
available, the NSIS installer) with dummy binaries and validate
their shape, plus the embedded GUI application manifest.

Runs anywhere: layout, zip members/contents, the manifest XML and
the installer script are all checked structurally, the packaged
exe names are cross-checked against the workspace's bin targets so
a renamed bin cannot silently drop out of the release, and the
installer's .mcr association is cross-checked against the prog id
/ extension constants the app itself registers. When makensis
(NSIS) is on PATH the installer is also really assembled from the
dummy binaries. Real Windows behaviour (install/upgrade/uninstall,
association, DPI at 125%/200%, long paths, SmartScreen) still
needs a real Windows machine (DOC-20).

Usage: python3 packaging/windows/test_package_windows.py
"""

import os
import shutil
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


def rust_const(path, name):
    with open(os.path.join(REPO, path), encoding="utf-8") as fh:
        match = re.search(rf'{name}: &str = "([^"]+)"', fh.read())
    assert match, f"{name} not found in {path}"
    return match.group(1)


def check_installer_script(version):
    """Structural pins for packaging/windows/installer.nsi: the
    per-user contract, the files/shortcuts/registry it writes, and
    that uninstall removes exactly that (and no user data)."""
    with open(os.path.join(REPO, "packaging/windows/installer.nsi"),
              encoding="utf-8") as fh:
        nsi = fh.read()

    # Per-user only: no admin, no per-machine registry, install
    # under the user profile. The 64-bit view + RunningX64 guard
    # keep the 32-bit installer process honest about the 64-bit
    # payload.
    assert "RequestExecutionLevel user" in nsi
    assert "HKLM" not in nsi
    assert 'InstallDir "$LOCALAPPDATA\\Programs\\OpenMacroRecorder"' in nsi
    assert "SetShellVarContext current" in nsi
    assert "SetRegView 64" in nsi
    assert "${RunningX64}" in nsi

    # Version is stamped by the packaging script from Cargo.toml,
    # never hardcoded in the .nsi.
    assert version not in nsi, "version hardcoded in installer.nsi"
    for define in ("VERSION", "VI_VERSION", "STAGE_DIR", "OUT_FILE",
                   "ESTIMATED_SIZE_KB", "ICON_FILE"):
        assert f"${{{define}}}" in nsi, define
    assert 'VIProductVersion "${VI_VERSION}"' in nsi
    assert 'OutFile "${OUT_FILE}"' in nsi

    # Every staged file is installed and removed again; the four
    # exes must stay together (recorder -> launcher sibling,
    # compile -> run sibling template).
    for name in EXES + DOCS:
        assert f'File "${{STAGE_DIR}}/{name}"' in nsi, name
        assert f'Delete "$INSTDIR\\{name}"' in nsi, name
    assert "SetOverwrite on" in nsi  # upgrade-over-install
    assert 'WriteUninstaller "$INSTDIR\\Uninstall.exe"' in nsi

    # Start Menu shortcuts (app + uninstaller), optional desktop
    # shortcut, launch-on-finish.
    assert ("$SMPROGRAMS\\OpenMacroRecorder\\OpenMacroRecorder.lnk"
            in nsi)
    assert "Uninstall OpenMacroRecorder.lnk" in nsi
    assert 'Section /o "Desktop shortcut"' in nsi
    assert "$DESKTOP\\OpenMacroRecorder.lnk" in nsi
    assert 'MUI_FINISHPAGE_RUN "$INSTDIR\\openrecorder.exe"' in nsi

    # Add/Remove Programs entry, incl. silent uninstall and the
    # recorded location the upgrade path reads back.
    uninstall_key = (r"Software\Microsoft\Windows\CurrentVersion"
                     r"\Uninstall\OpenMacroRecorder")
    assert uninstall_key in nsi
    for value in ("DisplayName", "DisplayVersion", "Publisher",
                  "DisplayIcon", "InstallLocation", "UninstallString",
                  "QuietUninstallString", "EstimatedSize",
                  "NoModify", "NoRepair"):
        assert f'"{value}"' in nsi, value
    assert "'\"$INSTDIR\\Uninstall.exe\" /S'" in nsi
    assert f'DeleteRegKey HKCU \\\n    "{uninstall_key}"' in nsi or \
        uninstall_key in nsi.split('Section "Uninstall"')[1]

    # .mcr association matches what the app registers itself
    # (crates/app/src/file_assoc.rs), so installer and app cannot
    # drift apart; uninstall drops it only while it still points
    # at this prog id.
    prog_id = rust_const("crates/app/src/file_assoc.rs", "MCR_PROG_ID")
    extension = rust_const("crates/app/src/file_assoc.rs",
                           "MCR_EXTENSION")
    assert f'WriteRegStr HKCU "Software\\Classes\\{extension}" "" ' \
        f'"{prog_id}"' in nsi
    assert (f'"Software\\Classes\\{prog_id}\\DefaultIcon"' in nsi)
    assert (f'"Software\\Classes\\{prog_id}\\shell\\open\\command"'
            in nsi)
    assert '\'"$INSTDIR\\openrecorder.exe" "%1"\'' in nsi
    # DefaultIcon quotes the exe too, matching icon_value in
    # file_assoc.rs (the app rewrites both values on every launch).
    assert '\'"$INSTDIR\\openrecorder.exe",0\'' in nsi
    uninstall = nsi.split('Section "Uninstall"')[1]
    assert f'ReadRegStr $0 HKCU "Software\\Classes\\{extension}" ""' \
        in uninstall
    assert f'${{If}} $0 == "{prog_id}"' in uninstall
    assert (f'DeleteRegValue HKCU "Software\\Classes\\{extension}" ""'
            in uninstall)
    assert f'DeleteRegKey HKCU "Software\\Classes\\{prog_id}"' \
        in uninstall
    # Explorer is told the association changed, both ways.
    assert nsi.count("SHChangeNotify") == 2

    # Uninstall must not take user data with it: no recursive
    # delete of the install folder, nothing under AppData.
    assert "RMDir /r" not in nsi
    assert 'RMDir "$INSTDIR"' in uninstall
    assert "$APPDATA" not in nsi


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

    check_installer_script(version)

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

        # --installer without makensis must fail loudly (the zip
        # alone is not the installer the caller asked for).
        with open(os.path.join(bin_dir, "openrecorder-run.exe"), "wb") as fh:
            fh.write(b"MZ dummy pe openrecorder-run.exe")
        env = dict(os.environ, MAKENSIS="/nonexistent/makensis")
        result = subprocess.run(
            ["sh", script, "--installer", bin_dir, out_dir],
            capture_output=True, text=True, env=env)
        assert result.returncode != 0
        assert "makensis" in result.stderr

        # With makensis (NSIS) present, really assemble the
        # installer from the dummy binaries. This proves the .nsi
        # compiles and embeds the payload; installing/upgrading/
        # uninstalling it still needs a real Windows machine.
        if shutil.which("makensis"):
            subprocess.run(
                ["sh", script, "--installer", bin_dir, out_dir],
                check=True, capture_output=True, text=True)
            setup = os.path.join(
                out_dir,
                f"open-macro-recorder-{version}-windows-setup.exe")
            with open(setup, "rb") as fh:
                assert fh.read(2) == b"MZ", setup
            # NSIS stub + compressed payload + icon: comfortably
            # larger than the dummy staging folder it embeds.
            assert os.path.getsize(setup) > 100_000, setup
        else:
            print("test_package_windows: makensis not found, "
                  "installer assembly not exercised")

    print("test_package_windows: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
