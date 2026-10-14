#!/bin/bash
# Installs (or removes) the LunaLux CLI tools carried in this tarball.
#
#   ./install.sh                 binaries -> /usr/local/bin
#   ./install.sh --user          binaries -> ~/.local/bin instead
#   ./install.sh --uninstall     remove what install.sh put in place
#   ./install.sh --user --uninstall
#
# The only step that needs your password is granting packet-capture
# permission (ADR 0012: LunaLux needs it on macOS to receive high-rate
# ST 2110 streams) — everything else is a plain file copy. `sudo` caches
# that password for a few minutes, so even if a prefix copy also needs it
# (e.g. /usr/local/bin on a locked-down machine) you should only be asked
# once.
#
# Safe to re-run: copies overwrite in place, and setup-macos-bpf-capture.sh
# is itself written to be safe to run more than once.
set -u
cd "$(dirname "$0")" || exit 1

PREFIX="/usr/local/bin"
UNINSTALL=0
for arg in "$@"; do
    case "$arg" in
        --user) PREFIX="$HOME/.local/bin" ;;
        --uninstall) UNINSTALL=1 ;;
        --help|-h)
            echo "Usage: $0 [--user] [--uninstall]"
            exit 0
            ;;
        *)
            echo "unknown flag: $arg (see --help)" >&2
            exit 1
            ;;
    esac
done

# R-41: `lunalux` is the engine; `lunalux-bench` is its 0.3 name, a script
# that says so and runs it, for one release.
BINARIES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-multiview lunalux lunalux-bench)
# R-02: the double-clickable apps. ~/Applications with --user (created if
# it does not exist — Finder and Launchpad both already look there), or
# the usual /Applications otherwise. Either way this is optional: an
# operator who would rather just drag the apps out of this folder into
# Applications by hand can do that instead of running this script at all
# for this part.
APPS=("LunaLux.app" "LunaLux Settings.app" "LunaLux Viewer.app" "LunaLux Multiview.app" "LunaLux Sender.app")
# R-41: what 0.3 installed and 0.4 replaces: removed by an install and an
# uninstall alike, so an upgrade leaves one engine, not two.
OLD_APPS=("LunaLux Bench.app")
if [ "$PREFIX" = "$HOME/.local/bin" ]; then
    APP_PREFIX="$HOME/Applications"
else
    APP_PREFIX="/Applications"
fi
LAUNCH_DAEMON="/Library/LaunchDaemons/org.lunalux.chmodbpf.plist"

# Runs a command with sudo only if it fails without — so a writable
# ~/.local/bin never triggers a password prompt on its own.
priv() {
    if "$@" 2>/dev/null; then
        return 0
    fi
    sudo "$@"
}

if [ "$UNINSTALL" -eq 1 ]; then
    # Stop anything still running FIRST (P-03): deleting a running binary on
    # macOS does not stop it — the process holds the inode and keeps going,
    # so without this an "uninstall" leaves the page still answering, the
    # port still held, and capture possibly still live, while this script
    # goes on to report a clean removal. The same list `scripts/package.sh`'s
    # `.pkg` uninstaller kills for the same reason — kept in sync with it by
    # hand, since neither is generated from the other.
    LUNALUX_EXES=(lunalux-settings-app lunalux lunalux-viewer-dev lunalux-multiview lunalux-probe lunalux-pattern lunalux-bench-app lunalux-bench)
    was_running=""
    for exe in "${LUNALUX_EXES[@]}"; do
        if pkill -x "$exe" 2>/dev/null; then
            was_running="yes"
        fi
    done
    if [ -n "$was_running" ]; then
        sleep 2
        for exe in "${LUNALUX_EXES[@]}"; do
            pkill -9 -x "$exe" 2>/dev/null || true
        done
        sleep 1
    fi

    echo "==> Removing LunaLux binaries from $PREFIX"
    removed=0
    for name in "${BINARIES[@]}"; do
        if [ -e "$PREFIX/$name" ]; then
            priv rm -f "$PREFIX/$name"
            removed=$((removed + 1))
        fi
    done
    echo "Removed $removed of ${#BINARIES[@]} binaries."

    echo "==> Removing LunaLux apps from $APP_PREFIX"
    apps_removed=0
    for app in "${APPS[@]}" "${OLD_APPS[@]}"; do
        if [ -e "$APP_PREFIX/$app" ]; then
            priv rm -rf "$APP_PREFIX/$app"
            apps_removed=$((apps_removed + 1))
        fi
    done
    echo "Removed $apps_removed of ${#APPS[@]} apps."

    # R-40: a dev install (scripts/dev-update.sh) uses this daemon and has
    # none of its own; keep it, as LunaLux Uninstall.app does by default.
    DEV_INSTALL="$HOME/Applications/LunaLux"
    if [ -f "$LAUNCH_DAEMON" ] && [ -d "$DEV_INSTALL" ] && [ "$(pwd -P)" != "$(cd "$DEV_INSTALL" && pwd -P)" ]; then
        echo "==> Keeping the BPF-permission LaunchDaemon: your dev install at"
        echo "    $DEV_INSTALL uses it, and would lose capture access without it."
        echo "    To remove it anyway: sudo launchctl bootout system $LAUNCH_DAEMON && sudo rm $LAUNCH_DAEMON"
    elif [ -f "$LAUNCH_DAEMON" ]; then
        echo "==> Removing the BPF-permission LaunchDaemon (needs your password)"
        sudo launchctl bootout system "$LAUNCH_DAEMON" 2>/dev/null || true
        if sudo rm -f "$LAUNCH_DAEMON"; then
            echo "LaunchDaemon removed. The access_bpf group is left in place — it is"
            echo "harmless without the daemon, and removing a group user-membership by"
            echo "user is enough if you want to fully revoke: sudo dseditgroup -o edit -d \"\$USER\" -t user access_bpf"
        else
            echo "Could not remove $LAUNCH_DAEMON — remove it by hand: sudo rm $LAUNCH_DAEMON" >&2
        fi
    else
        echo "No LunaLux LaunchDaemon installed; nothing to remove there."
    fi
    echo "Done."
    exit 0
fi

echo "==> Installing LunaLux CLI tools to $PREFIX"

# Decide once whether this prefix needs sudo, then use that same privilege
# level for every step below — cp and the later xattr -d must agree, or an
# xattr -d run at a *different* privilege than the cp that created the file
# fails with "permission denied" and gets misreported as "nothing to clear".
# (A plain string, not an array: macOS's /bin/bash is 3.2, which errors
# under `set -u` on an empty array's "${arr[@]}" expansion.)
mkdir -p "$PREFIX" 2>/dev/null || sudo mkdir -p "$PREFIX"
if [ -w "$PREFIX" ]; then
    SUDO=""
else
    SUDO="sudo"
fi

for name in "${BINARIES[@]}"; do
    src="bin/$name"
    if [ ! -x "$src" ]; then
        echo "error: $src missing from this tarball" >&2
        exit 1
    fi
    $SUDO cp "$src" "$PREFIX/$name"
    if $SUDO xattr -d com.apple.quarantine "$PREFIX/$name" 2>/dev/null; then
        echo "Cleared the macOS quarantine flag on $name (it ships ad-hoc signed;"
        echo "clearing the flag is what lets Gatekeeper run it without a manual"
        echo "right-click-Open override)."
    else
        echo "$name had no quarantine flag to clear."
    fi
done
echo "Installed ${#BINARIES[@]} binaries to $PREFIX."

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *)
        echo "Note: $PREFIX is not on your PATH. Add it to your shell profile, e.g.:"
        echo "  echo 'export PATH=\"$PREFIX:\$PATH\"' >> ~/.zshrc"
        ;;
esac

echo "==> Installing the double-clickable apps to $APP_PREFIX"
mkdir -p "$APP_PREFIX" 2>/dev/null || sudo mkdir -p "$APP_PREFIX"
if [ -w "$APP_PREFIX" ]; then
    APP_SUDO=""
else
    APP_SUDO="sudo"
fi
for app in "${OLD_APPS[@]}"; do
    if [ -e "$APP_PREFIX/$app" ]; then
        pkill -f "$APP_PREFIX/$app/Contents/MacOS/" 2>/dev/null && sleep 2
        $APP_SUDO rm -rf "${APP_PREFIX:?}/$app"
        echo "Removed $app: it is LunaLux.app from 0.4."
    fi
done
apps_installed=0
for app in "${APPS[@]}"; do
    if [ ! -d "$app" ]; then
        echo "$app missing from this tarball — skipping (build with scripts/release.sh)." >&2
        continue
    fi
    # Replaced whole, not merged: `cp -R "$app" "$APP_PREFIX/"` onto an
    # existing bundle of the same name nests a copy inside it instead of
    # overwriting it, since `$APP_PREFIX/$app` already exists as a
    # directory.
    $APP_SUDO rm -rf "${APP_PREFIX:?}/$app"
    $APP_SUDO cp -R "$app" "$APP_PREFIX/"
    if $APP_SUDO xattr -dr com.apple.quarantine "$APP_PREFIX/$app" 2>/dev/null; then
        echo "Cleared the macOS quarantine flag on $app."
    else
        echo "$app had no quarantine flag to clear."
    fi
    apps_installed=$((apps_installed + 1))
done
echo "Installed $apps_installed of ${#APPS[@]} apps to $APP_PREFIX."

echo "==> Granting packet-capture permission"
echo "ADR 0012: LunaLux needs packet-capture permission on macOS to receive"
echo "high-rate ST 2110 streams. This step needs your password."
sudo bash setup-macos-bpf-capture.sh

echo "==> Verifying"

# R-40: the devices are provisioned, not found — count them. Fewer than 8
# means a busy bench (sources, the PTP follower, a probe) runs out.
bpf_usable=0
for dev in /dev/bpf*; do
    [ "$(stat -f '%Sg %Sp' "$dev")" = "access_bpf crw-rw----" ] && bpf_usable=$((bpf_usable + 1))
done
if [ "$bpf_usable" -ge 8 ]; then
    echo "$bpf_usable BPF devices are group-accessible."
else
    echo "Only $bpf_usable BPF devices are group-accessible (want 32). Re-run:"
    echo "  sudo bash setup-macos-bpf-capture.sh"
fi

# macOS ships no `timeout(1)`; bound the wait ourselves so a quiet network
# (permission fine, just no packets in 5s) can't hang the installer.
tcpdump_err="$(mktemp)"
if command -v tcpdump >/dev/null 2>&1; then
    tcpdump -c 1 >/dev/null 2>"$tcpdump_err" &
    tdpid=$!
    ( sleep 5; kill -TERM "$tdpid" 2>/dev/null ) &
    watcher=$!
    wait "$tdpid" 2>/dev/null
    kill -TERM "$watcher" 2>/dev/null
    wait "$watcher" 2>/dev/null
    if grep -qi "permission\|permitted" "$tcpdump_err"; then
        echo "tcpdump -c 1 without sudo FAILED: $(cat "$tcpdump_err")"
    else
        echo "tcpdump -c 1 without sudo succeeded — packet-capture permission is working."
    fi
else
    echo "tcpdump not found on this Mac (unexpected — it ships with macOS); skipping the capture check."
fi
rm -f "$tcpdump_err"

version_out="$(mktemp)"
if "$PREFIX/lunalux-probe" --version >"$version_out" 2>&1; then
    echo "lunalux-probe --version succeeded: $(cat "$version_out")"
else
    echo "lunalux-probe --version FAILED — the install did not complete correctly."
fi
rm -f "$version_out"

echo
echo "Done. Double-click \"LunaLux Settings\" in $APP_PREFIX — it starts LunaLux,"
echo "which stays in the menu bar. No terminal needed from here on. (The lunalux"
echo "CLI installed above still works the same way for scripting.)"
