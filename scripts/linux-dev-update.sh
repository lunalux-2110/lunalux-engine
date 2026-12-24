#!/bin/bash
# Dev-channel updater for a build-from-source box: one command; sudo only
# to grant the receive capabilities the .deb grants (LX-09) and raise the
# receive-buffer ceiling its 60-lunalux.conf sets (LX-13).
#
#   bash scripts/linux-dev-update.sh           # pull, build, install, grant capabilities
#   bash scripts/linux-dev-update.sh setup     # say what this machine needs, change nothing
#   bash scripts/linux-dev-update.sh --no-pull # build and install what is already here
#   bash scripts/linux-dev-update.sh --no-caps # ...and do not ask sudo for capabilities
#
# This is `dev-update.sh`'s counterpart, and it exists for the same reason:
# so nobody hand-rolls the update loop on a dev machine ever again. It keeps
# every one of that script's promises and changes only the mechanism.
#
#  - **No sudo, except to grant capabilities: without a password where
#    sudoers allows it, and otherwise only when asked for at a terminal.** Binaries go to ~/.local/bin, which Ubuntu's own
#    ~/.profile already puts on PATH. The one exception is LX-09's: the
#    receiving binaries need `cap_sys_nice` for SCHED_FIFO (and the engine its
#    PTP capabilities), exactly as the .deb's postinst grants them, and a
#    file capability needs root. Every install replaces the files, which
#    erases their capabilities, so the grant runs after every install —
#    through `sudo -n` first (LX-14: a box whose sudoers allows `setcap`
#    and `sysctl` without a password is granted over ssh too), then
#    through `sudo` when this runs in a terminal a person can answer, and
#    as a printed line for them to run when it does not (an ssh one-shot).
#    `--no-caps` skips it. Without the capabilities everything still runs,
#    at ordinary priority. The same sudo step installs the .deb's
#    60-lunalux.conf as /etc/sysctl.d/60-lunalux.conf when the running
#    net.core.rmem_max is below it (LX-13), and `setup` reports the ceiling.
#    It also pins the media NIC's receive interrupts to CPUs of their own,
#    at once and at every boot, as the .deb does (LX-16:
#    scripts/deb/lunalux-receive-cpus install), when that is not done yet;
#    `setup` says where they are. The launchers and icons go to
#    ~/.local/share/applications and ~/.local/share/icons (LX-05), so
#    Settings, Viewer, Multiview and Sender are in the app grid with the
#    Mac's icons.
#  - **The engine runs as the .deb's does (LX-07)**: a systemd user service,
#    ~/.config/systemd/user/lunalux.service, tied to the desktop
#    session so the viewers it opens have a screen. Each update restarts it
#    on the new build when the desktop is up, and replaces an engine started
#    any other way (over ssh, from a terminal). The Settings launcher starts
#    the service and opens the page. Uninstall is `rm` of those files and
#    `systemctl --user disable --now lunalux.service`. (R-41: it was
#    lunalux-bench.service, and the engine lunalux-bench, before 0.4; an
#    update takes the old unit away and leaves `lunalux-bench` as a script
#    that says so and runs `lunalux`, for one release.)
#  - **No release tarball**, because there is none for Linux: the Mac
#    updates *to* a build, and this box updates *by* building. That is the
#    whole difference. `gh` is not required (though it is used to clone if
#    it is there); the update is a `git pull`.
#  - **It keeps the box to one layout (LX-08)**: the checkout is
#    ~/lunalux/engine and codec plugins are in ~/.local/share/lunalux/codecs
#    — docs/linux-dev-box.md, and scripts/lib-linux-layout.sh for the code.
#    A box set up before that is moved over on its next update: a checkout
#    at ~/lunalux-engine is renamed to ~/lunalux/engine (its target/ goes
#    with it; the first build after the move recompiles the workspace's own
#    crates), and a plugin in the Mac's ~/Library/Application Support/
#    LunaLux/codecs, where Linux builds looked until LX-08, is moved after
#    the new binaries are installed, so no build ever looks in an empty
#    folder. `linux-tidy.sh` reports anything else out of place.
#  - **It does not touch capture permission.** There is nothing to touch:
#    Linux receives over ordinary UDP sockets, so there is no /dev/bpf, no
#    LaunchDaemon and no group to join. The macOS BPF ceremony has no
#    Linux half.
#
# Needs, on a vanilla Ubuntu box: `git`, a C toolchain for the linker,
# rustup, and `libavahi-compat-libdnssd-dev` for network discovery (LX-04
# — it is the Bonjour-compatible face of Avahi, the same dns_sd.h macOS
# ships, and `crates/lunalux-nmos/build.rs` refuses the build by name
# without it). `setup` names whichever of those is missing and the one apt
# line that installs it — printed for a human to run, never run for them,
# since apt is the one thing here that would want a password.
set -euo pipefail

# rustup puts cargo in ~/.cargo/bin and adds it to ~/.profile, which a
# non-login `ssh host 'command'` never sources. That is how a box that
# plainly has cargo reports "cargo: not found", and it has cost this
# project a diagnosis more than once.
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

# The layout (LX-08), from the file beside this one. A copy of this script
# run on its own, to make the first clone, gets the same two answers
# inline.
LAYOUT_LIB="$(dirname "${BASH_SOURCE[0]}")/lib-linux-layout.sh"
if [ -f "$LAYOUT_LIB" ]; then
    # shellcheck source=scripts/lib-linux-layout.sh
    source "$LAYOUT_LIB"
else
    LAYOUT_ENGINE="$HOME/lunalux/engine"
    LAYOUT_CODECS="$HOME/.local/share/lunalux/codecs"
    LEGACY_ENGINE="$HOME/lunalux-engine"
    LEGACY_CODECS="$HOME/Library/Application Support/LunaLux/codecs"
fi

REPO_URL="${LUNALUX_REPO_URL:-https://github.com/lunalux-2110/lunalux-engine.git}"
CHECKOUT="${LUNALUX_CHECKOUT:-$LAYOUT_ENGINE}"
BIN_DIR="${LUNALUX_BIN_DIR:-$HOME/.local/bin}"
# LX-13: the receive-buffer ceiling scripts/deb/60-lunalux.conf sets.
RECEIVE_CEILING=16777216

# LX-16: whether this checkout's lunalux-receive-cpus is the one pinning
# this box's receive interrupts at boot (installed by its `install`).
receive_cpus_installed() {
    cmp -s "$CHECKOUT/scripts/deb/lunalux-receive-cpus" /usr/local/bin/lunalux-receive-cpus &&
        [ "$(systemctl is-enabled lunalux-receive-cpus.service 2>/dev/null)" = enabled ]
}

# Every CLI this workspace produces except `lunalux-app`, which is the
# macOS .app bundle's menu-bar wrapper and means nothing here.
BINARIES=(viewer-dev lunalux-probe lunalux-pattern lunalux-multiview lunalux lunalux-ptpwatch lunalux-timelab)

# The name a binary is installed under, when that is not the name cargo
# gives it. The viewer ships as `lunalux-viewer-dev`, the same name as
# the Mac release's `bin/` and `LunaLux Viewer.app`. That is also the
# name the engine looks for beside itself when Watch opens a viewer.
# Installed as `viewer-dev`, the engine on this box could never find it
# (LX-05).
# `viewer-dev` stays as a link to it, for the scripts and hands that
# type the dev name.
installed_name() {
    case "$1" in
        viewer-dev) echo lunalux-viewer-dev ;;
        *) echo "$1" ;;
    esac
}

APPS_DIR="${LUNALUX_APPS_DIR:-$HOME/.local/share/applications}"
ICONS_DIR="${LUNALUX_ICONS_DIR:-$HOME/.local/share/icons}"
UNIT_DIR="${LUNALUX_UNIT_DIR:-$HOME/.config/systemd/user}"
UNIT=lunalux.service
# R-41: the unit's name before 0.4, taken away by an update.
OLD_UNIT=lunalux-bench.service

say() { printf '%s\n' "$*"; }
die() { printf 'linux-dev-update: %s\n' "$*" >&2; exit 1; }

# ------------------------------------------------------------------ layout

# LX-08: a checkout from before the layout, to move. Only when the checkout
# is the default one: a $LUNALUX_CHECKOUT is somebody's deliberate choice.
legacy_checkout_to_move() {
    [ -z "${LUNALUX_CHECKOUT:-}" ] && [ ! -e "$CHECKOUT" ] && [ -d "$LEGACY_ENGINE/.git" ]
}

# Plugins in the Mac's folder, where a Linux build looked until LX-08.
legacy_codecs() {
    local plugin
    [ -d "$LEGACY_CODECS" ] || return 0
    for plugin in "$LEGACY_CODECS"/*.so; do
        [ -f "$plugin" ] && printf '%s\n' "$plugin"
    done
    return 0
}

move_legacy_codecs() {
    local plugin name
    while read -r plugin; do
        [ -n "$plugin" ] || continue
        name=$(basename "$plugin")
        mkdir -p "$LAYOUT_CODECS"
        if [ -e "$LAYOUT_CODECS/$name" ] && ! cmp -s "$plugin" "$LAYOUT_CODECS/$name"; then
            say "    $name is in both folders and they differ; left both (compare them, then remove one)"
            continue
        fi
        mv -f "$plugin" "$LAYOUT_CODECS/$name"
        say "    $name -> $LAYOUT_CODECS"
    done < <(legacy_codecs)
    # The Mac folders, now empty, as far up as nothing else is in them.
    rmdir "$LEGACY_CODECS" "$(dirname "$LEGACY_CODECS")" \
          "$HOME/Library/Application Support" "$HOME/Library" 2>/dev/null || true
}

# ------------------------------------------------------------ prerequisites

missing_tools() {
    local missing=()
    command -v git >/dev/null 2>&1 || missing+=(git)
    # `cc` is the linker rustc shells out to. Its absence is the single
    # most common vanilla-Ubuntu failure, and rustc's own error for it
    # ("linker `cc` not found") is further from the fix than this is.
    command -v cc >/dev/null 2>&1 || missing+=(build-essential)
    # LX-04: the DNS-SD library LunaLux links for NMOS discovery. The
    # unversioned .so is the development symlink, so its presence is the
    # -dev package's presence — which is exactly what the nmos build
    # script looks for before it refuses. Checked here so the refusal is
    # something a box hears at `setup` rather than eight minutes into a
    # cold build.
    dnssd_library_present || missing+=(libavahi-compat-libdnssd-dev)
    printf '%s\n' "${missing[@]}"
}

# The same question `crates/lunalux-nmos/build.rs` asks, asked the same
# way: is there a `libdns_sd.so` to link? Not `pkg-config --exists`, which
# answers for the .pc file and would say yes on a box whose library has
# gone — the file is the thing the linker will reach for.
dnssd_library_present() {
    local directory hint
    hint=$(pkg-config --libs-only-L --silence-errors avahi-compat-libdns_sd 2>/dev/null)
    hint=${hint#-L}
    for directory in ${hint:+"$hint"} \
                     "/usr/lib/$(uname -m)-linux-gnu" /usr/local/lib /usr/lib; do
        [ -f "$directory/libdns_sd.so" ] && return 0
    done
    return 1
}

check_prereqs() {
    local missing
    mapfile -t missing < <(missing_tools)
    # mapfile on empty input still yields one empty element.
    if [ "${#missing[@]}" -gt 0 ] && [ -n "${missing[0]}" ]; then
        say "Missing: ${missing[*]}"
        say "  sudo apt install ${missing[*]}"
        say ""
        return 1
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        say "Missing: rustup (cargo is not on PATH)"
        say "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
        say "  ...then open a new shell, or: source \$HOME/.cargo/env"
        say ""
        return 1
    fi
    return 0
}

# ------------------------------------------------------------------- setup

if [ "${1:-}" = "setup" ]; then
    say "linux-dev-update builds $CHECKOUT and installs its binaries to $BIN_DIR."
    say ""
    if check_prereqs; then
        say "Prerequisites: all present ($(cargo --version))."
        say ""
    fi
    # R-43: optional. Without it LunaLux Settings opens in the browser.
    if ! python3 -c 'import gi; gi.require_version("WebKit", "6.0"); gi.require_version("Gtk", "4.0"); from gi.repository import WebKit' 2>/dev/null; then
        say "Optional: LunaLux Settings opens in the browser on this box, not a window of its own."
        say "  sudo apt install python3-gi gir1.2-gtk-4.0 gir1.2-webkit-6.0"
        say ""
    fi
    if dnssd_library_present; then
        if systemctl is-active --quiet avahi-daemon 2>/dev/null; then
            say "Discovery: libdns_sd linked, avahi-daemon running — this box is an NMOS node."
        else
            say "Discovery: libdns_sd is here, but avahi-daemon is not running."
            say "  sudo systemctl enable --now avahi-daemon"
            say "  Without it LunaLux builds and receives, but finds nothing and is found by nothing."
        fi
    else
        say "Discovery: no libdns_sd — the build will stop and say so."
        say "  It is what LunaLux links to find devices on the network and to be found."
        say "  Build without it (devices named by address only): LUNALUX_NO_DNSSD=1"
    fi
    say ""
    # LX-06: the operator .deb on the same box. The two share no file
    # (/usr against ~/.local), but three things a person would notice do
    # meet, and this is where a dev box hears about them.
    if [ "$(dpkg-query -W -f='${Status}' lunalux 2>/dev/null)" = "install ok installed" ]; then
        say "Operator .deb: lunalux $(dpkg-query -W -f='${Version}' lunalux) is installed too, in /usr/bin."
        say "  In a terminal, your $BIN_DIR copies come first on PATH."
        say "  In the app grid, your launchers replace the packaged ones of the same name."
        say "  LunaLux: your $UNIT_DIR/$UNIT replaces the package's for this account,"
        say "  so the LunaLux that starts at login is yours."
        say ""
    fi
    if legacy_checkout_to_move; then
        say "Checkout: $LEGACY_ENGINE — the next update moves it to $CHECKOUT (LX-08)."
    elif [ -d "$CHECKOUT/.git" ]; then
        say "Checkout: $CHECKOUT (on $(git -C "$CHECKOUT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo '?'))"
    else
        say "Checkout: none yet — the first run clones $REPO_URL into $CHECKOUT."
        say "  The repository is private, so git needs credentials once:"
        say "  either 'gh auth login' (this script will use gh to clone), or an SSH key on the account."
    fi
    case ":$PATH:" in
        *":$BIN_DIR:"*) say "PATH: $BIN_DIR is on it." ;;
        *) say "PATH: $BIN_DIR is NOT on it. Ubuntu's ~/.profile adds it when the directory"
           say "      exists at login, so this fixes itself after the first install + re-login."
           say "      For this shell: export PATH=\"$BIN_DIR:\$PATH\"" ;;
    esac
    if [ -n "$(legacy_codecs)" ]; then
        say "Codecs: in $LEGACY_CODECS, the Mac's folder;"
        say "  the next update moves them to $LAYOUT_CODECS, where Linux builds look now (LX-08)."
    elif compgen -G "$LAYOUT_CODECS/*.so" >/dev/null; then
        say "Codecs: $(cd "$LAYOUT_CODECS" && echo *.so) in $LAYOUT_CODECS"
    else
        say "Codecs: none in $LAYOUT_CODECS — compressed streams are received but not decoded."
    fi
    say ""
    say "Installed now:"
    for b in "${BINARIES[@]}"; do
        b=$(installed_name "$b")
        if [ -x "$BIN_DIR/$b" ]; then
            caps=$(/usr/sbin/getcap "$BIN_DIR/$b" 2>/dev/null | sed 's/^[^ ]* //')
            say "  $b  $("$BIN_DIR/$b" --version 2>/dev/null | head -1 || echo '?')${caps:+  [$caps]}"
        else
            say "  $b  (not installed)"
        fi
    done
    for app in settings viewer multiview sender; do
        name="LunaLux ${app^}"
        if [ -f "$APPS_DIR/org.lunalux.$app.desktop" ]; then
            say "  $name in the app grid ($APPS_DIR)"
        else
            say "  $name in the app grid  (not installed)"
        fi
    done
    ceiling=$(sysctl -n net.core.rmem_max 2>/dev/null || echo 0)
    if [ "$ceiling" -ge "$RECEIVE_CEILING" ]; then
        say "  Receive-buffer ceiling: $((ceiling / 1048576)) MB"
    else
        say "  Receive-buffer ceiling: $((ceiling / 1024)) KB  (LX-13 wants $((RECEIVE_CEILING / 1048576)) MB; the next update asks sudo to raise it)"
    fi
    # LX-16: where the media network's receive interrupts run, and so which
    # CPUs LunaLux's receivers keep off.
    if [ -f "$CHECKOUT/scripts/deb/lunalux-receive-cpus" ]; then
        bash "$CHECKOUT/scripts/deb/lunalux-receive-cpus" show 2>/dev/null | sed 's/^/  /'
        if ! receive_cpus_installed; then
            say "    (the next update asks sudo to pin them, at once and at every boot)"
        fi
    fi
    if [ -f "$UNIT_DIR/$UNIT" ] && [ ! -L "$UNIT_DIR/$UNIT" ]; then
        say "  LunaLux service: $UNIT_DIR/$UNIT ($(systemctl --user is-active "$UNIT" 2>/dev/null || echo unknown))"
    else
        say "  LunaLux service  (not installed)"
    fi
    if [ -f "$UNIT_DIR/$OLD_UNIT" ] && [ ! -L "$UNIT_DIR/$OLD_UNIT" ]; then
        say "  $UNIT_DIR/$OLD_UNIT: 0.3's name for it; the next update takes it away (R-41)."
    fi
    headless_unit="lunalux-headless@$(id -un).service"
    if [ "$(systemctl is-enabled "$headless_unit" 2>/dev/null)" = enabled ]; then
        say "  Headless: on ($(systemctl is-active "$headless_unit" 2>/dev/null)) - sudo lunalux-headless off to stop"
    fi
    say ""
    say "Nothing was changed. Run without 'setup' to update."
    exit 0
fi

PULL=1
CAPS=1
for arg in "$@"; do
    case "$arg" in
        --no-pull) PULL=0 ;;
        --no-caps) CAPS=0 ;;
    esac
done

check_prereqs || die "install the prerequisites above and run this again"

# ------------------------------------------------------------ clone or pull

if legacy_checkout_to_move; then
    # A rename within one filesystem: instant, and anything running from
    # the old path (this script, even) keeps the files it has open.
    say "==> moving $LEGACY_ENGINE to $CHECKOUT (LX-08's layout)"
    mkdir -p "$(dirname "$CHECKOUT")"
    mv "$LEGACY_ENGINE" "$CHECKOUT"
fi

if [ ! -d "$CHECKOUT/.git" ]; then
    [ -e "$CHECKOUT" ] && die "$CHECKOUT exists but is not a git checkout; move it aside"
    say "==> cloning into $CHECKOUT"
    if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
        gh repo clone lunalux-2110/lunalux-engine "$CHECKOUT"
    else
        git clone "$REPO_URL" "$CHECKOUT"
    fi
elif [ "$PULL" = 1 ]; then
    say "==> updating $CHECKOUT"
    # Refuse rather than clobber: a session may have left work here, and
    # silently stashing someone's uncommitted diff is not this script's
    # decision to make.
    if ! git -C "$CHECKOUT" diff --quiet || ! git -C "$CHECKOUT" diff --cached --quiet; then
        die "$CHECKOUT has uncommitted changes — commit them, or re-run with --no-pull to build as-is"
    fi
    git -C "$CHECKOUT" pull --ff-only
else
    say "==> building $CHECKOUT as it stands (--no-pull)"
fi

BRANCH=$(git -C "$CHECKOUT" rev-parse --abbrev-ref HEAD)
COMMIT=$(git -C "$CHECKOUT" rev-parse --short HEAD)
say "==> $BRANCH at $COMMIT"

# ------------------------------------------------------------------- build

say "==> building (release)"
# Unbuffered and streamed rather than captured: a cold build here is
# minutes long, and a silent minute reads as a hang.
( cd "$CHECKOUT" && cargo build --release "${BINARIES[@]/#/--bin=}" )

# ----------------------------------------------------------------- install

mkdir -p "$BIN_DIR"
say "==> installing to $BIN_DIR"
for b in "${BINARIES[@]}"; do
    src="$CHECKOUT/target/release/$b"
    [ -x "$src" ] || die "built, but $src is missing"
    name=$(installed_name "$b")
    # Install via a temporary name and rename: `cp` over a running binary
    # is ETXTBSY, and a rename swaps the directory entry while anything
    # already running keeps the inode it started with.
    cp "$src" "$BIN_DIR/.$name.new"
    chmod +x "$BIN_DIR/.$name.new"
    mv -f "$BIN_DIR/.$name.new" "$BIN_DIR/$name"
    if [ "$name" != "$b" ]; then
        # The dev name, as a link. Made under a temporary name and renamed
        # over for the same reason: an earlier install left a real binary
        # at this path, possibly still running.
        ln -sfn "$name" "$BIN_DIR/.$b.new"
        mv -f "$BIN_DIR/.$b.new" "$BIN_DIR/$b"
        say "    $name  (and $b, a link to it)"
    else
        say "    $name"
    fi
done
# R-41: the engine's 0.3 name, for one release, as a script that says so
# and runs `lunalux`. Renamed over whatever is there: an earlier install
# left the 0.3 engine binary at this path, possibly still running.
cp "$CHECKOUT/scripts/assets/aliases/lunalux-bench" "$BIN_DIR/.lunalux-bench.new"
chmod +x "$BIN_DIR/.lunalux-bench.new"
mv -f "$BIN_DIR/.lunalux-bench.new" "$BIN_DIR/lunalux-bench"
say "    lunalux-bench  (0.3's name for lunalux, until the release after 0.4)"

# ------------------------------------------------------------ capabilities

# LX-09: what the .deb's postinst grants, granted to the dev install too, so
# a dev box measures the receive path an operator's box runs. cap_sys_nice
# lets the RX loop and receive sessions take SCHED_FIFO; the engine also keeps
# PTP-06's hardware-timestamp capabilities. LX-14: and lunalux-pattern, so
# a pattern row's pacer holds its 1 ms marks (the engine's own capability
# does not pass to the patterns it starts; without it the Linux box sent 1.8 %
# of a 1080p60 pattern's packets late).
# One file per command: setcap takes a capability set per file, so a list
# of files after one set is refused.
CAP_COMMANDS=(
    "setcap cap_net_admin,cap_net_bind_service,cap_sys_nice=ep $BIN_DIR/lunalux"
    "setcap cap_sys_nice=ep $BIN_DIR/lunalux-viewer-dev"
    "setcap cap_sys_nice=ep $BIN_DIR/lunalux-multiview"
    "setcap cap_sys_nice=ep $BIN_DIR/lunalux-probe"
    "setcap cap_sys_nice=ep $BIN_DIR/lunalux-pattern"
)
# LX-13: the .deb's 60-lunalux.conf, as /etc/sysctl.d's copy (the .deb owns
# /usr/lib/sysctl.d's; the two never share a file). It holds
# net.core.rmem_max for every boot, and is applied now only if that raises
# the running value. Asked for with the capabilities, under the same sudo.
if [ "$CAPS" = 1 ]; then
    ceiling=$(sysctl -n net.core.rmem_max 2>/dev/null || echo 0)
    if [ "$ceiling" -lt "$RECEIVE_CEILING" ]; then
        CAP_COMMANDS+=("install -m 0644 $CHECKOUT/scripts/deb/60-lunalux.conf /etc/sysctl.d/60-lunalux.conf"
                       "sysctl -q -w net.core.rmem_max=$RECEIVE_CEILING")
    fi
    # LX-16: the .deb's receive-interrupt pinning, for a source build: the
    # script to /usr/local/bin, its boot unit, the conf if there is none,
    # irqbalance told to leave them, and the pinning now.
    if ! receive_cpus_installed; then
        CAP_COMMANDS+=("bash $CHECKOUT/scripts/deb/lunalux-receive-cpus install")
    fi
fi
if [ "$CAPS" = 1 ]; then
    if ! command -v setcap >/dev/null 2>&1 && [ ! -x /usr/sbin/setcap ]; then
        say "==> capabilities: setcap is not installed (sudo apt install libcap2-bin); receiving and sending at ordinary priority"
    else
        # LX-14: each command is tried with `sudo -n` first, which a box
        # whose sudoers lets it run without a password (the Linux box's
        # /etc/sudoers.d/lunalux-bench) grants over ssh too. Only what that
        # refuses is asked for — with a password at a terminal, and as a
        # printed line to run where there is none.
        say "==> granting real-time receive and send priority"
        refused=()
        for command in "${CAP_COMMANDS[@]}"; do
            # shellcheck disable=SC2086
            case "$command" in
                setcap*) sudo -n /usr/sbin/setcap ${command#setcap } 2>/dev/null ;;
                *) sudo -n $command 2>/dev/null ;;
            esac || refused+=("$command")
        done
        if [ ${#refused[@]} -eq 0 ]; then
            say "    granted without a password"
        elif [ -t 0 ] && [ -t 1 ]; then
            say "    ${#refused[@]} need a password (sudo will ask)"
            for command in "${refused[@]}"; do
                # shellcheck disable=SC2086
                case "$command" in
                    setcap*) sudo /usr/sbin/setcap ${command#setcap } || say "    could not: $command" ;;
                    *) sudo $command || say "    could not: $command" ;;
                esac
            done
        else
            say "    not granted (no terminal to ask for a password). To grant them:"
            for command in "${refused[@]}"; do
                case "$command" in
                    setcap*) say "      sudo /usr/sbin/$command" ;;
                    *) say "      sudo $command" ;;
                esac
            done
            say "    Until then the receive threads and the patterns' pacers run at ordinary priority."
        fi
    fi
fi

# ------------------------------------------------------- desktop launchers

# LX-05: LunaLux Viewer in the app grid with the Mac's icon, and the
# windows claiming the identity (`org.lunalux.*`) that GNOME matches to
# these files to show that icon. See scripts/assets/linux/README.md.
ASSETS="$CHECKOUT/scripts/assets/linux"
if [ -d "$ASSETS" ]; then
    say "==> installing launchers to $APPS_DIR"
    mkdir -p "$APPS_DIR"
    for entry in "$ASSETS"/*.desktop; do
        target="$APPS_DIR/$(basename "$entry")"
        # Exec by absolute path. A graphical session's PATH is whatever
        # its login set up, and ~/.local/bin is only on it if the
        # directory existed at that login. The first install on a box is
        # exactly the case where it did not.
        sed -E "s|^Exec=([^ ]+)|Exec=$BIN_DIR/\1|" "$entry" > "$target.new"
        mv -f "$target.new" "$target"
        say "    $(basename "$entry")"
    done
    for sized in "$ASSETS"/icons/*/; do
        size=$(basename "$sized")
        mkdir -p "$ICONS_DIR/hicolor/$size/apps"
        cp "$sized"*.png "$ICONS_DIR/hicolor/$size/apps/"
    done
    # Both optional. The shell watches these folders and notices a new
    # launcher without them. They refresh the caches some desktops read
    # first, so a changed icon shows without logging out.
    command -v update-desktop-database >/dev/null 2>&1 \
        && update-desktop-database -q "$APPS_DIR" 2>/dev/null || true
    touch "$ICONS_DIR/hicolor" 2>/dev/null || true
    # R-41: 0.3's Settings launcher, its script and its icon, by their old
    # names. The new ones above replace them.
    rm -f "$APPS_DIR/org.lunalux.bench.desktop" "$BIN_DIR/lunalux-bench-open"
    rm -f "$ICONS_DIR"/hicolor/*/apps/org.lunalux.bench.png
    # What Settings' and Sender's launchers run (LX-07): beside lunalux,
    # which is how it finds the engine to ask for the page's address.
    cp "$ASSETS/lunalux-settings-open" "$BIN_DIR/.lunalux-settings-open.new"
    chmod +x "$BIN_DIR/.lunalux-settings-open.new"
    mv -f "$BIN_DIR/.lunalux-settings-open.new" "$BIN_DIR/lunalux-settings-open"
    say "    lunalux-settings-open (to $BIN_DIR)"
    # R-43: LunaLux Settings' own window, which the launcher runs.
    cp "$ASSETS/lunalux-settings-window" "$BIN_DIR/.lunalux-settings-window.new"
    chmod +x "$BIN_DIR/.lunalux-settings-window.new"
    mv -f "$BIN_DIR/.lunalux-settings-window.new" "$BIN_DIR/lunalux-settings-window"
    say "    lunalux-settings-window (to $BIN_DIR)"
    # MV-14: running this build headless, at boot (`sudo lunalux-headless on`).
    cp "$ASSETS/lunalux-headless" "$BIN_DIR/.lunalux-headless.new"
    chmod +x "$BIN_DIR/.lunalux-headless.new"
    mv -f "$BIN_DIR/.lunalux-headless.new" "$BIN_DIR/lunalux-headless"
    say "    lunalux-headless (to $BIN_DIR)"
fi

# ------------------------------------------------------------------ codecs

# After the install, so the binaries that look in the new folder are the
# ones on disk by the time the old folder empties; before the service
# restart, so the engine it starts finds them.
if [ -n "$(legacy_codecs)" ]; then
    say "==> moving codec plugins to $LAYOUT_CODECS (LX-08)"
    move_legacy_codecs
fi

# ---------------------------------------------------------- engine service

# LX-07: the engine as the .deb runs it — a user service in the desktop
# session — so an engine this script leaves running can open viewers. On
# the bench day of 2026-09-26, one started over ssh had no display: it accepted
# routes and opened nothing. The unit is the .deb's own, pointed at this
# build. In ~/.config it outranks the package's copy in /usr/lib for this
# account, so a box with both runs this one; it also replaces a mask an
# earlier version of this script told a dev box to make.
TEMPLATE="$CHECKOUT/scripts/deb/$UNIT"
# An installed engine, by its command line: this build, the package's, or
# either by bare name, under its 0.4 name or 0.3's. Never an engine a test
# or a gate runs out of a target/ directory on this box.
INSTALLED_BENCH="^($BIN_DIR/|/usr/bin/)?lunalux(-bench)?( |\$)"
if [ -f "$TEMPLATE" ] && command -v systemctl >/dev/null 2>&1; then
    say "==> installing LunaLux's service to $UNIT_DIR"
    mkdir -p "$UNIT_DIR"
    # R-41: 0.3's unit, written here by an earlier update. Stopped and
    # taken away before the new one is enabled: the new unit carries the
    # old name as an alias, which `enable` writes as a link at this path.
    if [ -f "$UNIT_DIR/$OLD_UNIT" ] && [ ! -L "$UNIT_DIR/$OLD_UNIT" ]; then
        systemctl --user disable --now "$OLD_UNIT" 2>/dev/null || true
        rm -f "$UNIT_DIR/$OLD_UNIT"
        say "    took away $OLD_UNIT: the engine is $UNIT from 0.4"
    fi
    {
        say "# Written by scripts/linux-dev-update.sh from scripts/deb/$UNIT;"
        say "# only ExecStart differs. Re-written by every update."
        sed -E "s|^ExecStart=/usr/bin/lunalux\$|ExecStart=$BIN_DIR/lunalux|" "$TEMPLATE"
    } > "$UNIT_DIR/.$UNIT.new"
    mv -f "$UNIT_DIR/.$UNIT.new" "$UNIT_DIR/$UNIT"
    if ! systemctl --user daemon-reload 2>/dev/null; then
        say "    no user manager to talk to from here (log in to the desktop, then run this again)."
    else
        systemctl --user enable --quiet "$UNIT" 2>/dev/null || true
        if systemctl is-enabled --quiet "lunalux-headless@$(id -un).service" 2>/dev/null; then
            # LX-18: the desktop's does not start while headless is on.
            say "    LunaLux runs headless here: the desktop's does not start."
        elif systemctl --user is-active --quiet graphical-session.target 2>/dev/null; then
            # The desktop is up: run the new build there now. An engine that
            # is not the service's (started over ssh or from a terminal)
            # is stopped first — it holds the port the service needs.
            systemctl --user stop "$UNIT" 2>/dev/null || true
            if pkill -u "$(id -u)" -f "$INSTALLED_BENCH" 2>/dev/null; then
                say "    stopped a LunaLux that was running outside the service"
                for _ in $(seq 1 20); do
                    pgrep -u "$(id -u)" -f "$INSTALLED_BENCH" >/dev/null || break
                    sleep 0.25
                done
            fi
            if systemctl --user start "$UNIT"; then
                say "    LunaLux is running in the desktop session ($COMMIT)"
            else
                say "    LunaLux did not start: journalctl --user -u $UNIT -n 30"
            fi
        else
            say "    nobody is logged in to the desktop: LunaLux starts at the next desktop login."
            if pgrep -u "$(id -u)" -f "$INSTALLED_BENCH" >/dev/null; then
                say "    A LunaLux is running now outside the desktop session; it cannot open viewers."
            fi
        fi
    fi
fi

# MV-14: this account's engine may run headless, as a system service this
# script cannot restart (systemctl needs root): say so, with the command.
headless_unit="lunalux-headless@$(id -un).service"
if command -v systemctl >/dev/null 2>&1 &&
    systemctl is-active --quiet "$headless_unit" 2>/dev/null; then
    say ""
    say "LunaLux runs headless here ($headless_unit), still on the old build."
    say "    Move it onto this one: sudo systemctl restart $headless_unit"
fi

say ""
say "Installed $BRANCH ($COMMIT) to $BIN_DIR."
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) say "NOTE: $BIN_DIR is not on this shell's PATH — log in again, or"
       say "      export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac
say "Try:  LunaLux Settings, Viewer, Multiview or Sender in the app grid (Super, then type LunaLux)."
say "      ...or lunalux-viewer-dev --synthetic --duration 10"
