#!/bin/bash
# One-time macOS setup: allow packet capture without sudo.
#
# Grants the current user read/write access to the BPF capture devices
# (/dev/bpf*) via an `access_bpf` group plus a LaunchDaemon that provisions
# them at every boot. This is the same mechanism Wireshark's "ChmodBPF"
# package installs; we self-host it so nothing else is pulled in.
#
# PROVISIONED, NOT FOUND (R-40). macOS creates /dev/bpfN lazily: a node
# appears only when something opens the one before it, and a node created
# that way is root-only. A daemon that chmods whatever exists at boot
# therefore grants the four or so nodes that happen to exist, and the
# fifth capture gets EACCES — on bench day that was an OBS source losing
# 84 % of its packets on the socket fallback. So the daemon first opens
# /dev/bpf0 .. /dev/bpf31 as root, which makes the kernel create each
# one, and only then chgrps and chmods them all.
#
# THE BUFFER CEILING (R-44). macOS caps a capture buffer at
# `debug.bpf_maxbufsize`, 512 KiB out of the box — ~0.76 ms of a 4-tile
# wall's 5.5 Gb/s. The same daemon raises it at every boot (a sysctl does
# not survive a reboot) to the kernel's own ceiling, `debug.bpf_bufsize_cap`
# (32 MiB on macOS 26; the value is read, not assumed). It is only a
# ceiling: nothing is allocated until a capture asks, and LunaLux asks for
# what its flows need (`lunalux-net`'s bpf.rs).
#
# 32 devices: one per open capture (each receiving session, the PTP
# follower, a probe, tcpdump). Eight is a busy bench; 32 is four times
# that. Wireshark's ChmodBPF provisions 256 (the kernel's own ceiling,
# `debug.bpf_maxdevices`) — raise the 32 in the plist below if a machine
# ever needs more. Nothing else in LunaLux depends on the number.
#
# Scope: this grants PACKET CAPTURE ONLY — not general root. Deliberately
# preferred over a NOPASSWD sudoers entry for tcpdump, which would be
# root-equivalent (tcpdump -z runs arbitrary commands).
#
# Run once, from a real Terminal (needs your password):
#   sudo bash setup-macos-bpf-capture.sh
# Then verify without sudo:  tcpdump -i en0 -c 1
#
# Operators never see that line (R-46): LunaLux Settings' "Set up
# capture…" button runs this same script through macOS's own
# administrator dialog, as root with no SUDO_USER, so it names the account
# itself:  setup-macos-bpf-capture.sh --user <name>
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

# The account that gets access: the one `--user` names (LunaLux Settings,
# R-46), else the human who invoked sudo.
TARGET_USER="${SUDO_USER:-}"
if [[ "${1:-}" == "--user" ]]; then
    TARGET_USER="${2:?--user needs an account name}"
fi
if [[ -z "$TARGET_USER" ]]; then
    echo "run via sudo (or with --user <name>), not as a root login shell" >&2
    exit 1
fi

# Kept in sync by hand with the while-loop bound in the plist below (R-42).
PROVISIONED=32

echo "Creating access_bpf group (if missing) and adding ${TARGET_USER}..."
# `dseditgroup -o create` on a group that already exists asks "Create
# called on existing record - do you want to overwrite, y or n" on stdin —
# a prompt inside this sudo script (R-42). Only create when missing.
if ! dscl . -read /Groups/access_bpf >/dev/null 2>&1; then
    dseditgroup -o create access_bpf
fi
dseditgroup -o edit -a "${TARGET_USER}" -t user access_bpf
# macOS resolves group membership when a file is opened, not only at
# login, but it caches the answer: flush it so an app already running
# (LunaLux, OBS) sees the new membership without a log-out (R-46).
dsmemberutil flushcache 2>/dev/null || true

echo "Installing LaunchDaemon to provision the BPF devices at every boot..."
# The plist is the one definition of what provisioning does: the .pkg's
# postinstall is built from this block (scripts/package.sh extracts it
# between the markers), and "apply now" below runs the plist's own
# command. XML-escaped, so `&lt;` is `<` and `&amp;&amp;` is `&&`.
# >>> chmodbpf daemon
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
        <string>i=0; while [ $i -lt 32 ]; do ( : &lt;/dev/bpf$i ) 2&gt;/dev/null; i=$((i + 1)); done; chgrp access_bpf /dev/bpf* &amp;&amp; chmod g+rw /dev/bpf*; sysctl -w debug.bpf_maxbufsize=$(sysctl -n debug.bpf_bufsize_cap 2&gt;/dev/null || echo 16777216) &gt;/dev/null</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
PLIST
chown root:wheel /Library/LaunchDaemons/org.lunalux.chmodbpf.plist
chmod 644 /Library/LaunchDaemons/org.lunalux.chmodbpf.plist

echo "Provisioning now (and loading the daemon for future boots)..."
# Out first: a daemon loaded from an older plist keeps running the old
# definition, and `bootstrap` over it fails as "already loaded".
launchctl bootout system/org.lunalux.chmodbpf 2>/dev/null || true
launchctl bootstrap system /Library/LaunchDaemons/org.lunalux.chmodbpf.plist 2>/dev/null || \
    launchctl load -w /Library/LaunchDaemons/org.lunalux.chmodbpf.plist 2>/dev/null || true
# The daemon runs at load, but asynchronously; run its command here too so
# the count below is of what is true now. PlistBuddy, not `plutil -extract
# raw`, which is macOS 12+ (the deployment target is 11).
/bin/sh -c "$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:2' \
    /Library/LaunchDaemons/org.lunalux.chmodbpf.plist)" 2>/dev/null
# <<< chmodbpf daemon

usable=0
for dev in /dev/bpf*; do
    [ "$(stat -f '%Sg %Sp' "$dev")" = "access_bpf crw-rw----" ] && usable=$((usable + 1))
done

maxbuf=$(sysctl -n debug.bpf_maxbufsize 2>/dev/null || echo 0)

echo
echo "Capture buffer ceiling: $((maxbuf / 1024 / 1024)) MiB (debug.bpf_maxbufsize, raised at every boot)."
if [ "$usable" -gt "$PROVISIONED" ]; then
    echo "Done. ${TARGET_USER} is in access_bpf. ${PROVISIONED} provisioned (${usable} group-accessible in total — the kernel had already made $((usable - PROVISIONED)) more)."
else
    echo "Done. ${TARGET_USER} is in access_bpf and ${usable} BPF devices are group-accessible."
fi
echo "If an app still cannot capture, log out and back in (a new group membership"
echo "can take that on some Macs), then verify WITHOUT sudo:   tcpdump -i en0 -c 1"
