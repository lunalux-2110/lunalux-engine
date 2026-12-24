#!/bin/bash
# PTP-09: every recorded wire, through the follower as it was and as it is.
#
#   scripts/ptp09-replay-compare.sh [recording.txt ...]
#
# With no arguments, every fixtures/validation/ptp09-*/wire.txt (the raw
# recordings are in lunalux-evidence: copy or link them in). "before"
# is main's behaviour (the offset from the filtered path delay; tracking
# from acquisition's last frequency); "after" is this build's software
# profile. The same packets at the same instants go through both, so the
# difference is the code. Opens no socket; runs anywhere.
set -u
cd "$(dirname "$0")/.."
cargo build --release -q -p lunalux-ptpwatch || exit 1
BIN=target/release/lunalux-ptpwatch

if [ $# -eq 0 ]; then
    set -- fixtures/validation/ptp09-*/wire.txt
fi

summarise() {
    # lock losses after the first lock, the time out of lock after the
    # first lock, the locked share of the samples after the first lock,
    # the first lock's time, and p99 of |filtered offset| once locked
    awk -F, '
        /^event lock_lost/ { lost++ }
        /^event locked/ { if (match($0, /out_for_s=[0-9.]+/)) out += substr($0, RSTART + 10, RLENGTH - 10) }
        /^local_ns,/ { csv = 1; next }
        csv && NF > 6 {
            if (!t0) t0 = $1
            if ($6 == "LOCKED" && !seen) { seen = 1; first = ($1 - t0) / 1e9 }
            if (seen) { n++; if ($6 == "LOCKED") locked++; a = $3 < 0 ? -$3 : $3; off[n] = a }
        }
        END {
            # p99 by nearest rank
            m = n; for (i = 1; i <= m; i++) for (j = i + 1; j <= m; j++) if (off[j] < off[i]) { x = off[i]; off[i] = off[j]; off[j] = x }
            k = int(0.99 * m + 0.999); if (k < 1) k = 1
            printf "%d lost %4.1fs out, lock@%4.1fs, p99 %5.1fus", lost, out, first, m ? off[k] / 1e3 : 0
        }
    '
}

printf '%-46s  %-44s  %s\n' "recording" "before (main)" "after (PTP-09)"
for wire in "$@"; do
    before=$("$BIN" --replay "$wire" --events --csv --warmup-samples 0 \
        --offset-from path-delay --handover-mean 0 2>/dev/null | summarise)
    after=$("$BIN" --replay "$wire" --events --csv --warmup-samples 0 2>/dev/null | summarise)
    printf '%-46s  %-44s  %s\n' "$(basename "$(dirname "$wire")" | sed 's/^ptp09-//')" "$before" "$after"
done
