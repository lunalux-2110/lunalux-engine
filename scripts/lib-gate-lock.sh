# Shared by scripts/test-gate.sh and scripts/linux-gate.sh (TOOL-07): one
# gate at a time per machine. Sourced, not run directly — the caller does
# `source scripts/lib-gate-lock.sh`, then `gate_lock_acquire` before the
# run and `gate_lock_release` after (or just traps EXIT, see below).
#
# TEST-03 found the reason: nextest's `threads-required` override only
# schedules within one run, so two sessions' gates racing on the same
# machine contend for real CPU and fail tests like `codec_acceptance`'s
# "the producer kept up" that assert no timing headroom. `test-gate.sh`'s
# pgrep preflight holds a gate back from *starting* beside a running
# cargo/rustc (it refused, and since TEST-05 waits), but a neighbour that
# starts second walks straight past a check that already passed. A lock
# queues the second gate instead of racing it.
#
# The lock is machine-wide, not per-worktree: two sessions on different
# branches still contend for the same CPU, which is the actual resource
# being protected, not which tree is being tested.
#
# GATE_ANYWAY=1 (the pre-existing escape hatch for the pgrep preflight)
# also skips this lock.
#
# GATE_LOCK_HELD=1 tells `gate_lock_acquire` that the caller already holds
# the lock (linux-gate.sh wraps test-gate.sh *and* its own clippy step in
# one acquisition — see there) and it should not try to acquire it again.
# flock does not nest across separate open()s of the same file, and a
# naive nested acquire would deadlock a process against itself.

GATE_LOCK_PATH="${GATE_LOCK_PATH:-/tmp/lunalux-gate.lock}"
GATE_LOCK_INFO="$GATE_LOCK_PATH.info"
GATE_LOCK_MODE=none
# A fixed fd, not bash 4's `exec {var}>...` dynamic allocation: the dev
# Mac's /bin/bash is 3.2 (Apple stopped shipping newer bash over its
# license), and this must work there without a homebrew bash on PATH.
GATE_LOCK_FD=9

# Prints who holds the lock and since when, best-effort (the info file is
# a courtesy, not load-bearing: if it's missing or stale, say so plainly
# rather than failing).
_gate_lock_holder() {
    cat "$GATE_LOCK_INFO" 2>/dev/null || echo "another session"
}

# Waits for the lock, printing one line up front and one line every 30s
# after — a waiting gate must never sit silent (TOOL-07 acceptance).
gate_lock_acquire() {
    if [ "${GATE_ANYWAY:-}" = "1" ] || [ "${GATE_LOCK_HELD:-}" = "1" ]; then
        return 0
    fi

    if command -v flock >/dev/null 2>&1; then
        GATE_LOCK_MODE=flock
        # Fixed fd 9, not `exec {var}>...`: that dynamic-allocation form
        # is bash 4+, and the dev Mac's /bin/bash is 3.2.
        exec 9>"$GATE_LOCK_PATH"
        if ! flock -n "$GATE_LOCK_FD"; then
            echo "test-gate: waiting for the machine's gate lock (held by $(_gate_lock_holder))..." >&2
            local waited=0
            while ! flock -w 30 "$GATE_LOCK_FD"; do
                waited=$((waited + 30))
                echo "test-gate: still waiting (${waited}s, held by $(_gate_lock_holder))..." >&2
            done
        fi
    else
        # macOS ships no flock(1); mkdir is atomic on every filesystem
        # this project targets, so it stands in as the mutex. Poll every
        # 1s (cheap, and responsive to the lock freeing up) but only
        # *print* every 30s — polling interval and report interval are
        # not the same thing.
        GATE_LOCK_MODE=mkdir
        if ! mkdir "$GATE_LOCK_PATH.d" 2>/dev/null; then
            echo "test-gate: waiting for the machine's gate lock (held by $(_gate_lock_holder))..." >&2
            local waited=0
            while ! mkdir "$GATE_LOCK_PATH.d" 2>/dev/null; do
                sleep 1
                waited=$((waited + 1))
                if [ $((waited % 30)) -eq 0 ]; then
                    echo "test-gate: still waiting (${waited}s, held by $(_gate_lock_holder))..." >&2
                fi
            done
        fi
    fi

    echo "$(whoami)@$(hostname -s 2>/dev/null || hostname) pid $$ since $(date '+%H:%M:%S')" > "$GATE_LOCK_INFO" 2>/dev/null
    trap gate_lock_release EXIT
}

gate_lock_release() {
    case "$GATE_LOCK_MODE" in
        flock)
            rm -f "$GATE_LOCK_INFO" 2>/dev/null
            flock -u "$GATE_LOCK_FD" 2>/dev/null
            exec 9>&- 2>/dev/null
            ;;
        mkdir)
            rm -f "$GATE_LOCK_INFO" 2>/dev/null
            rmdir "$GATE_LOCK_PATH.d" 2>/dev/null
            ;;
    esac
    GATE_LOCK_MODE=none
}
