# shellcheck shell=bash
# A quiet machine to measure on (OBS-20). Source this, then:
#
#   quiet_mac_wait TAG [SECONDS] [LIMIT]
#
# returns once SECONDS in a row (default 20) have passed with:
#   - no build: no `cargo`, `rustc` or `cargo-nextest` (LAT-02);
#   - no test binary: nothing running out of a `target/*/deps/` folder —
#     one left over from another session's gate spoiled a LAT-03 run;
#   - Spotlight settled: `mds`, `mds_stores`, `mdworker*` and
#     `mediaanalysisd`, `spotlightknowledged.*` and `corespotlightd` (a
#     migrated Mac re-indexes with these, 2026-11-29) together under
#     QUIET_SPOTLIGHT_PCT of a core
#     (default 20). OBS-19 and LAT-03 lost half their runs to OBS stalling
#     for seconds while they indexed; `mediaanalysisd` is not Spotlight but
#     ran beside it at a core and stalled OBS the same way.
#
# It says what it is waiting for every 30 s, prefixed with TAG, and gives up
# after LIMIT seconds (default 900) with exit status 75, so a caller's
# `quiet_mac_wait obs19 || exit $?` refuses to measure on a busy machine.
#
# Take the machine's gate lock first (`lib-gate-lock.sh`): the lock keeps
# other sessions' gates out for the run; this waits out what the lock cannot
# see. Off a Mac there is no Spotlight and those processes are simply absent.

# Total %CPU of the indexers, as an integer.
quiet_mac_spotlight_pct() {
    ps -Ao pcpu=,comm= 2>/dev/null | awk '
        { cpu = $1; $1 = ""; n = split($0, parts, "/"); name = parts[n] }
        name ~ /^ ?(mds|mds_stores|mdworker.*|mediaanalysisd|spotlightknowledged.*|corespotlightd)$/ { sum += cpu }
        END { printf "%d\n", sum }'
}

# What is keeping the machine busy right now, or nothing when it is quiet.
quiet_mac_busy() {
    if pgrep -xq 'cargo|rustc|cargo-nextest'; then
        echo "a build is running"
    elif pgrep -fq '^/[^ ]*/target/[a-z]*/deps/'; then
        echo "a test binary is running"
    else
        local pct
        pct=$(quiet_mac_spotlight_pct)
        if [ "${pct:-0}" -ge "${QUIET_SPOTLIGHT_PCT:-20}" ]; then
            echo "Spotlight is indexing (${pct}% of a core)"
        fi
    fi
}

quiet_mac_wait() {
    local tag="$1" want="${2:-20}" limit="${3:-900}"
    local quiet=0 waited=0 busy=""
    while [ "$quiet" -lt "$want" ]; do
        busy=$(quiet_mac_busy)
        if [ -n "$busy" ]; then
            quiet=0
            [ $((waited % 30)) -eq 0 ] &&
                echo "$tag: waiting for a quiet machine — $busy (${waited}s)" >&2
        else
            quiet=$((quiet + 1))
        fi
        sleep 1
        waited=$((waited + 1))
        if [ "$waited" -ge "$limit" ]; then
            echo "$tag: no quiet ${want} s in $((limit / 60)) min (last: ${busy:-quiet}); not measuring" >&2
            return 75
        fi
    done
    [ "$waited" -gt "$want" ] && echo "$tag: quiet after ${waited}s" >&2
    return 0
}
