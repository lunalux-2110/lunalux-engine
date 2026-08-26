#!/bin/bash
# One-time macOS setup: allow packet capture without sudo.
#
# Grants the current user read/write access to the BPF capture devices
# (/dev/bpf*) via an `access_bpf` group plus a LaunchDaemon that re-applies
# the group/mode at every boot (BPF device nodes are recreated on boot).
# This is the same mechanism Wireshark's "ChmodBPF" package installs; we
# self-host it so nothing else is pulled in.
#
# Scope: this grants PACKET CAPTURE ONLY — not general root. Deliberately
# preferred over a NOPASSWD sudoers entry for tcpdump, which would be
# root-equivalent (tcpdump -z runs arbitrary commands).
#
# Run once, from a real Terminal (needs your password):
#   sudo bash setup-macos-bpf-capture.sh
# Then RESTART VS Code / terminals (group membership applies at login), and
# verify without sudo:  tcpdump -i en0 -c 1
#
# This file is also carried by `lunalux-engine/scripts/release.sh` into the
# release tarball, where `install.sh` runs it automatically — it is kept
# identical to the copy in lunalux-meta/workflow/ on purpose (see M4-12's
# SESSION-NOTES for why a release tarball needs its own copy).
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
    echo "run with sudo: sudo bash $0" >&2
    exit 1
fi

# SUDO_USER is the human who invoked sudo — the account that gets access.
TARGET_USER="${SUDO_USER:?run via sudo, not as a root login shell}"

echo "Creating access_bpf group (if missing) and adding ${TARGET_USER}..."
dseditgroup -o create access_bpf 2>/dev/null || true
dseditgroup -o edit -a "${TARGET_USER}" -t user access_bpf

echo "Installing LaunchDaemon to set BPF device permissions at boot..."
cat > /Library/LaunchDaemons/org.lunalux.chmodbpf.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>org.lunalux.chmodbpf</string>
    <key>ProgramArguments</key>
    <array>
        <string>/bin/sh</string>
        <string>-c</string>
        <string>chgrp access_bpf /dev/bpf* &amp;&amp; chmod g+rw /dev/bpf*</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
PLIST
chown root:wheel /Library/LaunchDaemons/org.lunalux.chmodbpf.plist
chmod 644 /Library/LaunchDaemons/org.lunalux.chmodbpf.plist

echo "Applying now (and loading the daemon for future boots)..."
launchctl bootstrap system /Library/LaunchDaemons/org.lunalux.chmodbpf.plist 2>/dev/null || \
    launchctl load -w /Library/LaunchDaemons/org.lunalux.chmodbpf.plist 2>/dev/null || true
chgrp access_bpf /dev/bpf* && chmod g+rw /dev/bpf*

echo
echo "Done. ${TARGET_USER} is in access_bpf and /dev/bpf* is group-accessible."
echo "IMPORTANT: restart VS Code / your terminal so the new group membership"
echo "takes effect, then verify WITHOUT sudo:   tcpdump -i en0 -c 1"
