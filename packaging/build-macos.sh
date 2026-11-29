#!/bin/bash
set -euo pipefail

if [[ $(uname -s) != Darwin ]]; then
    echo "Run this script on macOS." >&2
    exit 1
fi

root=$(cd "$(dirname "$0")/.." && pwd)
if [[ $# -ne 1 ]]; then
    echo "Usage: $0 OUTPUT_DIR" >&2
    exit 2
fi

mkdir -p "$1"
out=$(cd "$1" && pwd)
target=${CARGO_TARGET_DIR:-"$root/target"}
mkdir -p "$target"
target=$(cd "$target" && pwd)
export CARGO_TARGET_DIR="$target"
cargo_bin=${CARGO:-cargo}
version=$(sed -n 's/^pub const RELEASE: &str = "\([^"]*\)";/\1/p' "$root/src/gui/mod.rs")
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Expected a numeric release version in src/gui/mod.rs." >&2
    exit 1
fi
arch=$(uname -m)
case "$arch" in
    arm64) triple=aarch64-apple-darwin ;;
    x86_64) triple=x86_64-apple-darwin ;;
    *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
esac

image="$out/dlm-$version-macos-$arch.dmg"
if [[ -e "$image" || -L "$image" ]]; then
    echo "Disk image already exists: $image" >&2
    exit 2
fi

"$cargo_bin" build --manifest-path "$root/Cargo.toml" --locked --release --target "$triple" \
    --bin dlm --bin dlm-gui --bin dlm-native-host

stage=$(mktemp -d "$out/.dlm-package.XXXXXX")
trap 'rm -rf "$stage"' EXIT
volume="$stage/volume"
app="$volume/DLM.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "$target/$triple/release/dlm" "$target/$triple/release/dlm-gui" \
    "$target/$triple/release/dlm-native-host" "$app/Contents/MacOS"
ditto "$root/browser/extension" "$app/Contents/Resources/extension"
install -m 755 "$root/browser/native-host/install-macos.sh" "$app/Contents/Resources/install-browser-host.sh"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>com.dlm.download-manager</string>
    <key>CFBundleName</key><string>DLM</string>
    <key>CFBundleDisplayName</key><string>Download Manager</string>
    <key>CFBundleExecutable</key><string>dlm-gui</string>
    <key>CFBundleIconFile</key><string>DLM</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist"

iconset="$stage/DLM.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
    sips -s format png -z "$size" "$size" "$root/assets/icon/source/dlm-icon.webp" \
        --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -s format png -z "$double" "$double" "$root/assets/icon/source/dlm-icon.webp" \
        --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/DLM.icns"
identity=${DLM_MACOS_SIGN_IDENTITY:--}
sign_args=(--force --sign "$identity")
if [[ "$identity" != "-" ]]; then
    sign_args+=(--options runtime --timestamp)
fi
codesign "${sign_args[@]}" "$app/Contents/MacOS/dlm"
codesign "${sign_args[@]}" "$app/Contents/MacOS/dlm-native-host"
codesign "${sign_args[@]}" "$app"
codesign --verify --deep --strict "$app"

ln -s /Applications "$volume/Applications"
hdiutil create -quiet -srcfolder "$volume" -volname "DLM $version" \
    -fs HFS+ -format UDZO "$stage/install.dmg"
if [[ "$identity" != "-" ]]; then
    codesign --force --sign "$identity" --timestamp "$stage/install.dmg"
    codesign --verify "$stage/install.dmg"
fi
hdiutil verify -quiet "$stage/install.dmg"
ln "$stage/install.dmg" "$image"
printf '%s\n' "$image"
