#!/bin/bash
# Run this ON a dev machine, once, to let LunaLux's automation drive it —
# through the dispatcher's short verb list and nothing else.
#
#   gh api repos/lunalux-2110/lunalux-engine/contents/scripts/remote/enroll.sh \
#     -H 'Accept: application/vnd.github.raw' | bash
#
# What it does, all under your own account, no sudo anywhere:
#   - installs ~/.lunalux/dispatch.sh (the verb allowlist — read it) and
#     ~/.lunalux/dev-update.sh (the passwordless updater)
#   - adds ONE line to ~/.ssh/authorized_keys: the dev Mac's automation
#     public key, locked with restrict,command= to that dispatcher. The
#     key cannot open a shell, forward ports, or run anything else.
#   - every request is logged to ~/.lunalux/dispatch.log for you to read.
#
# To revoke everything: delete that line from ~/.ssh/authorized_keys.
# (Remote Login itself is yours to enable in System Settings → Sharing.)
set -euo pipefail

REPO="lunalux-2110/lunalux-engine"
RAW=(-H "Accept: application/vnd.github.raw")
mkdir -p "$HOME/.lunalux" "$HOME/.ssh"
chmod 700 "$HOME/.ssh"

gh api "repos/$REPO/contents/scripts/remote/dispatch.sh"    "${RAW[@]}" > "$HOME/.lunalux/dispatch.sh"
gh api "repos/$REPO/contents/scripts/dev-update.sh"         "${RAW[@]}" > "$HOME/.lunalux/dev-update.sh"
KEY=$(gh api "repos/$REPO/contents/scripts/remote/automation-key.pub" "${RAW[@]}")
chmod 755 "$HOME/.lunalux/dispatch.sh" "$HOME/.lunalux/dev-update.sh"

LINE="restrict,command=\"$HOME/.lunalux/dispatch.sh\" $KEY"
touch "$HOME/.ssh/authorized_keys"; chmod 600 "$HOME/.ssh/authorized_keys"
# Replace any previous enrollment of this key rather than stacking lines.
grep -v "lunalux-bench-automation" "$HOME/.ssh/authorized_keys" > "$HOME/.ssh/ak.tmp" || true
printf '%s\n' "$LINE" >> "$HOME/.ssh/ak.tmp"
mv "$HOME/.ssh/ak.tmp" "$HOME/.ssh/authorized_keys"
chmod 600 "$HOME/.ssh/authorized_keys"

echo "enrolled: the automation key can now run the dispatcher's verbs here — and only those."
echo "audit log: ~/.lunalux/dispatch.log · revoke: remove the lunalux-bench-automation line from ~/.ssh/authorized_keys"
