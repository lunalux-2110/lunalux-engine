#!/bin/bash
# Builds dist/lunalux_<version>_<arch>.deb: the Ubuntu operator release
# (LX-06, ADR 0031). One file an operator installs by double-click or
# `sudo apt install ./lunalux_*.deb`, after which LunaLux runs the way it
# does on a Mac — its postinst does the Linux gotchas for them.
#
#   bash scripts/build-deb.sh            # on Linux: build here
#   bash scripts/build-deb.sh [host]     # on a Mac: build on host (default
#                                        # the Linux box), copy the .deb back
#
# What is in it (scripts/deb/README.md has the why of each):
#   /usr/bin/                 lunalux (the engine), lunalux-viewer-dev,
#                             lunalux-multiview, lunalux-probe,
#                             lunalux-pattern, lunalux-settings-open,
#                             lunalux-settings-window; lunalux-bench
#                             (0.3's name for lunalux, for one release)
#   /usr/lib/systemd/user/    lunalux.service (the login item; alias
#                             lunalux-bench.service for one release)
#   /usr/lib/systemd/system/  lunalux-headless@.service (MV-14: at boot, no
#                             desktop; off until `lunalux-headless on`)
#   /usr/lib/udev/rules.d/    70-lunalux-ptp.rules
#   /usr/lib/sysctl.d/        60-lunalux.conf (LX-13: the receive-buffer ceiling)
#   /usr/bin/lunalux-receive-cpus and /usr/lib/systemd/system/
#                             lunalux-receive-cpus.service (LX-16: the
#                             media NIC's receive interrupts on CPUs of
#                             their own, LunaLux's receivers on the rest)
#   /usr/share/applications/  Settings, Viewer, Multiview, Sender launchers
#   /usr/share/icons/hicolor/ the Mac's icons
#
# The operator set, not the dev tooling: ptpwatch and timelab stay in a
# source build (`linux-dev-update.sh`), as they stay out of the Mac .pkg.
#
# Reproducible: the version and every timestamp come from the commit
# (SOURCE_DATE_EPOCH), files are sorted and owned by root, and xz runs on
# one thread. Two builds of one commit, from the same checkout location
# with the same toolchain, give byte-identical packages. The binaries
# themselves carry the build path in panic messages, so a checkout in
# another directory gives different bytes that behave the same.
#
# Release hosting: the .deb is a release artifact beside the Mac .pkg
# (ADR 0031) — attach it to the GitHub release. An apt repository for
# one-command updates is a later option, not built here.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
# Files in the package are what they are staged as. A box whose umask is
# 002 (Ubuntu's default for a user with their own group) would otherwise
# ship group-writable directories under /usr.
umask 022

# --- version -----------------------------------------------------------------
# From `git describe`, reshaped for dpkg. A Debian version may not contain
# a hyphen unless it has a revision, and must sort the way releases do:
#   v0.3.0                 -> 0.3.0
#   v0.3.0-102-ga74d32c    -> 0.3.0+102.ga74d32c   (sorts after 0.3.0,
#                                                   before 0.3.1)
#   ...-dirty              -> ...+dirty / ...ga74d32c.dirty
#   a bare hash (no tags)  -> 0.0.0+ga74d32c
# Passed in by the Mac side when building remotely, because the remote
# tree is an rsync copy with no .git.
debian_version() {
    local raw="${1#v}" dirty=""
    case "$raw" in *-dirty) dirty=1; raw="${raw%-dirty}" ;; esac
    if [[ "$raw" =~ ^([0-9][0-9.]*)-([0-9]+)-g([0-9a-f]+)$ ]]; then
        raw="${BASH_REMATCH[1]}+${BASH_REMATCH[2]}.g${BASH_REMATCH[3]}"
        [ -z "$dirty" ] || raw="$raw.dirty"
    elif [[ "$raw" =~ ^[0-9][0-9.]*$ ]]; then
        [ -z "$dirty" ] || raw="$raw+dirty"
    else
        raw="0.0.0+g$raw"
        [ -z "$dirty" ] || raw="$raw.dirty"
    fi
    printf '%s\n' "$raw"
}

if [ -z "${LUNALUX_DEB_VERSION:-}" ]; then
    LUNALUX_DEB_VERSION=$(debian_version "$(git describe --tags --always --dirty 2>/dev/null || echo 0.0.0)")
fi
if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct 2>/dev/null || date +%s)
fi
export SOURCE_DATE_EPOCH

# --- on a Mac: build on the Linux box ----------------------------------------
# The same sync as linux-gate.sh, into the same remote directory, so the
# release build reuses that worktree's warm target/.
if [ "$(uname -s)" = Darwin ]; then
    if [ -z "${1:-}" ]; then
        source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
    fi
    HOST="${1:-${LUNALUX_LINUX}}"
    NAME="$(basename "$PWD")"
    # The marker keeps linux-gate.sh's prune off a copy in use (LX-08).
    REMOTE="lunalux/gate/$NAME"
    ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" "mkdir -p ~/$REMOTE && touch ~/$REMOTE/.gate-used" || {
        echo "build-deb: cannot ssh $HOST" >&2
        exit 1
    }
    echo "==> syncing $NAME -> $HOST:$REMOTE"
    rsync -a --delete --exclude '.git' --exclude 'target' --exclude 'spikes' \
        --exclude 'dist' --exclude '.gate-used' ./ "$HOST:$REMOTE/"
    echo "==> building lunalux $LUNALUX_DEB_VERSION on $HOST"
    ssh -o BatchMode=yes "$HOST" "bash -lc 'cd ~/$REMOTE && \
        CARGO_TARGET_DIR=\$HOME/$REMOTE/target \
        LUNALUX_DEB_VERSION=$LUNALUX_DEB_VERSION \
        SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH \
        bash scripts/build-deb.sh'"
    mkdir -p dist
    scp -q "$HOST:$REMOTE/dist/lunalux_${LUNALUX_DEB_VERSION}_*.deb" dist/
    ls -l dist/lunalux_"${LUNALUX_DEB_VERSION}"_*.deb
    exit 0
fi

# --- on Linux ----------------------------------------------------------------
export PATH="$HOME/.cargo/bin:$PATH"
for tool in cargo dpkg-deb dpkg-shlibdeps strip strings; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "build-deb: $tool is not on PATH" >&2
        echo "  (dpkg-dev provides dpkg-shlibdeps; binutils provides strip and strings)" >&2
        exit 1
    }
done

VERSION="$LUNALUX_DEB_VERSION"
ARCH=$(dpkg --print-architecture)
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
ROOT="dist/deb/lunalux_${VERSION}_${ARCH}"
OUT="dist/lunalux_${VERSION}_${ARCH}.deb"

# cargo's binary name -> the name it ships under. The viewer ships as
# lunalux-viewer-dev on every platform: it is the Mac bundle's executable,
# the name the engine looks for beside itself, and what the .desktop file
# runs. R-41: the engine is `lunalux`.
BUILT=(lunalux viewer-dev lunalux-multiview lunalux-probe lunalux-pattern)
SHIPPED=(lunalux lunalux-viewer-dev lunalux-multiview lunalux-probe lunalux-pattern)

echo "==> building release binaries"
cargo build --release "${BUILT[@]/#/--bin=}"

echo "==> staging $ROOT"
rm -rf "$ROOT"
mkdir -p "$ROOT/DEBIAN" "$ROOT/usr/bin" "$ROOT/usr/lib/systemd/user" "$ROOT/usr/lib/systemd/system" \
    "$ROOT/usr/lib/udev/rules.d" "$ROOT/usr/lib/sysctl.d" "$ROOT/usr/share/applications" \
    "$ROOT/usr/share/doc/lunalux"

for i in "${!BUILT[@]}"; do
    src="$TARGET_DIR/release/${BUILT[$i]}"
    [ -x "$src" ] || { echo "build-deb: built, but $src is missing" >&2; exit 1; }
    install -m 0755 "$src" "$ROOT/usr/bin/${SHIPPED[$i]}"
    strip --strip-unneeded "$ROOT/usr/bin/${SHIPPED[$i]}"
done
install -m 0755 scripts/assets/linux/lunalux-settings-open "$ROOT/usr/bin/"
# R-41: 0.3's name for the engine, for one release: says so, runs lunalux.
install -m 0755 scripts/assets/aliases/lunalux-bench "$ROOT/usr/bin/"
# R-43: LunaLux Settings' window (GTK 4 + WebKitGTK, through PyGObject).
install -m 0755 scripts/assets/linux/lunalux-settings-window "$ROOT/usr/bin/"
install -m 0644 scripts/deb/lunalux.service "$ROOT/usr/lib/systemd/user/"
# MV-14: a headless machine's engine. The helper is where the unit is
# written down, so the package ships what it prints for /usr/bin.
install -m 0755 scripts/assets/linux/lunalux-headless "$ROOT/usr/bin/"
scripts/assets/linux/lunalux-headless unit /usr/bin/lunalux \
    >"$ROOT/usr/lib/systemd/system/lunalux-headless@.service"
chmod 0644 "$ROOT/usr/lib/systemd/system/lunalux-headless@.service"
install -m 0644 scripts/deb/70-lunalux-ptp.rules "$ROOT/usr/lib/udev/rules.d/"
install -m 0644 scripts/deb/60-lunalux.conf "$ROOT/usr/lib/sysctl.d/"
# LX-16: the media network's receive interrupts on CPUs of their own, at
# install and at every boot. The helper prints its own unit, as
# lunalux-headless does.
install -m 0755 scripts/deb/lunalux-receive-cpus "$ROOT/usr/bin/"
scripts/deb/lunalux-receive-cpus unit /usr/bin/lunalux-receive-cpus \
    >"$ROOT/usr/lib/systemd/system/lunalux-receive-cpus.service"
chmod 0644 "$ROOT/usr/lib/systemd/system/lunalux-receive-cpus.service"

# The launchers: LX-05's, and Settings' and Sender's (shared with
# linux-dev-update.sh since LX-07, so a source build has them in the app
# grid too). Exec is
# made absolute, as linux-dev-update.sh does for its
# copies: a bare name resolves through the session's PATH, and on a box
# that also has a source build ~/.local/bin comes first — the packaged
# launcher would start the dev binary. Nothing else in them changes; the
# names the tests pin (file name, Icon, StartupWMClass) are untouched.
for entry in scripts/assets/linux/*.desktop; do
    sed -E 's|^Exec=([^/ ][^ ]*)|Exec=/usr/bin/\1|' "$entry" \
        >"$ROOT/usr/share/applications/$(basename "$entry")"
    chmod 0644 "$ROOT/usr/share/applications/$(basename "$entry")"
done
for sized in scripts/assets/linux/icons/*/; do
    size=$(basename "$sized")
    mkdir -p "$ROOT/usr/share/icons/hicolor/$size/apps"
    install -m 0644 "$sized"*.png "$ROOT/usr/share/icons/hicolor/$size/apps/"
done

cat >"$ROOT/usr/share/doc/lunalux/copyright" <<'COPYRIGHT'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: LunaLux 2110
Source: https://github.com/lunalux-2110/lunalux-engine

Files: *
Copyright: LunaLux 2110 contributors
License: MIT or Apache-2.0
 The full texts are LICENSE-MIT and LICENSE-APACHE in this directory.
COPYRIGHT
install -m 0644 LICENSE-MIT LICENSE-APACHE "$ROOT/usr/share/doc/lunalux/"

# --- maintainer scripts ------------------------------------------------------
for script in postinst prerm postrm; do
    awk -v common=scripts/deb/maint-common.sh '
        $0 == "#LUNALUX_COMMON#" { while ((getline line < common) > 0) print line; next }
        { print }' "scripts/deb/$script" >"$ROOT/DEBIAN/$script"
    chmod 0755 "$ROOT/DEBIAN/$script"
    grep -q '^LUNALUX_UNIT=' "$ROOT/DEBIAN/$script" || {
        echo "build-deb: $script did not get the common block" >&2
        exit 1
    }
done

# --- dependencies ------------------------------------------------------------
# What the binaries link, with the minimum versions this build needs,
# from dpkg-shlibdeps: libc6, libgcc-s1 and — for the engine's DNS-SD —
# libavahi-compat-libdnssd1 (LX-04).
shlib_dir=$(mktemp -d)
trap 'rm -rf "$shlib_dir"' EXIT
mkdir "$shlib_dir/debian"
printf 'Source: lunalux\n\nPackage: lunalux\nArchitecture: any\n' >"$shlib_dir/debian/control"
elf_args=()
for name in "${SHIPPED[@]}"; do
    elf_args+=("-e$PWD/$ROOT/usr/bin/$name")
done
SHLIBS=$(cd "$shlib_dir" && dpkg-shlibdeps -O "${elf_args[@]}" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
[ -n "$SHLIBS" ] || { echo "build-deb: dpkg-shlibdeps produced nothing" >&2; exit 1; }

# What they need that no ELF header says, because it is loaded at run
# time or run as a program:
MANUAL=(
    # The DNS-SD library is only a client: without the daemon, discovery
    # finds nothing and nothing finds this machine.
    avahi-daemon
    # The postinst's setcap.
    libcap2-bin
    # LX-17: lunalux-receive-cpus deepens the media NIC's receive rings.
    ethtool
    # The viewer and multiviewer: wgpu's Vulkan loader, and a driver for it.
    # NVIDIA's own driver provides the ICD on a box that has one; mesa is
    # what apt reaches for when nothing does.
    libvulkan1
    "mesa-vulkan-drivers | vulkan-icd"
    # winit and wgpu open these with dlopen (checked below against the
    # binaries' own strings, so a new one fails this build by name).
    libwayland-client0 libwayland-egl1 libxkbcommon0 libegl1
    libx11-6 libx11-xcb1 libxcursor1 libxi6 libxkbcommon-x11-0
    # lunalux-settings-open opens the page in the default browser when
    # Settings' own window cannot open.
    xdg-utils
    # R-43: LunaLux Settings' window (lunalux-settings-window): GTK 4 and
    # WebKitGTK 6.0 through PyGObject, all in 26.04's main archive. Depends,
    # not Recommends: without them the grid's Settings is a browser tab
    # again, which is the bench-day complaint this fixes.
    python3 python3-gi gir1.2-gtk-4.0 gir1.2-webkit-6.0
)
DEPENDS="$SHLIBS"
for dep in "${MANUAL[@]}"; do
    DEPENDS="$DEPENDS, $dep"
done

# Every library the GUI binaries name for dlopen must belong to a package
# this .deb depends on, or an operator's box without it gets a viewer that
# will not open — the runtime crash the Depends line exists to prevent.
echo "==> checking run-time libraries are covered by Depends"
uncovered=0
for lib in $(strings -a "$ROOT/usr/bin/lunalux-viewer-dev" "$ROOT/usr/bin/lunalux-multiview" \
        | grep -oE 'lib[A-Za-z0-9_+-]+\.so\.[0-9]+' | sort -u); do
    path=$(ldconfig -p | awk -v l="$lib" '$1 == l { print $NF; exit }')
    owner=""
    if [ -n "$path" ]; then
        for candidate in "$path" "$(readlink -f "$path")" "/usr$path"; do
            owner=$(dpkg -S "$candidate" 2>/dev/null | head -1 | cut -d: -f1) && [ -n "$owner" ] && break
        done
    fi
    if [ -z "$owner" ]; then
        # Not installed on this build box, so no owner to look up. Say so
        # rather than pass silently; the package list above is the answer.
        printf '    %-26s not on this box (declared by name above)\n' "$lib"
        continue
    fi
    if [[ ", $DEPENDS," == *", $owner"[\ ,]* || ", $DEPENDS," == *"| $owner"[\ ,]* ]]; then
        printf '    %-26s %s\n' "$lib" "$owner"
    else
        printf '    %-26s %s  <- NOT in Depends\n' "$lib" "$owner"
        uncovered=1
    fi
done
[ "$uncovered" = 0 ] || { echo "build-deb: add the package(s) above to MANUAL" >&2; exit 1; }

INSTALLED_SIZE=$(du -sk --exclude=DEBIAN "$ROOT" | cut -f1)

cat >"$ROOT/DEBIAN/control" <<CONTROL
Package: lunalux
Version: $VERSION
Architecture: $ARCH
Maintainer: LunaLux 2110 contributors
Installed-Size: $INSTALLED_SIZE
Depends: $DEPENDS
Recommends: zenity, libnotify-bin
Section: video
Priority: optional
Homepage: https://github.com/lunalux-2110/lunalux-engine
Description: SMPTE ST 2110 engine, settings, viewer, multiviewer and sender
 LunaLux (the engine, with LunaLux Settings), LunaLux Viewer, LunaLux
 Multiview, LunaLux Sender, lunalux-probe and lunalux-pattern: an open
 ST 2110 suite with its own PTP follower and NMOS node.
 .
 Installing grants what they need, so nothing is set up by hand: network
 capabilities for PTP hardware timestamps, the clock group for the NIC's
 PTP clock, and LunaLux starting at login.
CONTROL

(cd "$ROOT" && find usr -type f | LC_ALL=C sort | xargs md5sum) >"$ROOT/DEBIAN/md5sums"
chmod 0644 "$ROOT/DEBIAN/control" "$ROOT/DEBIAN/md5sums"

# Every timestamp from the commit, so the archive does not record when it
# happened to be built.
find "$ROOT" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

echo "==> checking launchers"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$ROOT"/usr/share/applications/*.desktop
fi

echo "==> packing $OUT"
mkdir -p dist
rm -f "$OUT"
dpkg-deb --root-owner-group -Zxz --threads-max=1 --build "$ROOT" "$OUT" >/dev/null
dpkg-deb --info "$OUT" | sed -n '/Package:/,$p'
echo
ls -l "$OUT"
sha256sum "$OUT"

echo
echo "==> checking the package (no install, no root)"
bash scripts/deb/check-package.sh "$OUT"
