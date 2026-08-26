#!/bin/bash
# Builds every shipping LunaLux binary --release, ad-hoc signs it, and
# bundles the set with the BPF setup script, install/uninstall scripts and
# a README into dist/lunalux-<version>-macos-arm64.tar.gz.
#
#   bash scripts/release.sh
#
# Apple Silicon only (M4-12: "the binaries are essentially drop-in portable
# across Apple Silicon Macs" — this task is bundling and permissions, not
# porting). Needs the Xcode command line tools (codesign, otool) as well as
# the Rust toolchain.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1

if [ "$(uname -m)" != "arm64" ]; then
    echo "error: release.sh builds arm64 binaries and must run on Apple Silicon" >&2
    exit 1
fi

# --- version stamp -----------------------------------------------------------
VERSION=$(git describe --tags --always --dirty 2>/dev/null || echo "0.0.0")
PKG_NAME="lunalux-${VERSION}-macos-arm64"

# --- deployment target --------------------------------------------------------
# Floor picked at 11.0 (Big Sur) because there is no Apple Silicon Mac older
# than that — arm64 macOS did not exist before it — so this costs nothing on
# the ARM-first target this project builds for while letting a binary built
# on whatever (newer) macOS this machine runs still load on an older Apple
# Silicon Mac. Intel Macs are out of scope (see the tarball's README).
export MACOSX_DEPLOYMENT_TARGET="11.0"

# Cargo package name -> (built binary name, name shipped in the tarball).
# viewer-dev's crate and binary names differ (see
# tools/lunalux-viewer-dev/Cargo.toml's explicit [[bin]]); everything else
# ships under its own package name already.
PACKAGES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-bench)
BUILT_NAMES=(lunalux-probe lunalux-pattern viewer-dev lunalux-bench)
SHIP_NAMES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-bench)

echo "==> Building release binaries (MACOSX_DEPLOYMENT_TARGET=$MACOSX_DEPLOYMENT_TARGET)"
cargo_pkg_flags=()
for pkg in "${PACKAGES[@]}"; do
    cargo_pkg_flags+=(-p "$pkg")
done
cargo build --release "${cargo_pkg_flags[@]}"

STAGE="dist/${PKG_NAME}"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin"

echo "==> Ad-hoc signing and staging binaries"
for i in "${!BUILT_NAMES[@]}"; do
    src="target/release/${BUILT_NAMES[$i]}"
    dst="$STAGE/bin/${SHIP_NAMES[$i]}"
    if [ ! -x "$src" ]; then
        echo "error: missing build output $src" >&2
        exit 1
    fi
    cp "$src" "$dst"
    codesign -s - --force --timestamp=none "$dst"
done

echo "==> Verifying the deployment target landed in each binary"
for name in "${SHIP_NAMES[@]}"; do
    minos=$(otool -l "$STAGE/bin/$name" | awk '/minos/ { print $2; exit }')
    if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
        echo "error: $name reports minos=$minos, expected $MACOSX_DEPLOYMENT_TARGET" >&2
        exit 1
    fi
    echo "  $name: minos $minos OK"
done

# --- app bundles (R-02) -------------------------------------------------------
# `lunalux-bench-app` is already built above: it is a second `[[bin]]` of
# the `lunalux-bench` package (see tools/lunalux-bench/Cargo.toml), so
# `cargo build --release -p lunalux-bench` above produced it along with
# the CLI. The viewer's bundle wraps the exact same `viewer-dev` binary
# already staged as `lunalux-viewer-dev` above — a bundle around it, per
# the brief, not a fork of it.
echo "==> Building macOS app bundles"

build_app_bundle() {
    local built_bin="$1" ship_exe="$2" product_name="$3" bundle_id="$4" agent="$5"
    local app_dir="$STAGE/${product_name}.app"
    local contents="$app_dir/Contents"
    mkdir -p "$contents/MacOS" "$contents/Resources"

    local src="target/release/${built_bin}"
    if [ ! -x "$src" ]; then
        echo "error: missing build output $src" >&2
        exit 1
    fi
    cp "$src" "$contents/MacOS/${ship_exe}"

    cat >"$contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>${product_name}</string>
    <key>CFBundleDisplayName</key>
    <string>${product_name}</string>
    <key>CFBundleIdentifier</key>
    <string>${bundle_id}</string>
    <key>CFBundleExecutable</key>
    <string>${ship_exe}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MACOSX_DEPLOYMENT_TARGET}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSUIElement</key>
    <${agent}/>
</dict>
</plist>
PLIST

    # Ad-hoc sign the executable, then the assembled bundle as a whole —
    # the same technique, extended: Gatekeeper checks a bundle's signature
    # at the .app level, not just the binary inside it.
    codesign -s - --force --timestamp=none "$contents/MacOS/${ship_exe}"
    codesign -s - --force --timestamp=none "$app_dir"

    local minos
    minos=$(otool -l "$contents/MacOS/${ship_exe}" | awk '/minos/ { print $2; exit }')
    if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
        echo "error: ${product_name}.app reports minos=$minos, expected $MACOSX_DEPLOYMENT_TARGET" >&2
        exit 1
    fi
    echo "  ${product_name}.app: minos $minos OK"
}

# LSUIElement=true for the Bench: it is a menu-bar-only agent with no Dock
# icon or window of its own (app_macos.rs sets the same policy at
# runtime; declaring it here too means Finder never shows a flash of a
# Dock icon before that call runs). The viewer is a normal windowed app.
build_app_bundle "lunalux-bench-app" "lunalux-bench-app" "LunaLux Bench" "org.lunalux.bench" "true"
build_app_bundle "viewer-dev" "lunalux-viewer-dev" "LunaLux Viewer" "org.lunalux.viewer" "false"

# So LunaLux Bench.app can point at a real, runnable path when it explains
# the packet-capture permission an operator who only dragged the .app (and
# never ran install.sh) will not have granted yet (R-02's first-run
# requirement). Re-signed after: codesign seals a bundle's Resources at
# sign time, so adding a file afterwards without re-signing leaves the
# bundle's own signature invalid ("a sealed resource is missing or
# invalid" — caught by actually running `codesign -v` on the result).
cp scripts/setup-macos-bpf-capture.sh "$STAGE/LunaLux Bench.app/Contents/Resources/"
codesign -s - --force --timestamp=none "$STAGE/LunaLux Bench.app"

echo "==> Assembling the tarball"
cp scripts/setup-macos-bpf-capture.sh "$STAGE/"
cp scripts/install.sh "$STAGE/"
cp scripts/uninstall.sh "$STAGE/"
cp scripts/release-readme.md "$STAGE/README.md"
chmod +x "$STAGE"/*.sh
printf '%s\n' "$VERSION" > "$STAGE/VERSION"
printf '%s\n' "$MACOSX_DEPLOYMENT_TARGET" > "$STAGE/MACOSX_DEPLOYMENT_TARGET"

TARBALL="dist/${PKG_NAME}.tar.gz"
tar -C dist -czf "$TARBALL" "${PKG_NAME}"
rm -rf "$STAGE"

echo "==> Built $TARBALL"
shasum -a 256 "$TARBALL"
