#!/bin/sh
# Assemble a portable Windows release folder + zip from built
# release binaries, and optionally an NSIS installer.
#
# Usage: scripts/package-windows.sh [--installer] [bin-dir] [out-dir]
#   bin-dir  directory holding the four .exe files (default:
#            target/release; for a cross build pass e.g.
#            target/x86_64-pc-windows-gnu/release)
#   out-dir  directory the staging folder and zip are written into
#            (default: target)
#   --installer
#            also build <out-dir>/open-macro-recorder-<version>-
#            windows-setup.exe from packaging/windows/installer.nsi
#            with makensis (NSIS; runs on Linux/macOS/Windows --
#            set MAKENSIS to override the binary). Per-user install
#            (no admin), Start Menu shortcut, .mcr association,
#            uninstaller; silent install/upgrade via /S, custom
#            folder via /D=<dir> as the last argument.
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
# Still needs a real Windows machine: verifying install/upgrade/
# uninstall and the association, DPI behaviour and long paths end
# to end, plus code signing / SmartScreen reputation (the installer
# is unsigned until a certificate exists).
set -eu

want_installer=0
if [ "${1:-}" = "--installer" ]; then
    want_installer=1
    shift
fi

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

if [ "$want_installer" -eq 1 ]; then
    makensis=${MAKENSIS:-makensis}
    if ! command -v "$makensis" >/dev/null 2>&1; then
        echo "package-windows: --installer needs makensis (NSIS) on PATH" >&2
        echo "  (Debian/Ubuntu: apt install nsis; or set MAKENSIS=/path/to/makensis)" >&2
        exit 1
    fi
    # VIProductVersion needs four numeric components, each <= 65535
    # (same clamping crates/ui/build.rs applies to the exe version
    # resource); strip any -prerelease/+build suffix and pad.
    vi_version=$(printf '%s' "$version" | sed 's/[-+].*$//' | awk -F. '{
        for (i = 1; i <= 4; i++) {
            v = ($i == "" ? 0 : $i); if (v > 65535) v = 65535
            printf "%s%s", (i > 1 ? "." : ""), v
        }
    }')
    estimated_size_kb=$(python3 - "$stage" <<'PYEOF'
import os
import sys

total = sum(os.path.getsize(os.path.join(sys.argv[1], name))
            for name in os.listdir(sys.argv[1]))
print(total // 1024 + 1)
PYEOF
)
    stage_abs=$(CDPATH= cd -- "$stage" && pwd)
    out_abs=$(CDPATH= cd -- "$out_dir" && pwd)
    setup_file="$out_abs/open-macro-recorder-$version-windows-setup.exe"
    "$makensis" -DVERSION="$version" -DVI_VERSION="$vi_version" \
        -DSTAGE_DIR="$stage_abs" -DOUT_FILE="$setup_file" \
        -DESTIMATED_SIZE_KB="$estimated_size_kb" \
        -DICON_FILE="$repo_root/assets/recorder/app.ico" \
        "$repo_root/packaging/windows/installer.nsi"
    echo "package-windows: wrote $setup_file (version $version, unsigned)"
fi
