#!/bin/bash
# Checks a built .deb without installing it and without root (LX-06).
#
#   bash scripts/deb/check-package.sh dist/lunalux_<version>_<arch>.deb
#
# scripts/build-deb.sh runs this after every build. It covers what can be
# known before an install; what needs root — the capabilities landing, the
# group, the service starting for a real login — is the owner's run,
# scripts/lx06-deb-check.sh.
#
#   1. The maintainer scripts parse in dash, the shell dpkg runs them in.
#   2. Every packaged binary starts (stripping broke nothing, and the
#      libraries it links are found).
#   3. The unit, the udev rule and the launchers pass their own validators,
#      and lunalux-receive-cpus pins a machine like the-brain (LX-16).
#   4. prerm stops exactly what runs from the package's /usr/bin — a
#      binary deleted while running included, and the Settings window,
#      a script — and leaves a dev copy of the same name, and anything
#      else, alone.
#   5. On a box stripped of avahi, Vulkan and the rest, apt would pull
#      them in through Depends.
set -euo pipefail
DEB="$(realpath "$1")"
HERE="$(cd "$(dirname "$0")" && pwd)"
W=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null; wait 2>/dev/null; rm -rf "$W"' EXIT

dpkg-deb -e "$DEB" "$W/DEBIAN"
dpkg-deb -x "$DEB" "$W/root"
R="$W/root"
fail() { echo "check-package: $*" >&2; exit 1; }

echo "  1. maintainer scripts parse in dash"
for script in postinst prerm postrm; do
    dash -n "$W/DEBIAN/$script" || fail "$script does not parse"
done

echo "  2. every binary starts"
for bin in lunalux lunalux-viewer-dev lunalux-multiview lunalux-probe lunalux-pattern; do
    "$R/usr/bin/$bin" --version >/dev/null || fail "$bin does not start"
done
# R-41: 0.3's name runs the engine, and says what it is called now.
alias_out=$(cd "$R/usr/bin" && ./lunalux-bench --version 2>&1) || fail "the lunalux-bench alias does not run lunalux"
case "$alias_out" in
    *"now called lunalux"*) ;;
    *) fail "the lunalux-bench alias does not say its new name: $alias_out" ;;
esac
[ ! -e "$R/usr/bin/lunalux-bench-open" ] || fail "0.3's launcher script is still packaged"
for gone in org.lunalux.bench.desktop; do
    [ ! -e "$R/usr/share/applications/$gone" ] || fail "0.3's $gone is still packaged"
done
for launcher in org.lunalux.settings org.lunalux.viewer org.lunalux.multiview org.lunalux.sender; do
    [ -f "$R/usr/share/applications/$launcher.desktop" ] || fail "no $launcher.desktop"
    [ -f "$R/usr/share/icons/hicolor/256x256/apps/$launcher.png" ] || fail "no icon for $launcher"
done
grep -qx 'Alias=lunalux-bench.service' "$R/usr/lib/systemd/user/lunalux.service" ||
    fail "lunalux.service does not carry 0.3's name as an alias"

echo "  3. units, udev rule and launchers validate; receive CPUs pin"
sed "s|/usr/bin/lunalux$|$R/usr/bin/lunalux|" \
    "$R/usr/lib/systemd/user/lunalux.service" >"$W/lunalux.service"
# Only this unit's own findings: verify also reports on unrelated units
# already installed on the box.
if systemd-analyze --user verify "$W/lunalux.service" 2>&1 | grep -F "$W/"; then
    fail "the unit does not verify"
fi
# MV-14: the headless system service, as an instance for the account
# building this.
sed "s|/usr/bin/lunalux |$R/usr/bin/lunalux |" \
    "$R/usr/lib/systemd/system/lunalux-headless@.service" >"$W/lunalux-headless@.service"
cp "$W/lunalux-headless@.service" "$W/lunalux-headless@$(id -un).service"
if systemd-analyze verify "$W/lunalux-headless@$(id -un).service" 2>&1 | grep -F "$W/"; then
    fail "the headless unit does not verify"
fi
bash -n "$R/usr/bin/lunalux-headless" || fail "lunalux-headless does not parse"
# LX-16: the receive-interrupt pinning, its boot unit, and the installer's
# own test of it on a machine laid out like the-brain.
sed "s|/usr/bin/lunalux-receive-cpus|$R/usr/bin/lunalux-receive-cpus|" \
    "$R/usr/lib/systemd/system/lunalux-receive-cpus.service" >"$W/lunalux-receive-cpus.service"
if systemd-analyze verify "$W/lunalux-receive-cpus.service" 2>&1 | grep -F "$W/"; then
    fail "the receive-cpus unit does not verify"
fi
bash -n "$R/usr/bin/lunalux-receive-cpus" || fail "lunalux-receive-cpus does not parse"
cmp -s "$R/usr/bin/lunalux-receive-cpus" "$HERE/lunalux-receive-cpus" ||
    fail "the packaged lunalux-receive-cpus is not this checkout's"
bash "$HERE/test-receive-cpus.sh" >/dev/null || fail "lunalux-receive-cpus fails its own test"
udevadm verify "$R/usr/lib/udev/rules.d/70-lunalux-ptp.rules" >/dev/null ||
    fail "the udev rule does not verify"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$R"/usr/share/applications/*.desktop || fail "a launcher does not validate"
fi

echo "  4. prerm stops what runs from the package, and nothing else"
printf '#include <unistd.h>\nint main(void){sleep(60);return 0;}\n' >"$W/s.c"
cc -o "$W/sleeper" "$W/s.c"
mkdir -p "$W/pkgbin" "$W/devbin"
sed "s|/usr/bin|$W/pkgbin|g" "$W/DEBIAN/prerm" >"$W/prerm"
for name in lunalux-pattern lunalux-bench not-ours; do cp "$W/sleeper" "$W/pkgbin/$name"; done
cp "$W/sleeper" "$W/devbin/lunalux-pattern"
"$W/pkgbin/lunalux-pattern" & packaged=$!
"$W/pkgbin/not-ours" & other=$!
"$W/devbin/lunalux-pattern" & dev=$!
"$W/pkgbin/lunalux-bench" & deleted=$!
# R-43: LunaLux Settings' window is a script; its exe is the interpreter.
printf '#!/usr/bin/python3\nimport time\ntime.sleep(60)\n' >"$W/pkgbin/lunalux-settings-window"
cp "$W/pkgbin/lunalux-settings-window" "$W/devbin/lunalux-settings-window"
chmod +x "$W/pkgbin/lunalux-settings-window" "$W/devbin/lunalux-settings-window"
"$W/pkgbin/lunalux-settings-window" & window=$!
"$W/devbin/lunalux-settings-window" & dev_window=$!
sleep 0.3
rm "$W/pkgbin/lunalux-bench"
# The process half is what is under test. The systemctl half gets a
# stand-in: `systemctl --user --machine=<me>@` needs no root, so the real
# one stopped the building account's own LunaLux service on every build
# (found by R-43, stopping the-brain's dev engine).
mkdir -p "$W/fakebin"
printf '#!/bin/sh\nexit 0\n' >"$W/fakebin/systemctl"
chmod +x "$W/fakebin/systemctl"
PATH="$W/fakebin:$PATH" sh "$W/prerm" remove >/dev/null 2>&1
sleep 0.2
kill -0 "$packaged" 2>/dev/null && fail "prerm left a packaged binary running"
kill -0 "$deleted" 2>/dev/null && fail "prerm left a deleted packaged binary running"
kill -0 "$window" 2>/dev/null && fail "prerm left the Settings window open"
kill -0 "$dev" 2>/dev/null || fail "prerm stopped a dev copy of the same name"
kill -0 "$dev_window" 2>/dev/null || fail "prerm closed a dev Settings window"
kill -0 "$other" 2>/dev/null || fail "prerm stopped a binary the package does not own"

echo "  5. a bare box gets its dependencies from Depends"
python3 "$HERE/simulate-bare-install.py" "$DEB" | sed 's/^/     /'
