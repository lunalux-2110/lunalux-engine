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
