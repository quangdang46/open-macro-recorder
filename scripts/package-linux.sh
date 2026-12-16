#!/bin/sh
# Assemble a Linux install tree + tarball from built release binaries.
#
# Usage: scripts/package-linux.sh [bin-dir] [out-dir]
#   bin-dir  directory holding `openrecorder` and
#            `openrecorder-launcher` (default: target/release)
#   out-dir  directory the staging tree and tarball are written into
#            (default: target)
#
# Writes:
#   <out-dir>/open-macro-recorder-<version>-linux/        staging tree
#   <out-dir>/open-macro-recorder-<version>-linux.tar.gz  same, tarred
# with the freedesktop layout inside:
#   usr/bin/openrecorder, usr/bin/openrecorder-launcher
#   usr/share/applications/OpenMacroRecorder.desktop
#   usr/share/icons/hicolor/{256x256,128x128}/apps/*.png
#   usr/share/mime/packages/open-macro-recorder.xml
#   usr/share/doc/open-macro-recorder/{LICENSE,NOTICE}
# Install with e.g. `sudo tar -xzf <tarball> -C /`, then refresh the
# desktop/mime/icon caches (update-desktop-database,
# update-mime-database /usr/share/mime, gtk-update-icon-cache) — or
# let the distro package manager do that from the staging tree.
#
# The desktop-entry id and MIME type deliberately match the runtime
# registration in crates/app/src/file_assoc.rs (OpenMacroRecorder.desktop,
# application/x-open-macro-recorder): the app re-registers the .mcr
# association under the user's XDG dirs on launch, and the packaged
# system copy must be the same handler, not a competing one. The
# launcher must sit next to the recorder in usr/bin: the recorder
# spawns its sibling `openrecorder-launcher` for the hotkey-launcher
# utility. No StartupWMClass is declared: nothing in the Slint/winit
# setup pins a WM_CLASS/app-id to match against, and guessing one
# breaks taskbar grouping instead of fixing it.
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
bin_dir=${1:-"$repo_root/target/release"}
out_dir=${2:-"$repo_root/target"}

for bin in openrecorder openrecorder-launcher; do
    if [ ! -f "$bin_dir/$bin" ]; then
        echo "package-linux: $bin_dir/$bin not found — build first:" >&2
        echo "  cargo build --release -p openrecorder-ui" >&2
        exit 1
    fi
done
for src in packaging/linux/OpenMacroRecorder.desktop \
           packaging/linux/open-macro-recorder.xml \
           assets/recorder/Icons/app_icon.png \
           assets/launcher/Icons/app_icon.png \
           LICENSE NOTICE; do
    if [ ! -f "$repo_root/$src" ]; then
        echo "package-linux: $repo_root/$src not found" >&2
        exit 1
    fi
done

# Single source of truth for the version: [workspace.package] in the
# root Cargo.toml (same value --version and About report).
version=$(sed -n '/^\[workspace\.package\]/,/^\[/ s/^version = "\([^"]*\)".*/\1/p' \
    "$repo_root/Cargo.toml" | head -n 1)
if [ -z "$version" ]; then
    echo "package-linux: could not read workspace version from Cargo.toml" >&2
    exit 1
fi

stage="$out_dir/open-macro-recorder-$version-linux"
tarball="$stage.tar.gz"

rm -rf "$stage"
mkdir -p "$stage/usr/bin" \
         "$stage/usr/share/applications" \
         "$stage/usr/share/icons/hicolor/256x256/apps" \
         "$stage/usr/share/icons/hicolor/128x128/apps" \
         "$stage/usr/share/mime/packages" \
         "$stage/usr/share/doc/open-macro-recorder"

cp "$bin_dir/openrecorder" "$stage/usr/bin/openrecorder"
cp "$bin_dir/openrecorder-launcher" "$stage/usr/bin/openrecorder-launcher"
chmod +x "$stage/usr/bin/openrecorder" "$stage/usr/bin/openrecorder-launcher"

cp "$repo_root/packaging/linux/OpenMacroRecorder.desktop" \
   "$stage/usr/share/applications/OpenMacroRecorder.desktop"
cp "$repo_root/packaging/linux/open-macro-recorder.xml" \
   "$stage/usr/share/mime/packages/open-macro-recorder.xml"
cp "$repo_root/assets/recorder/Icons/app_icon.png" \
   "$stage/usr/share/icons/hicolor/256x256/apps/open-macro-recorder.png"
cp "$repo_root/assets/launcher/Icons/app_icon.png" \
   "$stage/usr/share/icons/hicolor/128x128/apps/open-macro-recorder-launcher.png"
cp "$repo_root/LICENSE" "$repo_root/NOTICE" \
   "$stage/usr/share/doc/open-macro-recorder/"
chmod 644 "$stage/usr/share/applications/OpenMacroRecorder.desktop" \
          "$stage/usr/share/mime/packages/open-macro-recorder.xml" \
          "$stage/usr/share/icons/hicolor/256x256/apps/open-macro-recorder.png" \
          "$stage/usr/share/icons/hicolor/128x128/apps/open-macro-recorder-launcher.png" \
          "$stage/usr/share/doc/open-macro-recorder/LICENSE" \
          "$stage/usr/share/doc/open-macro-recorder/NOTICE"

rm -f "$tarball"
tar -czf "$tarball" -C "$stage" usr

echo "package-linux: wrote $stage and $tarball (version $version)"
echo "package-linux: install with: sudo tar -xzf \"$tarball\" -C /"
