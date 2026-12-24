#!/bin/bash
# LX-08: what LunaLux has left outside its layout on this Linux box.
#
#   bash scripts/linux-tidy.sh            # report; changes nothing
#   bash scripts/linux-tidy.sh --apply    # ...and ask, item by item, to fix each
#
# Runs on the box itself (from the Mac: `ssh -t the Linux box 'bash
# ~/lunalux/engine/scripts/linux-tidy.sh --apply'` — the -t is so it can
# ask). The layout is docs/linux-dev-box.md; the paths and the gate-copy
# rule are scripts/lib-linux-layout.sh, which linux-gate.sh prunes by too.
#
# The owner, after the 2026-09-26 bench day: "The brain has lunalux files
# all over." This is the broom, and it is careful in three ways:
#
#  - **It only touches what it recognises as LunaLux's.** Anything else in
#    the home folder is listed as "not LunaLux's" and left alone.
#  - **Nothing changes without a yes.** --apply asks per item and reads the
#    answer from stdin; no answer (or end of input) is no. A folder that
#    might be evidence can go to ~/lunalux/scratch instead of being
#    deleted — answer `s`.
#  - **Gate copies are other sessions' builds.** A copy used within a day,
#    or among the three most recently used, is never offered: another
#    session's gate may be syncing into it. The rest are moved aside under
#    the machine's gate lock (scripts/lib-gate-lock.sh), so no gate is
#    running while they go, and deleted after it is released.
#
# It does not move the dev checkout or the codec plugins itself: those are
# linux-dev-update.sh's to move, because the Bench service must be
# restarted on a build that looks in the new place at the same time.
set -uo pipefail
cd "$(dirname "$0")" || exit 1
# shellcheck source=scripts/lib-linux-layout.sh
source ./lib-linux-layout.sh
# shellcheck source=scripts/lib-gate-lock.sh
source ./lib-gate-lock.sh

APPLY=0
[ "${1:-}" = "--apply" ] && APPLY=1

say() { printf '%s\n' "$*"; }
size() { du -sh "$1" 2>/dev/null | cut -f1; }
short() { printf '%s' "${1/#$HOME/\~}"; }

FOUND=0

# ask <question> — y, s or n (the default). The question goes to stderr:
# callers read the answer through $(...), which would swallow it.
ask() {
    local answer=""
    printf '  %s ' "$1" >&2
    read -r answer || answer=""
    [ -t 0 ] || printf '%s\n' "$answer" >&2
    case "$answer" in
        y|Y|yes) echo y ;;
        s|S) echo s ;;
        *) echo n ;;
    esac
}

to_scratch() {
    local item="$1" target
    target="$LAYOUT_SCRATCH/$(basename "$item")"
    [ -e "$target" ] && target="$target.$(date +%Y%m%d-%H%M%S)"
    mkdir -p "$LAYOUT_SCRATCH" && mv "$item" "$target" && say "    moved to $(short "$target")"
}

# offer_remove <path> <why> — a folder that is build scratch or a leftover.
offer_remove() {
    local item="$1" why="$2" answer
    FOUND=$((FOUND + 1))
    say "- $(short "$item")  ($(size "$item"))  $why"
    [ "$APPLY" = 1 ] || return 0
    answer=$(ask "remove it? [y]es / [s] move to $(short "$LAYOUT_SCRATCH") / [N]o")
    case "$answer" in
        y) rm -rf "$item" && say "    removed" ;;
        s) to_scratch "$item" ;;
        *) say "    left" ;;
    esac
}

# offer_move <from> <to> <why>
offer_move() {
    local from="$1" to="$2" why="$3" answer
    FOUND=$((FOUND + 1))
    say "- $(short "$from")  ($(size "$from"))  $why"
    if [ -e "$to" ]; then
        say "  $(short "$to") is already there; compare the two by hand."
        return 0
    fi
    [ "$APPLY" = 1 ] || { say "  belongs at $(short "$to")"; return 0; }
    answer=$(ask "move it to $(short "$to")? [y/N]")
    if [ "$answer" = y ]; then
        mkdir -p "$(dirname "$to")" && mv "$from" "$to" && say "    moved"
    else
        say "    left"
    fi
}

note() {
    FOUND=$((FOUND + 1))
    say "- $*"
}

say "LunaLux on $(hostname -s): the layout is docs/linux-dev-box.md."
say ""

# ------------------------------------------------ the dev checkout, codecs

if [ -d "$LEGACY_ENGINE/.git" ]; then
    if [ -e "$LAYOUT_ENGINE" ]; then
        note "$(short "$LEGACY_ENGINE") and $(short "$LAYOUT_ENGINE") are both here; compare them by hand."
    else
        note "$(short "$LEGACY_ENGINE") is the dev checkout; linux-dev-update.sh moves it to $(short "$LAYOUT_ENGINE") on its next run."
    fi
fi
if compgen -G "$LEGACY_CODECS/*.so" >/dev/null; then
    note "$(short "$LEGACY_CODECS") holds $(cd "$LEGACY_CODECS" && echo *.so) — the Mac's folder; linux-dev-update.sh moves it to $(short "$LAYOUT_CODECS") on its next run."
elif [ -d "$HOME/Library" ]; then
    # Nothing in it but the empty folders the codec left: say what it is.
    if [ -z "$(find "$HOME/Library" -type f -print -quit 2>/dev/null)" ]; then
        offer_remove "$HOME/Library" "empty folders from the Mac's codec path"
    fi
fi

# ------------------------------------------------------------- gate copies

STALE=()
while read -r copy; do
    [ -n "$copy" ] && STALE+=("$copy")
done < <(gate_copies_stale)
KEPT=$(gate_copies | wc -l)
KEPT=$((KEPT - ${#STALE[@]}))
if [ "${#STALE[@]}" -gt 0 ]; then
    FOUND=$((FOUND + 1))
    say "- ${#STALE[@]} gate copies are stale (not among the last $GATE_KEEP_COUNT used, none used within a day); $KEPT are kept:"
    for copy in "${STALE[@]}"; do
        say "    $(short "$copy")  ($(size "$copy"))"
    done
    if [ "$APPLY" = 1 ] && [ "$(ask "remove them? linux-gate.sh would, at its next run. [y/N]")" = y ]; then
        gate_lock_acquire || exit 1
        # Checked again under the lock: a gate may have used one since.
        # Matched against a string, not a pipe: under pipefail, `grep -q`
        # exiting on an early match fails the producer with SIGPIPE.
        STALE_NOW=$(gate_copies_stale)
        for copy in "${STALE[@]}"; do
            if grep -qxF "$copy" <<<"$STALE_NOW"; then
                gate_copy_stage "$copy" || say "    could not move $(short "$copy") aside"
            else
                say "    $(short "$copy") was used just now; kept"
            fi
        done
        gate_lock_release
        gate_copies_purge
    fi
fi
if [ -d "$LEGACY_GATE" ] && [ "${#STALE[@]}" -eq 0 ] && [ -n "$(ls -A "$LEGACY_GATE" 2>/dev/null)" ]; then
    note "$(short "$LEGACY_GATE") still has copies used within a day; linux-gate.sh prunes them once they go stale."
fi
[ -d "$LAYOUT_GATE/.removing" ] && gate_copies_purge

# --------------------------------------------------- the rest of the home

# What is LunaLux's by name: anything lunalux-something, the codec spikes'
# c01..c99 folders, and the spikes folder a Linux spike ran in.
lunalux_by_name() {
    case "$1" in
        lunalux-*|c[0-9][0-9]|c[0-9][0-9][-_a-z]*|spikes) return 0 ;;
    esac
    return 1
}

# The desktop's own folders (Desktop, Documents, ...) and snap's are not
# worth a line.
USER_DIRS=("$HOME/snap")
for d in DESKTOP DOCUMENTS DOWNLOAD MUSIC PICTURES PUBLICSHARE TEMPLATES VIDEOS; do
    USER_DIRS+=("$(xdg-user-dir "$d" 2>/dev/null || true)")
done

OTHERS=()
for item in "$HOME"/*; do
    [ -e "$item" ] || continue
    name=$(basename "$item")
    case "$name" in
        lunalux|Library) continue ;;
        lunalux-engine|lunalux-gate) continue ;;  # said above
    esac
    if [ "$name" = lunalux-codec ]; then
        # The codec's build copies (lunalux-codec-pyrowave's linux-build.sh).
        # The one named for the repository is the build the installed
        # plugin came from; the rest are old worktrees'.
        for copy in "$item"/*; do
            [ -e "$copy" ] || continue
            if [ "$(basename "$copy")" = lunalux-codec-pyrowave ]; then
                offer_move "$copy" "$LAYOUT_CODEC" "the codec build"
            else
                offer_remove "$copy" "an old codec worktree's build copy"
            fi
        done
        rmdir "$item" 2>/dev/null
        continue
    fi
    if lunalux_by_name "$name"; then
        if [ -d "$item/.git" ]; then
            if [ -n "$(git -C "$item" status --porcelain 2>/dev/null | head -1)" ] \
               || [ -n "$(git -C "$item" log --branches --not --remotes --oneline 2>/dev/null | head -1)" ]; then
                offer_remove "$item" "a clone from an earlier check — WITH uncommitted or unpushed work"
            else
                offer_remove "$item" "a clone from an earlier check (clean, nothing unpushed)"
            fi
        else
            offer_remove "$item" "an earlier session's working folder"
        fi
    elif ! grep -qxF "$item" <<<"$(printf '%s\n' "${USER_DIRS[@]}")"; then
        OTHERS+=("$name")
    fi
done

# Inside ~/lunalux, only the layout's own folders.
if [ -d "$LAYOUT_ROOT" ]; then
    for item in "$LAYOUT_ROOT"/*; do
        [ -e "$item" ] || continue
        case "$item" in
            "$LAYOUT_ENGINE"|"$LAYOUT_CODEC"|"$LAYOUT_GATE"|"$LAYOUT_SCRATCH") ;;
            *) offer_remove "$item" "not part of the layout" ;;
        esac
    done
fi

if [ -d "$LAYOUT_SCRATCH" ] && [ -n "$(ls -A "$LAYOUT_SCRATCH" 2>/dev/null)" ]; then
    say ""
    say "Scratch ($(short "$LAYOUT_SCRATCH"), $(size "$LAYOUT_SCRATCH")) — check scripts' working folders; in the layout, and yours to empty:"
    for item in "$LAYOUT_SCRATCH"/*; do
        say "    $(basename "$item")  ($(size "$item"), $(date -r "$item" +%Y-%m-%d))"
    done
fi

if [ "${#OTHERS[@]}" -gt 0 ]; then
    say ""
    say "Not LunaLux's, left alone: ${OTHERS[*]}"
fi

say ""
if [ "$FOUND" -eq 0 ]; then
    say "Everything LunaLux has here is in the layout."
elif [ "$APPLY" = 0 ]; then
    say "$FOUND item(s) outside the layout. Run with --apply to be asked about each."
fi
say "Disk: $(df -h "$HOME" | awk 'NR==2 {print $4 " free of " $2}')"
