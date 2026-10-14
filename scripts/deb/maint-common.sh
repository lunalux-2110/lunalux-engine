# Shared by the .deb's maintainer scripts. scripts/build-deb.sh pastes
# this file where each script says `#LUNALUX_COMMON#`, because a
# maintainer script must stand alone — it runs while the package's own
# files are being unpacked or removed, so it cannot source one of them.

LUNALUX_UNIT=lunalux.service
# R-41: the unit's name before 0.4. The new unit carries it as an alias for
# one release; an upgrade stops the old engine still running under it.
LUNALUX_OLD_UNIT=lunalux-bench.service

# Every executable the package installs to /usr/bin. `lunalux-settings-open`
# is a bash script and shows up as bash, so it is not listed; nor is the
# `lunalux-bench` alias, a script that runs `lunalux`. The name stays here
# for 0.3's engine binary: an upgrade replaces it while it runs, and it
# reads back as /usr/bin/lunalux-bench (deleted).
LUNALUX_EXES="lunalux lunalux-viewer-dev lunalux-multiview lunalux-probe lunalux-pattern lunalux-bench"

say() { printf 'LunaLux: %s\n' "$*"; }

# The accounts whose systemd user manager is running right now: logged in
# (desktop or SSH) or lingering. Found by the manager's own socket rather
# than by parsing loginctl's table.
running_user_managers() {
    for dir in /run/user/*; do
        [ -S "$dir/systemd/private" ] || continue
        getent passwd "${dir##*/}" | cut -d: -f1
    done
}

# systemctl against one account's user manager, from root.
user_systemctl() {
    account="$1"
    shift
    systemctl --user --machine="$account@" "$@"
}

# The package's scripts that run as programs of their own, found by the
# script's path in the command line (their exe is the interpreter).
LUNALUX_SCRIPTS="lunalux-settings-window"

# The pids of processes running a binary this package installed — and
# only those. A dev build of the same name in ~/.local/bin is a different
# file and is left alone (dev-installs-are-not-operator-installs).
packaged_pids() {
    for script in $LUNALUX_SCRIPTS; do
        for cmdline in /proc/[0-9]*/cmdline; do
            # argv[1] is the script for `#!/usr/bin/python3 /usr/bin/x`.
            case "$(tr '\0' ' ' <"$cmdline" 2>/dev/null)" in
                *" /usr/bin/$script "* | *" /usr/bin/$script")
                    pid="${cmdline#/proc/}"
                    echo "${pid%/cmdline}"
                    ;;
            esac
        done
    done
    for link in /proc/[0-9]*/exe; do
        target=$(readlink "$link" 2>/dev/null) || continue
        # A binary replaced or removed under a running process reads back
        # with this suffix, and is still ours.
        target="${target% (deleted)}"
        [ "${target%/*}" = /usr/bin ] || continue
        case " $LUNALUX_EXES " in
            *" ${target##*/} "*)
                pid="${link#/proc/}"
                echo "${pid%/exe}"
                ;;
        esac
    done
}
