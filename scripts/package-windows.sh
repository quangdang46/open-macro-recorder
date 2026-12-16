#!/bin/sh
# Assemble a portable Windows release folder + zip from built
# release binaries.
#
# Usage: scripts/package-windows.sh [bin-dir] [out-dir]
#   bin-dir  directory holding the four .exe files (default:
#            target/release; for a cross build pass e.g.
#            target/x86_64-pc-windows-gnu/release)
#   out-dir  directory the staging folder and zip are written into
#            (default: target)
#
# Writes:
#   <out-dir>/open-macro-recorder-<version>-windows/     staging folder
#   <out-dir>/open-macro-recorder-<version>-windows.zip  same, zipped
# with a flat layout inside (unzip anywhere and run; keep the exes
# together):
#   openrecorder.exe           GUI recorder
#   openrecorder-launcher.exe  hotkey launcher (the recorder spawns
#                              this sibling for the launcher utility)
#   openrecorder-compile.exe   compile a .mcr to a standalone exe
#   openrecorder-run.exe       compiled-macro runner; must sit next
#                              to openrecorder-compile.exe, which
#                              embeds this sibling as the template
#   LICENSE, NOTICE, README.md
#
# The GUI exes carry their application manifest (PerMonitorV2 DPI
# awareness, longPathAware, supportedOS) embedded as RT_MANIFEST by
# crates/ui/build.rs, so no sidecar .manifest is shipped — a sidecar
# would override the embedded one. The .mcr file association needs
# no installer either: the app registers it under HKCU on launch
# (crates/app/src/file_assoc.rs).
#
# Out of scope here, needs a real Windows machine: an Inno/NSIS/MSIX
# installer, code signing / SmartScreen reputation, and verifying
# the association, DPI behaviour and long paths end to end.
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
bin_dir=${1:-"$repo_root/target/release"}
out_dir=${2:-"$repo_root/target"}

for bin in openrecorder.exe openrecorder-launcher.exe \
           openrecorder-compile.exe openrecorder-run.exe; do
    if [ ! -f "$bin_dir/$bin" ]; then
        echo "package-windows: $bin_dir/$bin not found — build first:" >&2
        echo "  cargo build --release --target x86_64-pc-windows-gnu" >&2
        echo "  (then pass target/x86_64-pc-windows-gnu/release as bin-dir)" >&2
        exit 1
    fi
    # Refuse to package a non-Windows binary under an .exe name: a
    # PE image starts with the DOS "MZ" magic. This catches pointing
    # bin-dir at a Linux/macOS target/release by mistake.
    magic=$(head -c 2 "$bin_dir/$bin")
    if [ "$magic" != "MZ" ]; then
        echo "package-windows: $bin_dir/$bin is not a Windows PE binary (no MZ header)" >&2
        exit 1
    fi
done
for src in LICENSE NOTICE README.md; do
    if [ ! -f "$repo_root/$src" ]; then
        echo "package-windows: $repo_root/$src not found" >&2
        exit 1
    fi
done

# Single source of truth for the version: [workspace.package] in the
# root Cargo.toml (same value --version and About report).
version=$(sed -n '/^\[workspace\.package\]/,/^\[/ s/^version = "\([^"]*\)".*/\1/p' \
    "$repo_root/Cargo.toml" | head -n 1)
if [ -z "$version" ]; then
    echo "package-windows: could not read workspace version from Cargo.toml" >&2
    exit 1
fi

stage_name="open-macro-recorder-$version-windows"
stage="$out_dir/$stage_name"
zip_file="$stage.zip"

rm -rf "$stage"
mkdir -p "$stage"

for bin in openrecorder.exe openrecorder-launcher.exe \
           openrecorder-compile.exe openrecorder-run.exe; do
    cp "$bin_dir/$bin" "$stage/$bin"
done
cp "$repo_root/LICENSE" "$repo_root/NOTICE" "$repo_root/README.md" "$stage/"
chmod 644 "$stage/LICENSE" "$stage/NOTICE" "$stage/README.md"

# Zip via python3 (already required by the macOS packaging) so the
# archive is reproducible: sorted entries under the staging folder
# name, fixed timestamps, no host-specific extra fields.
rm -f "$zip_file"
python3 - "$stage" "$stage_name" "$zip_file" <<'PYEOF'
import os
import sys
import zipfile

stage, stage_name, zip_path = sys.argv[1:4]
with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as zf:
    for name in sorted(os.listdir(stage)):
        info = zipfile.ZipInfo(
            f"{stage_name}/{name}", date_time=(1980, 1, 1, 0, 0, 0))
        info.compress_type = zipfile.ZIP_DEFLATED
        info.external_attr = 0o644 << 16
        with open(os.path.join(stage, name), "rb") as fh:
            zf.writestr(info, fh.read())
PYEOF

echo "package-windows: wrote $stage and $zip_file (version $version)"
echo "package-windows: unzip anywhere and run openrecorder.exe (keep the four exes together)"
