#!/bin/bash
# Builds dist/LunaLux-<version>.pkg: a double-clickable macOS installer.
# It installs LunaLux.app (the engine), LunaLux Settings.app, and the
# Viewer, Multiview and Sender apps to /Applications,
# lunalux-probe / lunalux-pattern to /usr/local/bin, an uninstaller app,
# and grants BPF packet-capture permission (ADR 0012) via a postinstall
# script — which runs as root because a .pkg's postinstall always does,
# so the permission step happens inside the single password prompt macOS
# itself asks for, instead of a second `sudo` run after install.sh (R-05).
#
#   bash scripts/package.sh
#
# Unsigned: Gatekeeper blocks this on double-click and calls it malware.
# The only way through on current macOS is System Settings -> Privacy &
# Security -> Open Anyway, after the first blocked attempt (documented
# in scripts/release-notes.md, which is what accompanies the download —
# not discovered by the operator; right-click -> Open no longer bypasses
# this). Real signing needs a Developer ID Installer certificate plus a
# notarisation step in CI; see R-16's SESSION-NOTES in lunalux-meta for
# the costed decision. Out of scope here.
#
# Apple Silicon only; see scripts/lib-build.sh's header for why.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
source scripts/lib-build.sh

PKG_NAME="lunalux-${VERSION}-macos-arm64"
STAGE="dist/${PKG_NAME}"
PAYLOAD="dist/pkg-payload"
SCRIPTS_DIR="dist/pkg-scripts"
RESOURCES_DIR="dist/pkg-resources"
COMPONENT_PKG="dist/component.pkg"
DIST_XML="dist/distribution.xml"
PKG_ID="org.lunalux.pkg"
OUT_PKG="dist/LunaLux-${VERSION}.pkg"

rm -rf "$PAYLOAD" "$SCRIPTS_DIR" "$RESOURCES_DIR" "$COMPONENT_PKG" "$DIST_XML"

lunalux_build_stage "$STAGE"

echo "==> Staging the .pkg payload"
mkdir -p "$PAYLOAD/Applications" "$PAYLOAD/usr/local/bin"
# R-41: the engine is LunaLux.app (0.3's LunaLux Bench.app; the
# postinstall below takes that one away on an upgrade).
cp -R "$STAGE/LunaLux.app" "$PAYLOAD/Applications/"
# R-43: the engine's page in a window of its own; the Dock app.
cp -R "$STAGE/LunaLux Settings.app" "$PAYLOAD/Applications/"
cp -R "$STAGE/LunaLux Viewer.app" "$PAYLOAD/Applications/"
cp -R "$STAGE/LunaLux Multiview.app" "$PAYLOAD/Applications/"
cp -R "$STAGE/LunaLux Sender.app" "$PAYLOAD/Applications/"
# lunalux-probe / lunalux-pattern only: developer convenience per the
# brief, not required for the operator path (which is the .apps above). lunalux / lunalux-viewer-dev CLIs stay tarball-only.
cp "$STAGE/bin/lunalux-probe" "$PAYLOAD/usr/local/bin/"
cp "$STAGE/bin/lunalux-pattern" "$PAYLOAD/usr/local/bin/"
chmod +x "$PAYLOAD/usr/local/bin/lunalux-probe" "$PAYLOAD/usr/local/bin/lunalux-pattern"

# The developer tarball, built from the same staged binaries the .pkg
# payload above just copied out of — this costs a few seconds of tar, not
# a second compile, so "keep it if it's free" (R-05) holds. Consumes and
# removes $STAGE; nothing below this line may read from it again.
lunalux_assemble_tarball "$STAGE" "dist/${PKG_NAME}.tar.gz"

echo "==> Building LunaLux Uninstall.app"
build_uninstall_app() {
    local app_dir="$1"
    local contents="$app_dir/Contents"
    mkdir -p "$contents/MacOS" "$contents/Resources"

    lunalux_build_icns "scripts/assets/icons/uninstall.png" "$contents/Resources/AppIcon.icns"

    cat >"$contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>LunaLux Uninstall</string>
    <key>CFBundleDisplayName</key>
    <string>LunaLux Uninstall</string>
    <key>CFBundleIdentifier</key>
    <string>org.lunalux.uninstall</string>
    <key>CFBundleExecutable</key>
    <string>LunaLux Uninstall</string>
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
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
</dict>
</plist>
PLIST

    # The actual removal logic lives in this plain shell script (easy to
    # read and test on its own), kept separate from the tiny launcher
    # below so the launcher's AppleScript quoting never has to embed a
    # multi-line command.
    cat >"$contents/Resources/do-uninstall.sh" <<'HELPER'
#!/bin/bash
# Removes exactly what LunaLux-<version>.pkg's payload and postinstall
# put in place (scripts/package.sh). Run as root, via the launcher below.
# Prints a human-readable result on stdout, which the launcher shows in a
# dialog — so what it reports is what it actually managed to do.
set -u

# Stop anything still running FIRST. Deleting a running binary on macOS
# does not stop it: the process holds the inode and keeps going. LunaLux
# is an app serving a local web page, so without this an uninstall
# leaves 127.0.0.1 still answering, the port still held, and capture
# possibly still live — while the dialog claims everything is gone.
#
# This is every executable the .pkg installs, which is what makes it the
# complete list: scripts/lib-build.sh's LUNALUX_SHIP_NAMES plus the .app
# bundle executables, and (R-41) 0.3's names for the engine, which an
# upgraded Mac may still be running. The NMOS node added since (port 7811)
# needs no entry of its own — it is served from inside the engine, not by
# a process of its own, so it goes when the engine does. SIGTERM first and
# only then SIGKILL, below, is what makes that going "cleanly": the node
# withdraws its Bonjour advertisement as its process exits, rather than
# leaving the network pointed at a machine that no longer answers.
#
# Names are matched whole (`pkill -x`). That is safe for the long ones
# even though the process table truncates a name to 16 characters —
# `lunalux-bench-app` shows in `ps` as `lunalux-bench-ap`, but pgrep/pkill
# match against the untruncated name and find it (checked on this machine
# against a running Bench).
LUNALUX_EXES=(lunalux-settings-app lunalux lunalux-viewer-dev lunalux-multiview lunalux-probe lunalux-pattern lunalux-bench-app lunalux-bench)
was_running=""
for exe in "${LUNALUX_EXES[@]}"; do
    if pkill -x "$exe" 2>/dev/null; then
        was_running="yes"
    fi
done
if [ -n "$was_running" ]; then
    # Give them a moment to exit on their own before insisting.
    sleep 2
    for exe in "${LUNALUX_EXES[@]}"; do
        pkill -9 -x "$exe" 2>/dev/null || true
    done
    sleep 1
fi

# Silenced as a block, not command by command. This script's stdout IS the
# operator's dialog, so anything a tool in here prints ends up quoted at
# them: `pkgutil --forget` announces "Forgot package 'org.lunalux.pkg' on
# '/'." on success, which duly appeared above the real result. Redirecting
# the whole block means a command added here later cannot reintroduce that,
# rather than relying on whoever adds it to remember.
#
# `keep-capture` (R-40) leaves the capture permission — the chmodbpf
# daemon and the access_bpf group — in place. The launcher passes it when
# a dev install (~/Applications/LunaLux) is on this Mac and the operator
# chose to keep it working: that install has no daemon of its own, and
# removing this one left it on the socket fallback losing 84 % of a
# 1080p60 at the 2026-09-26 bench day.
keep_capture=""
[ "${1:-}" = "keep-capture" ] && keep_capture="yes"
{
    rm -rf "/Applications/LunaLux.app" "/Applications/LunaLux Settings.app" \
        "/Applications/LunaLux Viewer.app" "/Applications/LunaLux Multiview.app" \
        "/Applications/LunaLux Sender.app" "/Applications/LunaLux Bench.app" \
        "/Applications/LunaLux Uninstall.app"
    rm -f /usr/local/bin/lunalux-probe /usr/local/bin/lunalux-pattern
    if [ -z "$keep_capture" ]; then
        launchctl bootout system /Library/LaunchDaemons/org.lunalux.chmodbpf.plist
        rm -f /Library/LaunchDaemons/org.lunalux.chmodbpf.plist
        dscl . -delete /Groups/access_bpf
    fi
    pkgutil --forget org.lunalux.pkg
} >/dev/null 2>&1

# Report what is actually true rather than asserting success. Anything
# listed here is a bug in this script, and the operator should see it
# instead of a dialog that says "fully removed" over the top of it.
#
# Kept to ONE line with no double quotes: the launcher interpolates this
# into an `osascript -e "display dialog \"...\""`, and an AppleScript
# string literal can hold neither a raw newline nor an unescaped quote.
add_leftover() { leftovers="${leftovers:+$leftovers; }$1"; }
leftovers=""
for path in "/Applications/LunaLux.app" "/Applications/LunaLux Settings.app" \
            "/Applications/LunaLux Viewer.app" "/Applications/LunaLux Multiview.app" \
            "/Applications/LunaLux Sender.app" "/Applications/LunaLux Bench.app" \
            /usr/local/bin/lunalux-probe /usr/local/bin/lunalux-pattern; do
    [ -e "$path" ] && add_leftover "$path"
done
for exe in "${LUNALUX_EXES[@]}"; do
    pgrep -x "$exe" >/dev/null 2>&1 && add_leftover "$exe (still running)"
done
if [ -z "$keep_capture" ]; then
    [ -e /Library/LaunchDaemons/org.lunalux.chmodbpf.plist ] &&
        add_leftover /Library/LaunchDaemons/org.lunalux.chmodbpf.plist
    if dscl . -read /Groups/access_bpf >/dev/null 2>&1; then
        add_leftover "the access_bpf group"
    fi
fi

if [ -n "$leftovers" ]; then
    printf 'LunaLux was mostly removed, but this is still here: %s' "$leftovers"
elif [ -n "$keep_capture" ]; then
    printf 'LunaLux has been removed. Capture permission was kept for your dev install.'
else
    printf 'LunaLux has been fully removed.'
fi
exit 0
HELPER
    chmod +x "$contents/Resources/do-uninstall.sh"

    # Double-clicked from Applications, so it must ask for the password
    # itself rather than assume a Terminal: `do shell script … with
    # administrator privileges` pops the native macOS auth dialog — no
    # Terminal, no sudo typed by hand, matching R-05's "no terminal at
    # any point" all the way through to removal.
    #
    # This is a Resource, not the bundle's executable — which is where it
    # used to be, and is exactly what R-21 was about. See the launcher
    # below.
    cat >"$contents/Resources/run-uninstall.sh" <<'RUNNER'
#!/bin/bash
set -u
HELPER="$(cd "$(dirname "$0")" && pwd)/do-uninstall.sh"

# `do shell script` hands back the helper's stdout, and the helper reports
# what it actually achieved rather than assuming. Show that, so a partial
# uninstall never hides behind a dialog claiming success.
PROMPT="LunaLux Uninstall needs your password. It will quit LunaLux if it is running, then remove the apps, tools, capture-permission group, and LaunchDaemon it installed, and any wall set to open at login."
MODE=""

# R-40: a dev install (scripts/dev-update.sh) has no capture permission of
# its own — it uses this one. Say so before removing it, and keep it by
# default: the uninstall that silently took it away cost a bench day an
# OBS source on the socket fallback.
DEV="$HOME/Applications/LunaLux"
if [ -d "$DEV" ]; then
    if CHOICE="$(osascript -e "button returned of (display dialog \"Your dev install at ~/Applications/LunaLux uses this capture permission.\n\nRemove it, and your dev install will lose capture access.\" with title \"LunaLux Uninstall\" buttons {\"Cancel\", \"Remove it too\", \"Keep it\"} default button \"Keep it\" cancel button \"Cancel\" with icon caution)")"; then
        if [ "$CHOICE" = "Keep it" ]; then
            MODE=" keep-capture"
            PROMPT="LunaLux Uninstall needs your password. It will quit LunaLux if it is running, then remove the apps and tools it installed. Capture permission stays, for your dev install."
        fi
    else
        osascript -e 'display dialog "Uninstall was cancelled." with title "LunaLux Uninstall" buttons {"OK"} default button 1'
        exit 0
    fi
fi

# MV-10: a wall set to open at login is a LaunchAgent in this user's own
# Library, pointing at the Multiview app this removes — left behind, it
# would fail quietly at every login. Only the ones pointing at *this*
# install go; a dev install's walls (~/Applications/LunaLux) keep theirs.
remove_login_items() {
    for item in "$HOME"/Library/LaunchAgents/org.lunalux.multiview.*.plist; do
        [ -f "$item" ] || continue
        if grep -q "<string>/Applications/LunaLux Multiview.app/" "$item"; then
            rm -f "$item"
        fi
    done
}

if RESULT="$(osascript -e "do shell script \"/bin/bash '$HELPER'$MODE\" with administrator privileges with prompt \"$PROMPT\"")"; then
    remove_login_items
    [ -n "$RESULT" ] || RESULT="LunaLux has been removed."
    osascript -e "display dialog \"$RESULT\" with title \"LunaLux Uninstall\" buttons {\"OK\"} default button 1"
else
    osascript -e 'display dialog "Uninstall was cancelled." with title "LunaLux Uninstall" buttons {"OK"} default button 1'
fi
RUNNER
    chmod +x "$contents/Resources/run-uninstall.sh"

    # The bundle's CFBundleExecutable, and the only compiled thing in this
    # app: a launcher whose entire job is to exec the shell script above.
    #
    # R-21: it has to be compiled. LaunchServices decides what architecture
    # an app is by reading the Mach-O header of CFBundleExecutable. When
    # that file is a shell script there is no header to read, LS falls back
    # to x86_64, and on an Apple Silicon Mac with no Rosetta installed it
    # refuses to launch the app at all — the uninstaller, of all things:
    #
    #   CoreServicesUIAgent  LAUNCH: User preference exists for x86_64 but
    #                        runtime support is not installed.
    #   CoreServicesUIAgent  LAUNCH: Launch failure with -10669
    #
    # This is a different mechanism from the .pkg's own Rosetta prompt that
    # hostArchitectures fixed in v0.1.4 (see distribution.xml below): that
    # one is the Installer deciding about the *package*, this one is
    # LaunchServices deciding about an *app bundle*, and fixing the first
    # did nothing for the second. Measured on a Rosetta-less Mac with four
    # otherwise identical bundles: script executable fails with -10669;
    # script executable plus LSRequiresNativeExecution still fails; script
    # executable plus `LSArchitecturePriority = (arm64)` launches; a
    # compiled arm64 executable launches and is the only one of the four
    # that LS records as `platform: native` / `slices: arm64` rather than
    # `platform: #` with no slices at all. The compiled launcher is what
    # ships because it removes the guess instead of overriding it — the
    # same shape as every other .app here, and nothing for a future macOS
    # to change its mind about.
    #
    # The removal logic stays where it was, in a plain shell script.
    local launcher_dir
    launcher_dir="$(mktemp -d)"
    cat >"$launcher_dir/launcher.c" <<'LAUNCHER'
#include <mach-o/dyld.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

/* Contents/MacOS/<exe> -> Contents/Resources/run-uninstall.sh. Derived
   from this binary's own path rather than argv[0] or a working directory,
   neither of which LaunchServices promises anything useful about. */
int main(void)
{
    char exe[4096];
    uint32_t size = (uint32_t)sizeof exe;
    if (_NSGetExecutablePath(exe, &size) != 0) {
        fprintf(stderr, "LunaLux Uninstall: could not find my own path\n");
        return 1;
    }

    char *slash = strrchr(exe, '/');
    if (slash == NULL) {
        fprintf(stderr, "LunaLux Uninstall: my own path has no directory\n");
        return 1;
    }
    *slash = '\0';

    char script[4096];
    int written = snprintf(script, sizeof script,
                           "%s/../Resources/run-uninstall.sh", exe);
    if (written < 0 || (size_t)written >= sizeof script) {
        fprintf(stderr, "LunaLux Uninstall: my own path is too long\n");
        return 1;
    }

    execl("/bin/bash", "/bin/bash", script, (char *)NULL);
    perror("LunaLux Uninstall: could not run the uninstall script");
    return 1;
}
LAUNCHER
    clang -arch arm64 -O2 -Wall -Werror \
        -mmacosx-version-min="$MACOSX_DEPLOYMENT_TARGET" \
        -o "$contents/MacOS/LunaLux Uninstall" "$launcher_dir/launcher.c"
    rm -rf "$launcher_dir"

    # The check that would have caught R-21 at build time. A launcher that
    # is not an arm64 Mach-O is the bug, and it is invisible on any Mac
    # that happens to have Rosetta installed — which is why it shipped.
    local launcher="$contents/MacOS/LunaLux Uninstall" archs minos
    archs="$(lipo -archs "$launcher" 2>/dev/null || true)"
    if [ "$archs" != "arm64" ]; then
        echo "error: uninstaller launcher reports archs '$archs', expected arm64" >&2
        echo "       (LaunchServices reads this to decide the app is native)" >&2
        exit 1
    fi
    minos=$(otool -l "$launcher" | awk '/minos/ { print $2; exit }')
    if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
        echo "error: uninstaller launcher reports minos=$minos, expected $MACOSX_DEPLOYMENT_TARGET" >&2
        exit 1
    fi
    echo "  LunaLux Uninstall.app: launcher $archs, minos $minos OK"

    # Executable first, then the assembled bundle — codesign seals
    # Resources at sign time, and Gatekeeper checks the .app as a whole.
    lunalux_sign "$launcher" "$app_dir"
}
build_uninstall_app "$PAYLOAD/Applications/LunaLux Uninstall.app"

echo "==> Writing postinstall (BPF capture permission)"
mkdir -p "$SCRIPTS_DIR"
# setup-macos-bpf-capture.sh's logic moved in rather than shelled out to
# (R-05: a postinstall script running the standalone script would still
# be "a script the operator has to trust ran", when the point of a .pkg
# postinstall is that it's just part of the install already authorised).
# The one difference from that script: no SUDO_USER exists inside a pkg
# install, so the target account is read from the console session instead
# — the same technique Wireshark's own ChmodBPF installer uses.
cat >"$SCRIPTS_DIR/postinstall" <<'POSTINSTALL'
#!/bin/bash
# Deliberately NOT `set -e`. By the time a postinstall runs, the payload is
# already on disk: Bench and Viewer are in /Applications and work right now
# for ordinary rates, because ADR 0012 needs BPF only above ~127k pkt/s.
# Exiting non-zero here would make macOS report "The installation failed"
# to someone whose installation in fact succeeded and is usable — the worst
# possible outcome for the one requirement this whole task exists to meet.
# So: attempt every permission step, say plainly what did not work, and
# always exit 0. A degraded install is not a failed install.
set -u

TARGET_USER="$(stat -f "%Su" /dev/console 2>/dev/null || echo "")"

# R-41: 0.3's engine was LunaLux Bench.app. An upgrade installs LunaLux.app
# beside it and leaves it there, still holding the port and still in
# Spotlight. Stop it (SIGTERM: it leaves the registry and stops its clock)
# and take it away.
OLD_ENGINE="/Applications/LunaLux Bench.app"
if [ -d "$OLD_ENGINE" ]; then
    pkill -f "$OLD_ENGINE/Contents/MacOS/" 2>/dev/null && sleep 2
    pkill -9 -f "$OLD_ENGINE/Contents/MacOS/" 2>/dev/null
    rm -rf "$OLD_ENGINE"
    echo "Removed LunaLux Bench.app: it is LunaLux.app from 0.4."
fi

# /dev/console belongs to root when nobody is logged in graphically — at
# the login window, or during an `installer`-over-SSH or MDM push. Adding
# root to access_bpf would "succeed" and grant the operator nothing, so
# say so instead of installing a silent placebo.
if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = "root" ]; then
    echo "No console user is logged in, so there is no account to grant capture"
    echo "permission to. The LaunchDaemon below is still installed and will do"
    echo "its half at every boot. To finish the grant, run this once as the"
    echo "account that will use LunaLux:"
    echo "    sudo dseditgroup -o edit -a \"\$USER\" -t user access_bpf"
    TARGET_USER=""
else
    echo "Creating access_bpf group (if missing) and adding ${TARGET_USER}..."
    # Only when missing: `dseditgroup -o create` on an existing group asks
    # "overwrite, y or n" on stdin, so a second install would stop on a
    # prompt nobody can see (R-42 fixed the setup script; R-44, this).
    if ! dscl . -read /Groups/access_bpf >/dev/null 2>&1; then
        dseditgroup -o create access_bpf
    fi
    if ! dseditgroup -o edit -a "${TARGET_USER}" -t user access_bpf; then
        echo "Could not add ${TARGET_USER} to access_bpf (a managed Mac may"
        echo "forbid this). LunaLux is installed and works at ordinary rates;"
        echo "high-rate capture will fall back to the socket path."
    fi
    # So an app already running sees the new membership (R-46).
    dsmemberutil flushcache 2>/dev/null || true
fi

echo "Installing LaunchDaemon to provision the BPF devices at every boot..."
POSTINSTALL
# R-40: the daemon, and provisioning now, are setup-macos-bpf-capture.sh's
# own block, copied in at build time — one definition of what boot runs,
# so the .pkg and the dev install can never provision differently.
DAEMON_BLOCK="$(sed -n '/^# >>> chmodbpf daemon$/,/^# <<< chmodbpf daemon$/p' \
    scripts/setup-macos-bpf-capture.sh)"
if ! grep -q "/dev/bpf\$i" <<<"$DAEMON_BLOCK"; then
    echo "error: could not find the chmodbpf daemon block in setup-macos-bpf-capture.sh" >&2
    exit 1
fi
printf '%s\n' "$DAEMON_BLOCK" >>"$SCRIPTS_DIR/postinstall"
cat >>"$SCRIPTS_DIR/postinstall" <<'POSTINSTALL'

if [ -n "$TARGET_USER" ]; then
    echo "Done. ${TARGET_USER} is in access_bpf and /dev/bpf0-31 are group-accessible."
    echo "Capture buffer ceiling: $(( $(sysctl -n debug.bpf_maxbufsize) / 1024 / 1024 )) MiB, raised at every boot."
    echo "Log out and back in for the new group membership to take effect."
else
    echo "Done, except for the per-account grant noted above."
fi
# Always succeed: see the note at the top of this script.
exit 0
POSTINSTALL
chmod +x "$SCRIPTS_DIR/postinstall"

echo "==> Writing welcome/readme panes"
mkdir -p "$RESOURCES_DIR"
cat >"$RESOURCES_DIR/welcome.html" <<HTML
<html><head><meta charset="utf-8"></head>
<body style="font-family: -apple-system, Helvetica, sans-serif; font-size: 13px;">
<p><b>LunaLux 2110</b> sends, receives, and inspects broadcast video
streams on this Mac.</p>
<p>This installer adds:</p>
<ul>
<li><b>LunaLux Settings</b>, <b>LunaLux Viewer</b>, <b>LunaLux Multiview</b> and <b>LunaLux Sender</b>, in Applications</li>
<li><b>LunaLux</b> itself, which runs in the menu bar</li>
<li>Two command-line tools, in /usr/local/bin</li>
<li>One-time permission to capture packets &mdash; needed for full-rate video</li>
</ul>
<p>You'll be asked for your password once. It covers all of the above,
including the permission step.</p>
</body></html>
HTML
cat >"$RESOURCES_DIR/readme.html" <<HTML
<html><head><meta charset="utf-8"></head>
<body style="font-family: -apple-system, Helvetica, sans-serif; font-size: 13px;">
<p>After installing:</p>
<ul>
<li>Open <b>LunaLux Settings</b> from Applications. LunaLux starts with it,
and stays in the menu bar when you close Settings.</li>
<li>Open <b>LunaLux Viewer</b> to watch one.</li>
<li>Open <b>LunaLux Multiview</b> for a wall of them. Its menu is &#8984;, &mdash; Settings is in there.</li>
<li>Open <b>LunaLux Sender</b> to send a test pattern.</li>
</ul>
<p>No Terminal needed for any of them.</p>
<p>To remove everything &mdash; the apps, the command-line tools, and the
capture permission &mdash; open <b>LunaLux Uninstall</b>, also in
Applications.</p>
</body></html>
HTML

echo "==> pkgbuild"
pkgbuild --root "$PAYLOAD" \
    --identifier "$PKG_ID" \
    --version "$BUNDLE_VERSION" \
    --install-location / \
    --scripts "$SCRIPTS_DIR" \
    "$COMPONENT_PKG"

echo "==> productbuild"
cat >"$DIST_XML" <<XML
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="1">
    <title>LunaLux 2110</title>
    <organization>org.lunalux</organization>
    <domains enable_localSystem="true"/>
    <!--
      hostArchitectures is not optional on Apple Silicon. Without it the
      Installer assumes a distribution package might host x86_64 scripts or
      plugins, and prompts a clean arm64 Mac to install Rosetta before it
      will open the .pkg at all — for a payload that contains no Intel code
      whatsoever (lib-build.sh refuses to run anywhere but arm64, and
      verifies minos on every binary it stages). A Mac that already had
      Rosetta installed never showed the prompt, which is what made this
      look machine-specific rather than like something we emit.

      Declaring arm64 alone is the honest answer while this project is
      Apple-Silicon-only. If an Intel or universal build ever ships, this
      becomes "arm64,x86_64" and not before.
    -->
    <options customize="never" require-scripts="true" rootVolumeOnly="true"
             hostArchitectures="arm64"/>
    <welcome file="welcome.html" mime-type="text/html"/>
    <readme file="readme.html" mime-type="text/html"/>
    <choices-outline>
        <line choice="default">
            <line choice="${PKG_ID}"/>
        </line>
    </choices-outline>
    <choice id="default"/>
    <choice id="${PKG_ID}" visible="false">
        <pkg-ref id="${PKG_ID}"/>
    </choice>
    <pkg-ref id="${PKG_ID}" version="${BUNDLE_VERSION}" onConclusion="none">component.pkg</pkg-ref>
</installer-gui-script>
XML

productbuild --distribution "$DIST_XML" \
    --package-path dist \
    --resources "$RESOURCES_DIR" \
    "$OUT_PKG"

rm -rf "$PAYLOAD" "$SCRIPTS_DIR" "$RESOURCES_DIR" "$COMPONENT_PKG" "$DIST_XML"

echo "==> Built $OUT_PKG"
shasum -a 256 "$OUT_PKG"
