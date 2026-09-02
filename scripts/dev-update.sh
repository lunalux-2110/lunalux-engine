#!/bin/bash
# Dev-channel updater: one command, no passwords, no Gatekeeper.
#
#   bash scripts/dev-update.sh           # update ~/Applications/LunaLux to the latest release
#   bash scripts/dev-update.sh setup     # first run on a new dev machine (says what it will do)
#
# Why this has none of the .pkg's friction, so nobody "fixes" it back in:
#
#  - It installs to ~/Applications/LunaLux — user-writable, so there is no
#    admin password. The .pkg targets /Applications for operators (R2);
#    dev machines were never the audience for that.
#  - It downloads with `gh`, and quarantine is applied by *browsers*, not
#    by downloads: a CLI fetch carries no com.apple.quarantine, so
#    Gatekeeper's "malware" dialog never fires. (Belt anyway: we strip
#    the attribute after unpacking.)
#  - It does not touch BPF. The capture permission is machine-state — the
#    org.lunalux.chmodbpf LaunchDaemon and access_bpf group the .pkg set
#    up once — and it survives every update and reboot. If this machine
#    has never had the .pkg, run it once (the last password ceremony this
#    machine will ever need), or: sudo bash setup-macos-bpf-capture.sh
#    from the unpacked tarball. Without it, receive falls back to the
#    socket path and still works.
#  - Uninstall is: rm -rf ~/Applications/LunaLux. Nothing else to forget.
#
# Needs: `gh` authenticated against the repo once per machine
# (`brew install gh && gh auth login` — the repo is private).
set -euo pipefail

# A non-interactive SSH session (the dispatcher's `update` verb) does not
# source your shell profile, so Homebrew's bin is not on PATH and `gh`
# looks missing though it is installed. Prepend both Homebrew locations.
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"

REPO="lunalux-2110/lunalux-engine"
DEST="$HOME/Applications/LunaLux"

if ! command -v gh >/dev/null 2>&1; then
    echo "dev-update: needs the GitHub CLI: brew install gh && gh auth login" >&2
    exit 1
fi

TAG=$(gh release view --repo "$REPO" --json tagName -q .tagName)
WANT="${TAG#v}"
HAVE=$(cat "$DEST/VERSION" 2>/dev/null || echo "none")

if [ "${1:-}" = "setup" ]; then
    echo "dev-update will keep $DEST at the latest release of $REPO."
    echo "Installed: $HAVE  ·  Latest: $WANT"
    echo
    echo "One-time notes for this machine:"
    if [ -e "/Library/LaunchDaemons/org.lunalux.chmodbpf.plist" ]; then
        echo "  - BPF capture permission: already set up (chmodbpf daemon present)."
    else
        echo "  - BPF capture permission: NOT set up. Either run the .pkg once,"
        echo "    or after the first update: sudo bash '$DEST/setup-macos-bpf-capture.sh'"
        echo "    (Without it, receiving still works over the socket path.)"
    fi
    if [ -d "/Applications/LunaLux Bench.app" ]; then
        echo "  - /Applications has a .pkg-installed copy. Two copies confuse"
        echo "    Spotlight and 'open -a'; run 'LunaLux Uninstall' once to retire it."
    fi
    echo
fi

if [ "$HAVE" = "$WANT" ]; then
    echo "dev-update: already at $WANT."
    exit 0
fi

echo "dev-update: $HAVE -> $WANT"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

gh release download "$TAG" --repo "$REPO" \
    --pattern "lunalux-$WANT-macos-arm64.tar.gz" --dir "$WORK"
tar xzf "$WORK/lunalux-$WANT-macos-arm64.tar.gz" -C "$WORK"
xattr -dr com.apple.quarantine "$WORK/lunalux-$WANT-macos-arm64" 2>/dev/null || true

# Swap only after a complete unpack, so a failed download can never leave
# a half-installed app; remember whether Bench was running so the update
# feels like an update rather than a quit.
BENCH_WAS_UP=""
if pgrep -f "$DEST/LunaLux Bench.app" >/dev/null 2>&1; then
    BENCH_WAS_UP=yes
    pkill -f "$DEST/LunaLux Bench.app" || true
    sleep 1
fi
mkdir -p "$(dirname "$DEST")"
rm -rf "$DEST.new"
mv "$WORK/lunalux-$WANT-macos-arm64" "$DEST.new"
rm -rf "$DEST.old"
[ -d "$DEST" ] && mv "$DEST" "$DEST.old"
mv "$DEST.new" "$DEST"
rm -rf "$DEST.old"

echo "dev-update: $WANT installed at $DEST"
if [ -n "$BENCH_WAS_UP" ]; then
    open "$DEST/LunaLux Bench.app"
    echo "dev-update: LunaLux Bench relaunched."
fi
