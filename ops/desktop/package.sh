#!/usr/bin/env bash
# Package already-built native binaries. No installation or login changes.
set -euo pipefail
cd "$(dirname "$0")/../.."
root="$(pwd)"
assets="$root/ops/desktop"
out="$root/desktop/target/dist"
desktop=${1:-"$root/desktop/target/release/ballast-desktop"}
engine=${2:-"$root/engine/target/release/ballast-engine"}
version=$(awk -F'"' '/^version = / {print $2;exit}' desktop/Cargo.toml)
mkdir -p "$out"
stage=$(mktemp -d "$out/.build.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT

copy_pair() {
    mkdir -p "$1"
    install -m755 "$desktop" "$1/ballast-desktop"
    install -m755 "$engine" "$1/ballast-engine"
}

macos() {
    local app="$stage/Ballast.app" iconset="$stage/Ballast.iconset" size arch
    arch=$(uname -m)
    copy_pair "$app/Contents/MacOS"
    mkdir -p "$app/Contents/Resources" "$iconset"
    cp "$root"/desktop/assets/*-OFL.txt "$app/Contents/Resources/"
    for size in 16 32 128 256 512; do
        sips -z "$size" "$size" "$assets/ballast.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
        sips -z $((size * 2)) $((size * 2)) "$assets/ballast.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$iconset" -o "$app/Contents/Resources/Ballast.icns"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Ballast</string>
  <key>CFBundleExecutable</key><string>ballast-desktop</string>
  <key>CFBundleIdentifier</key><string>dev.ballast.desktop</string>
  <key>CFBundleIconFile</key><string>Ballast.icns</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
    plutil -lint "$app/Contents/Info.plist"
    for binary in "$app/Contents/MacOS/"*; do
        lipo "$binary" -verify_arch "$arch"
    done
    # Intel linkers can leave helpers unsigned. Seal nested code before the main app.
    codesign --force --sign - "$app/Contents/MacOS/ballast-engine"
    codesign --force --sign - "$app"
    codesign --verify --strict --deep "$app"
    local archive="Ballast-$version-macos-$arch.zip"
    ditto -c -k --keepParent "$app" "$out/$archive"
    (cd "$out" && shasum -a 256 "$archive" > "$archive.sha256")
}

linux() {
    local app="$stage/Ballast.AppDir" deb="$stage/deb"
    local image="Ballast-$version-linux-x86_64.AppImage" pkg="ballast-desktop_${version}_amd64.deb"
    local icons=usr/share/icons/hicolor/scalable/apps apps=usr/share/applications
    [[ $(uname -m) == x86_64 ]] || { echo "Linux packaging requires x86_64" >&2; exit 1; }
    copy_pair "$app/usr/lib/ballast"
    mkdir -p "$app/$icons" "$app/$apps" "$app/usr/bin" "$app/usr/share/doc/ballast-desktop"
    cp "$root"/desktop/assets/*-OFL.txt "$app/usr/share/doc/ballast-desktop/"
    cp "$assets/ballast.svg" "$app/$icons/"
    cp "$assets/dev.ballast.Desktop.desktop" "$app/$apps/"
    desktop-file-validate "$app/$apps/dev.ballast.Desktop.desktop"
    ln -s ../lib/ballast/ballast-desktop "$app/usr/bin/ballast-desktop"
    mkdir -p "$deb/DEBIAN"
    cp -a "$app/usr" "$deb/"
    cat > "$deb/DEBIAN/control" <<CONTROL
Package: ballast-desktop
Version: $version
Architecture: amd64
Maintainer: Ballast contributors
Depends: libc6 (>= 2.39), libgtk-3-0t64 | libgtk-3-0, libdbus-1-3, libvulkan1, libxkbcommon0, libxkbcommon-x11-0, libegl1, libayatana-appindicator3-1 | libappindicator3-1
Recommends: mesa-vulkan-drivers | vulkan-icd
Description: Ballast paper trading desktop and local engine
CONTROL
    dpkg-deb --root-owner-group --build "$deb" "$out/$pkg"
    dpkg-deb --info "$out/$pkg"
    ln -s usr/lib/ballast/ballast-desktop "$app/AppRun"
    ln -s "$icons/ballast.svg" "$app/ballast.svg"
    ln -s "$apps/dev.ballast.Desktop.desktop" "$app/dev.ballast.Desktop.desktop"
    cp "$assets/ballast.png" "$app/.DirIcon"
    # A type-2 AppImage is the executable runtime followed by a SquashFS payload.
    curl -fLsS --retry 3 -o "$stage/runtime" \
        https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
    echo "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d  $stage/runtime" | sha256sum -c -
    mksquashfs "$app" "$stage/data" -noappend -all-root -comp zstd -no-progress
    cat "$stage/runtime" "$stage/data" > "$out/$image"
    chmod 755 "$out/$image"
    (cd "$stage" && "$out/$image" --appimage-extract >/dev/null)
    test -x "$stage/squashfs-root/AppRun"
    cmp "$engine" "$stage/squashfs-root/usr/lib/ballast/ballast-engine"
    (cd "$out" && sha256sum "$image" "$pkg" > SHA256SUMS)
}

case "$(uname -s)" in
    Darwin) macos ;;
    Linux) linux ;;
    *) echo 'Use package.ps1 on Windows' >&2; exit 1 ;;
esac
