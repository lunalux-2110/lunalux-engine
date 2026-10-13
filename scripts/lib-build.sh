# Shared by scripts/release.sh (tarball) and scripts/package.sh (.pkg):
# builds every shipping LunaLux binary --release, signs it (R-45), and
# assembles the .app bundles into a staging directory. Sourced, not run
# directly — the caller does `source scripts/lib-build.sh`, gets back
# $VERSION, $BUNDLE_VERSION and $MACOSX_DEPLOYMENT_TARGET, then calls
# lunalux_build_stage and (for a tarball) lunalux_assemble_tarball.
#
# Apple Silicon only (M4-12: "the binaries are essentially drop-in
# portable across Apple Silicon Macs" — this is bundling and permissions,
# not porting). Needs the Xcode command line tools (codesign, otool,
# and, for package.sh, pkgbuild/productbuild) as well as the Rust
# toolchain.
if [ "$(uname -m)" != "arm64" ]; then
    echo "error: this must run on Apple Silicon (arm64)" >&2
    exit 1
fi

# --- version stamp -----------------------------------------------------------
# Two of them, because they answer to different rules.
#
# VERSION is for humans and filenames: the full `git describe`, minus the
# tag's leading `v` so artifacts read `LunaLux-0.1.1.pkg` rather than
# `LunaLux-v0.1.1.pkg`. On an untagged commit it carries the distance and
# hash, which is exactly what you want on a dev build.
#
# BUNDLE_VERSION is for Info.plist and pkgbuild, which do *not* accept that.
# `CFBundleShortVersionString` and `CFBundleVersion` must be one to three
# period-separated integers; a value like `v0.1.0-3-gff2f898` (what this
# used to produce) is malformed. It shows as garbage in Get Info, defeats
# version comparison, feeds `pkgbuild --version` where it drives upgrade
# detection, and is the sort of thing notarisation refuses.
VERSION_RAW=$(git describe --tags --always --dirty 2>/dev/null || echo "0.0.0")
VERSION="${VERSION_RAW#v}"
BUNDLE_VERSION=$(printf '%s' "$VERSION" | grep -oE '^[0-9]+(\.[0-9]+){0,2}' || true)
# No tag to read a number from (a bare hash, or a repo with no tags yet).
[ -n "$BUNDLE_VERSION" ] || BUNDLE_VERSION="0.0.0"

# --- deployment target --------------------------------------------------------
# Floor picked at 11.0 (Big Sur) because there is no Apple Silicon Mac older
# than that — arm64 macOS did not exist before it — so this costs nothing on
# the ARM-first target this project builds for while letting a binary built
# on whatever (newer) macOS this machine runs still load on an older Apple
# Silicon Mac. Intel Macs are out of scope.
export MACOSX_DEPLOYMENT_TARGET="11.0"

# --- signing identity (R-45) --------------------------------------------------
# Every build used to be signed ad hoc, whose designated requirement is the
# build's own hash: to macOS each install was a new app, so the Local
# Network prompt (and any folder prompt) came back after every fleet
# install. Signed with this Mac's "LunaLux Dev" certificate
# (scripts/make-signing-identity.sh, made once), every build's requirement
# is `identifier <id> and certificate leaf = H"<cert>"`, and macOS keeps an
# answer from one build to the next. No identity: ad hoc, as before, and
# said so.
#
# Chosen by the certificate's hash rather than its name, so a keychain
# holding two certificates of the same name signs rather than refusing
# as ambiguous.
LUNALUX_SIGNING_IDENTITY="${LUNALUX_SIGNING_IDENTITY:-LunaLux Dev}"
LUNALUX_SIGN_AS=$(security find-identity -p codesigning 2>/dev/null \
    | awk -v name="\"$LUNALUX_SIGNING_IDENTITY\"" '$0 ~ name { print $2; exit }')
if [ -n "$LUNALUX_SIGN_AS" ]; then
    echo "==> Signing as \"$LUNALUX_SIGNING_IDENTITY\" ($LUNALUX_SIGN_AS)"
else
    LUNALUX_SIGN_AS="-"
    echo "note: no \"$LUNALUX_SIGNING_IDENTITY\" code-signing identity in the keychain, so this" >&2
    echo "      build is signed ad hoc: macOS will treat it as a new app and ask for the" >&2
    echo "      local network (and any folder) again on every machine it is installed on." >&2
    echo "      Once, on this Mac: bash scripts/make-signing-identity.sh" >&2
fi

# lunalux_sign <path>... — the one signing command every build step uses.
lunalux_sign() {
    local path
    for path in "$@"; do
        codesign -s "$LUNALUX_SIGN_AS" --force --timestamp=none "$path"
    done
}

# Cargo package name -> (built binary name, name shipped to operators).
# viewer-dev's crate and binary names differ (see
# tools/lunalux-viewer-dev/Cargo.toml's explicit [[bin]]); everything else
# ships under its own package name already.
# R-41: the engine's binary is `lunalux` (its package keeps its old name,
# `lunalux-bench`, which no operator sees).
LUNALUX_PACKAGES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-multiview lunalux-bench)
LUNALUX_BUILT_NAMES=(lunalux-probe lunalux-pattern viewer-dev lunalux-multiview lunalux)
LUNALUX_SHIP_NAMES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-multiview lunalux)

# Names a release before this one shipped, kept for one release as scripts
# that say what they are called now and run it (R-41). Not binaries: no
# minos to check and nothing to sign.
LUNALUX_ALIASES=(lunalux-bench)

# lunalux_build_stage <stage-dir>
#
# Builds every shipping binary --release, signs it, and populates
# <stage-dir>/bin/* (the CLI binaries) and <stage-dir>/*.app (LunaLux, its
# Settings, and the Viewer, Multiview and Sender bundles). Overwrites <stage-dir> if it already exists.
lunalux_build_stage() {
    local STAGE="$1"

    echo "==> Building release binaries (MACOSX_DEPLOYMENT_TARGET=$MACOSX_DEPLOYMENT_TARGET)"
    local cargo_pkg_flags=() pkg
    for pkg in "${LUNALUX_PACKAGES[@]}"; do
        cargo_pkg_flags+=(-p "$pkg")
    done
    cargo build --release "${cargo_pkg_flags[@]}"

    rm -rf "$STAGE"
    mkdir -p "$STAGE/bin"

    echo "==> Signing and staging binaries"
    local i src dst
    for i in "${!LUNALUX_BUILT_NAMES[@]}"; do
        src="target/release/${LUNALUX_BUILT_NAMES[$i]}"
        dst="$STAGE/bin/${LUNALUX_SHIP_NAMES[$i]}"
        if [ ! -x "$src" ]; then
            echo "error: missing build output $src" >&2
            exit 1
        fi
        cp "$src" "$dst"
        lunalux_sign "$dst"
    done
    for name in "${LUNALUX_ALIASES[@]}"; do
        cp "scripts/assets/aliases/$name" "$STAGE/bin/$name"
        chmod +x "$STAGE/bin/$name"
    done

    echo "==> Verifying the deployment target landed in each binary"
    local name minos
    for name in "${LUNALUX_SHIP_NAMES[@]}"; do
        minos=$(otool -l "$STAGE/bin/$name" | awk '/minos/ { print $2; exit }')
        if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
            echo "error: $name reports minos=$minos, expected $MACOSX_DEPLOYMENT_TARGET" >&2
            exit 1
        fi
        echo "  $name: minos $minos OK"
    done

    # --- app bundles (R-02) ---------------------------------------------------
    # `lunalux-app` is already built above: it is a second `[[bin]]` of the
    # `lunalux-bench` package (see tools/lunalux-bench/Cargo.toml), so
    # `cargo build --release -p lunalux-bench` above produced it along with
    # the CLI. It ships as `LunaLux.app/Contents/MacOS/lunalux`, so the
    # process is `lunalux` (R-41). The viewer's bundle wraps the exact same `viewer-dev` binary
    # already staged as `lunalux-viewer-dev` above — a bundle around it, per
    # the brief, not a fork of it.
    echo "==> Building macOS app bundles"

    # R-43: the engine is an agent again (LSUIElement=true) — the menu-bar
    # item "LunaLux" (app_macos.rs sets the same policy at runtime) — and
    # LunaLux Settings is the Dock app: its page in a window of its own,
    # with the TV icon. LX-07 had made the engine itself the Dock app, whose
    # click opened another browser tab. R-41: the engine is LunaLux.app,
    # `org.lunalux.engine` (it was LunaLux Bench.app, `org.lunalux.bench`).
    _lunalux_build_app_bundle "$STAGE" "lunalux-app" "lunalux" "LunaLux" "org.lunalux.engine" "true" "scripts/assets/icons/settings.png"
    _lunalux_build_app_bundle "$STAGE" "lunalux-settings-app" "lunalux-settings-app" "LunaLux Settings" "org.lunalux.settings" "false" "scripts/assets/icons/settings.png"
    # R-41 (ADR 0033): the pattern generator as an app of its own — the
    # Settings window's executable in its own bundle, which opens the page
    # on the Test Pattern Sender. The icon is a placeholder (colour bars,
    # scripts/assets/icons/make-bars-art.swift) until the owner's arrives.
    _lunalux_build_app_bundle "$STAGE" "lunalux-settings-app" "lunalux-settings-app" "LunaLux Sender" "org.lunalux.sender" "false" "scripts/assets/icons/sender.png"
    _lunalux_build_app_bundle "$STAGE" "viewer-dev" "lunalux-viewer-dev" "LunaLux Viewer" "org.lunalux.viewer" "false" "scripts/assets/icons/viewer.png"
    # MV-10: the multiviewer is an app too — a Dock icon, a window, no
    # terminal — around the same `lunalux-multiview` binary the tarball's
    # bin/ carries. Opened with no arguments it opens the next saved wall
    # as it was left. The bundle id is the window's Linux app id as well
    # (lunalux_view::app::MULTIVIEW_APP_ID).
    _lunalux_build_app_bundle "$STAGE" "lunalux-multiview" "lunalux-multiview" "LunaLux Multiview" "org.lunalux.multiview" "false" "scripts/assets/icons/multiview.png"

    # So LunaLux.app can point at a real, runnable path when it explains
    # the packet-capture permission an operator who only dragged the .app
    # (and never ran install.sh) will not have granted yet (R-02's first-run
    # requirement). Re-signed after: codesign seals a bundle's Resources at
    # sign time, so adding a file afterwards without re-signing leaves the
    # bundle's own signature invalid.
    cp scripts/setup-macos-bpf-capture.sh "$STAGE/LunaLux.app/Contents/Resources/"
    lunalux_sign "$STAGE/LunaLux.app"

    # R-41 (bench day 3.5: "allow LunaLux Viewer to find devices on local
    # networks" again): every bundle is signed by the step above. Say so,
    # by name, so a build that slipped back to ad hoc is seen at build time
    # rather than as a prompt at the bench.
    local app
    for app in "$STAGE"/*.app; do
        if codesign -dv "$app" 2>&1 | grep -q '^Signature=adhoc'; then
            echo "  $(basename "$app"): signed ad hoc"
        else
            echo "  $(basename "$app"): signed as \"$LUNALUX_SIGNING_IDENTITY\""
        fi
    done
}

# lunalux_build_icns <master-1024px.png> <out.icns>
#
# Builds a .icns from a single 1024x1024 source PNG using sips (to render
# every size Apple's iconset wants) and iconutil (to compile them). This
# is the whole "drop in a file" story for replacing a placeholder icon
# later: overwrite the PNG under scripts/assets/icons/, nothing else
# changes.
lunalux_build_icns() {
    local master="$1" out_icns="$2"
    local iconset
    iconset="$(mktemp -d)/AppIcon.iconset"
    mkdir -p "$iconset"

    local size name
    for size in 16 32 128 256 512; do
        name="icon_${size}x${size}.png"
        sips -z "$size" "$size" "$master" --out "$iconset/$name" >/dev/null
        name="icon_${size}x${size}@2x.png"
        sips -z "$((size * 2))" "$((size * 2))" "$master" --out "$iconset/$name" >/dev/null
    done

    iconutil -c icns "$iconset" -o "$out_icns"
    rm -rf "$(dirname "$iconset")"
}

_lunalux_build_app_bundle() {
    local STAGE="$1" built_bin="$2" ship_exe="$3" product_name="$4" bundle_id="$5" agent="$6" icon_png="$7"
    local app_dir="$STAGE/${product_name}.app"
    local contents="$app_dir/Contents"
    mkdir -p "$contents/MacOS" "$contents/Resources"

    local src="target/release/${built_bin}"
    if [ ! -x "$src" ]; then
        echo "error: missing build output $src" >&2
        exit 1
    fi
    cp "$src" "$contents/MacOS/${ship_exe}"

    local icon_key=""
    if [ -n "$icon_png" ]; then
        lunalux_build_icns "$icon_png" "$contents/Resources/AppIcon.icns"
        icon_key="    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
"
    fi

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
    <string>${BUNDLE_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUNDLE_VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MACOSX_DEPLOYMENT_TARGET}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSUIElement</key>
    <${agent}/>
${icon_key}</dict>
</plist>
PLIST

    # Sign the executable, then the assembled bundle as a whole —
    # Gatekeeper and the privacy prompts judge a bundle's signature at the
    # .app level, not just the binary inside it.
    lunalux_sign "$contents/MacOS/${ship_exe}" "$app_dir"

    local minos
    minos=$(otool -l "$contents/MacOS/${ship_exe}" | awk '/minos/ { print $2; exit }')
    if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
        echo "error: ${product_name}.app reports minos=$minos, expected $MACOSX_DEPLOYMENT_TARGET" >&2
        exit 1
    fi
    echo "  ${product_name}.app: minos $minos OK"
}

# lunalux_assemble_tarball <stage-dir> <tarball-path>
#
# Adds the developer-facing files (setup script, install/uninstall
# scripts, README, version stamps) to an already-built <stage-dir>, tars
# it to <tarball-path>, and removes <stage-dir>. Call this last — it
# consumes the staging directory.
lunalux_assemble_tarball() {
    local STAGE="$1" TARBALL="$2"

    echo "==> Assembling the tarball"
    cp scripts/setup-macos-bpf-capture.sh "$STAGE/"
    cp scripts/install.sh "$STAGE/"
    cp scripts/uninstall.sh "$STAGE/"
    cp scripts/release-readme.md "$STAGE/README.md"
    chmod +x "$STAGE"/*.sh
    printf '%s\n' "$VERSION" >"$STAGE/VERSION"
    printf '%s\n' "$MACOSX_DEPLOYMENT_TARGET" >"$STAGE/MACOSX_DEPLOYMENT_TARGET"

    tar -C "$(dirname "$STAGE")" -czf "$TARBALL" "$(basename "$STAGE")"
    rm -rf "$STAGE"

    echo "==> Built $TARBALL"
    shasum -a 256 "$TARBALL"
}
