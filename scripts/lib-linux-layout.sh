# LX-08: where LunaLux keeps things on a Linux dev box, in one place.
# Sourced (bash, on the Linux box) by linux-dev-update.sh, linux-tidy.sh
# and the remote half of linux-gate.sh. docs/linux-dev-box.md is the prose
# for the same layout; change them together.
#
#   ~/lunalux/engine               the dev checkout linux-dev-update.sh builds
#   ~/lunalux/codec-pyrowave       the codec build the installed plugin came from
#   ~/lunalux/gate/<worktree>      linux-gate.sh's (and build-deb.sh's) copies
#   ~/lunalux/scratch/<name>       a check script's remote working folder
#   ~/.config/lunalux              settings (lunalux-config)
#   ~/.local/share/lunalux         results, bench.log (lunalux-config)
#   ~/.local/share/lunalux/codecs  codec plugins (lunalux-codec-host)
#   ~/.local/bin, ~/.local/share/{applications,icons},
#   ~/.config/systemd/user         what linux-dev-update.sh installs
#
# The gate copies are why this is code and not only a doc: linux-gate.sh
# prunes them with the rule below, and linux-tidy.sh reports by the same
# rule, so the two can never disagree about which copy is stale.

LAYOUT_ROOT="$HOME/lunalux"
LAYOUT_ENGINE="$LAYOUT_ROOT/engine"
LAYOUT_CODEC="$LAYOUT_ROOT/codec-pyrowave"
LAYOUT_GATE="$LAYOUT_ROOT/gate"
LAYOUT_SCRATCH="$LAYOUT_ROOT/scratch"

# lunalux-config's and lunalux-codec-host's rule: $XDG_DATA_HOME when it is
# absolute, ~/.local/share otherwise.
case "${XDG_DATA_HOME:-}" in
    /*) LAYOUT_DATA="$XDG_DATA_HOME/lunalux" ;;
    *)  LAYOUT_DATA="$HOME/.local/share/lunalux" ;;
esac
LAYOUT_CODECS="$LAYOUT_DATA/codecs"

# Where things were before LX-08.
LEGACY_ENGINE="$HOME/lunalux-engine"
LEGACY_GATE="$HOME/lunalux-gate"
LEGACY_CODECS="$HOME/Library/Application Support/LunaLux/codecs"

# Touched by linux-gate.sh and build-deb.sh at the start of every trip, and
# excluded from their rsync so --delete leaves it. rsync -a copies the
# worktree's own mtimes onto the copy, so the copy's folder says nothing
# about when it was last used; this file does.
GATE_MARKER=.gate-used

# A copy used within this long is never removed: another session's gate may
# be syncing into it right now, outside the gate lock.
GATE_KEEP_SECONDS=${GATE_KEEP_SECONDS:-86400}
# ...and the most recently used this many are kept however old they are.
GATE_KEEP_COUNT=${GATE_KEEP_COUNT:-3}

# When a copy was last used, in epoch seconds. A copy from before the marker
# existed is judged by the newest of its folder and its build output, which
# every build rewrites.
gate_copy_last_used() {
    local copy="$1" newest=0 t path
    if [ -f "$copy/$GATE_MARKER" ]; then
        stat -c %Y "$copy/$GATE_MARKER"
        return
    fi
    for path in "$copy" "$copy/target" "$copy/target/debug" "$copy/target/release"; do
        [ -e "$path" ] || continue
        t=$(stat -c %Y "$path" 2>/dev/null || echo 0)
        [ "$t" -gt "$newest" ] && newest=$t
    done
    echo "$newest"
}

# Every gate copy, new layout and legacy, as "<last-used> <path>", newest
# first. Dot-entries (the .removing staging folder) are not copies.
gate_copies() {
    local dir copy
    for dir in "$LAYOUT_GATE" "$LEGACY_GATE"; do
        [ -d "$dir" ] || continue
        for copy in "$dir"/*/; do
            [ -d "$copy" ] || continue
            copy=${copy%/}
            echo "$(gate_copy_last_used "$copy") $copy"
        done
    done | sort -rn
}

# The copies the rule says can go: not among the newest GATE_KEEP_COUNT,
# not used within GATE_KEEP_SECONDS, and not the caller's own ($1, a path).
gate_copies_stale() {
    local own="${1:-}" now rank=0 used copy
    now=$(date +%s)
    while read -r used copy; do
        rank=$((rank + 1))
        [ "$rank" -le "$GATE_KEEP_COUNT" ] && continue
        [ $((now - used)) -lt "$GATE_KEEP_SECONDS" ] && continue
        [ -n "$own" ] && [ "$copy" = "$own" ] && continue
        echo "$copy"
    done < <(gate_copies)
}

# Removing a gate copy is two steps so the gate lock is held only for the
# fast one. Stage (a rename, instant, under the lock) takes the copy out of
# every gate's reach; purge (rm -rf of ~12 GB of build output, tens of
# seconds) runs after the lock is released. A purge interrupted half-way
# leaves only the staging folder, which the next purge finishes.
gate_copy_stage() {
    local copy="$1" staged
    mkdir -p "$LAYOUT_GATE/.removing" || return 1
    staged="$LAYOUT_GATE/.removing/$(basename "$copy").$$.$RANDOM"
    mv "$copy" "$staged"
}

gate_copies_purge() {
    local staged
    [ -d "$LAYOUT_GATE/.removing" ] || return 0
    for staged in "$LAYOUT_GATE/.removing"/*; do
        [ -e "$staged" ] || continue
        echo "    removing $(basename "$staged" | sed -E 's/\.[0-9]+\.[0-9]+$//') ($(du -sh "$staged" 2>/dev/null | cut -f1))"
        rm -rf "$staged"
    done
    rmdir "$LAYOUT_GATE/.removing" 2>/dev/null
    # The legacy folder goes when its last copy does.
    rmdir "$LEGACY_GATE" 2>/dev/null
    return 0
}
