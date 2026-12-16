#!/bin/sh
# Assemble OpenMacroRecorder.app from built release binaries.
#
# Usage: scripts/package-macos.sh [bin-dir] [out-dir]
#   bin-dir  directory holding `openrecorder` and
#            `openrecorder-launcher` (default: target/release)
#   out-dir  directory the .app is written into (default: target)
#
# The launcher must sit next to the recorder inside Contents/MacOS:
# the recorder spawns its sibling `openrecorder-launcher` for the
# hotkey-launcher utility, and the .mcr document type declared in
# Info.plist only takes effect from inside a bundle. The bundle is
# ad-hoc signed when `codesign` is available (macOS); an unsigned
# bundle still runs locally after the usual Gatekeeper prompt, but
# TCC permissions (Accessibility / Input Monitoring / Screen
# Recording) stick to the bundle identity far more reliably signed.
# Notarization needs a Developer ID and is out of scope here.
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
bin_dir=${1:-"$repo_root/target/release"}
out_dir=${2:-"$repo_root/target"}
app="$out_dir/OpenMacroRecorder.app"

for bin in openrecorder openrecorder-launcher; do
    if [ ! -f "$bin_dir/$bin" ]; then
        echo "package-macos: $bin_dir/$bin not found — build first:" >&2
        echo "  cargo build --release -p openrecorder-ui" >&2
        exit 1
    fi
done

# Single source of truth for the version: [workspace.package] in the
# root Cargo.toml (same value --version and About report).
version=$(sed -n '/^\[workspace\.package\]/,/^\[/ s/^version = "\([^"]*\)".*/\1/p' \
    "$repo_root/Cargo.toml" | head -n 1)
if [ -z "$version" ]; then
    echo "package-macos: could not read workspace version from Cargo.toml" >&2
    exit 1
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

cp "$bin_dir/openrecorder" "$app/Contents/MacOS/openrecorder"
cp "$bin_dir/openrecorder-launcher" "$app/Contents/MacOS/openrecorder-launcher"
chmod +x "$app/Contents/MacOS/openrecorder" \
    "$app/Contents/MacOS/openrecorder-launcher"

# CFBundleVersion must be a numeric dotted build version, so a
# prerelease/build-metadata suffix (`0.2.0-beta.1`) is stripped for
# it; CFBundleShortVersionString keeps the full package version.
build_version=$(printf '%s' "$version" | sed 's/[-+].*$//')
sed -e "s/__BUILD_VERSION__/$build_version/g" \
    -e "s/__VERSION__/$version/g" \
    "$repo_root/packaging/macos/Info.plist.in" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

python3 "$repo_root/packaging/macos/make_icns.py" \
    "$repo_root/assets/recorder/Icons/app_icon.png" \
    "$app/Contents/Resources/AppIcon.icns"

if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "$app" || \
        echo "package-macos: ad-hoc codesign failed; bundle left unsigned" >&2
else
    echo "package-macos: codesign not available; bundle left unsigned" >&2
fi

echo "package-macos: wrote $app (version $version)"
