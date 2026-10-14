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
#  - It does not touch BPF, but it checks it on every run (R-40). The
#    capture permission is machine-state — the org.lunalux.chmodbpf
#    LaunchDaemon and access_bpf group — and this install owns none of it:
#    the .pkg's Uninstall used to take it away, leaving this install on the
#    socket fallback (84 % loss at 1080p60 on the 2026-09-26 bench day).
#    When the daemon is missing or predates R-40's provisioning or R-44's
#    buffer ceiling (`debug.bpf_maxbufsize`, raised at boot), this
#    prints the one sudo line that fixes it. It never runs sudo itself:
#    it is passwordless on purpose.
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

# R-40: say when this Mac cannot give the dev install BPF capture, and the
# one line that fixes it. Silent when all is well.
bpf_check() {
    local plist=/Library/LaunchDaemons/org.lunalux.chmodbpf.plist problem=""
    if [ ! -e "$plist" ]; then
        problem="BPF capture is not set up on this Mac (no chmodbpf daemon)."
    elif ! grep -q 'bpf\$i' "$plist"; then
        problem="The BPF daemon predates R-40: it grants only the devices that exist at boot."
    elif ! grep -q 'bpf_maxbufsize' "$plist"; then
        problem="The BPF daemon predates R-44: capture buffers stay at macOS's 512 KiB, too small for a wall."
    elif ! id -Gn | tr ' ' '\n' | grep -qx access_bpf; then
        problem="$(id -un) is not in the access_bpf group."
    fi
    [ -n "$problem" ] || return 0
    echo "dev-update: $problem"
    echo "  Receiving falls back to the socket path and loses packets at 1080p60."
    echo "  Fix, once:  sudo bash '$DEST/setup-macos-bpf-capture.sh'"
    echo "  (then log out and back in if you were just added to access_bpf)"
}

if [ "${1:-}" = "setup" ]; then
    echo "dev-update will keep $DEST at the latest release of $REPO."
    echo "Installed: $HAVE  ·  Latest: $WANT"
    echo
    echo "One-time notes for this machine:"
    echo "  - BPF capture permission: checked after the update, below."
    if [ -d "/Applications/LunaLux.app" ] || [ -d "/Applications/LunaLux Bench.app" ]; then
        echo "  - /Applications has a .pkg-installed copy. Two copies confuse"
        echo "    Spotlight and 'open -a'; run 'LunaLux Uninstall' once to retire it."
    fi
    echo
fi

if [ "$HAVE" = "$WANT" ]; then
    echo "dev-update: already at $WANT."
    bpf_check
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
# a half-installed app; remember whether LunaLux was running so the update
# feels like an update rather than a quit. R-41: the engine is LunaLux.app
# from 0.4; an install from before is LunaLux Bench.app, and is the one
# running across the 0.4 update. The swap below removes it with the rest
# of the old folder.
ENGINE_WAS_UP=""
for engine in "$DEST/LunaLux.app/" "$DEST/LunaLux Bench.app/"; do
    if pgrep -f "$engine" >/dev/null 2>&1; then
        ENGINE_WAS_UP=yes
        # SIGTERM: the engine leaves the registry and stops its clock (R-43).
        pkill -f "$engine" || true
        sleep 1
    fi
done
# R-43: the Settings and Sender windows go with the files they run from.
pkill -f "$DEST/LunaLux Settings.app" 2>/dev/null || true
pkill -f "$DEST/LunaLux Sender.app" 2>/dev/null || true
mkdir -p "$(dirname "$DEST")"
rm -rf "$DEST.new"
mv "$WORK/lunalux-$WANT-macos-arm64" "$DEST.new"
rm -rf "$DEST.old"
[ -d "$DEST" ] && mv "$DEST" "$DEST.old"
mv "$DEST.new" "$DEST"
rm -rf "$DEST.old"

echo "dev-update: $WANT installed at $DEST"
# R-45: whether macOS will remember this machine's answers for this build.
# A build signed with the release Mac's "LunaLux Dev" certificate keeps the
# Local Network grant from the last one; an ad-hoc one is a new app to
# macOS, and it asks again.
if codesign -dv "$DEST/LunaLux.app" 2>&1 | grep -q '^Signature=adhoc'; then
    echo "dev-update: this build is signed ad hoc, so macOS may ask about the local"
    echo "  network again. The Mac that builds releases needs, once:"
    echo "  bash scripts/make-signing-identity.sh"
fi
if [ -n "$ENGINE_WAS_UP" ]; then
    # The engine opens LunaLux Settings itself.
    open "$DEST/LunaLux.app"
    echo "dev-update: LunaLux relaunched."
fi
bpf_check
