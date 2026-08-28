#!/bin/bash
# Builds every shipping LunaLux binary --release, ad-hoc signs it, and
# bundles the set with the BPF setup script, install/uninstall scripts and
# a README into dist/lunalux-<version>-macos-arm64.tar.gz.
#
#   bash scripts/release.sh
#
# This is the *developer* artifact (extract, run install.sh — see
# scripts/release-readme.md). What an operator downloads and double-clicks
# is scripts/package.sh's .pkg (R-05); this script shares its build/sign
# step with that one via scripts/lib-build.sh so the two never drift.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
source scripts/lib-build.sh

PKG_NAME="lunalux-${VERSION}-macos-arm64"
STAGE="dist/${PKG_NAME}"

lunalux_build_stage "$STAGE"
lunalux_assemble_tarball "$STAGE" "dist/${PKG_NAME}.tar.gz"
