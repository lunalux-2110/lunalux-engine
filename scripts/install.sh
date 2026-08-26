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

BINARIES=(lunalux-probe lunalux-pattern lunalux-viewer-dev lunalux-bench)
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
    echo "==> Removing LunaLux binaries from $PREFIX"
    removed=0
    for name in "${BINARIES[@]}"; do
        if [ -e "$PREFIX/$name" ]; then
            priv rm -f "$PREFIX/$name"
            removed=$((removed + 1))
        fi
    done
    echo "Removed $removed of ${#BINARIES[@]} binaries."

    if [ -f "$LAUNCH_DAEMON" ]; then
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

echo "==> Granting packet-capture permission"
echo "ADR 0012: LunaLux needs packet-capture permission on macOS to receive"
echo "high-rate ST 2110 streams. This step needs your password."
sudo bash setup-macos-bpf-capture.sh

echo "==> Verifying"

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
echo "Done. Try: lunalux-bench   (opens the hardware bench in a browser)"
