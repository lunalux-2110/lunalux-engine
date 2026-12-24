# Shared by the run-and-hold bench scripts that patch a converter's
# receivers and then wait for a human (channel-map-check.sh,
# ptp02-embed-check.sh). Sourced, not run directly: the caller does
# `source scripts/lib-bench-receivers.sh` and then calls
# bench_disable_receivers with the connection API base and one "id:label"
# pair per receiver — at the start of the run to reset the bench, and again
# from its EXIT/INT trap so nothing is left patched.
#
# Why unpatch on the way out as well as reset on the way in (TOOL-01,
# bench 2026-09-23): a receiver left patched to a sender that then dies
# does not merely go quiet. converter A's SDI 1 *video* receiver wedges —
# afterwards it answers 400 to every request, unpatch and new-patch alike,
# and only a power-cycle clears it. That cost a converter reboot mid-bench.
# Resetting at the start of the next test cannot rescue a box that refuses
# the reset, so the rule is both: reset at the start (defence in depth, for
# whatever an earlier tool left behind) and never create the wedge.

# Set to 1 by bench_disable_receivers when the box refused with 400 — the
# wedged state. Read it if you want to say more than the note below.
BENCH_RECEIVERS_WEDGED=0

# One receiver. $1 = .../single/receivers, $2 = receiver id, $3 = label.
# Exactly one request, whatever the answer: a wedged receiver refuses
# every one of them, so retrying is just noise on the way to a reboot.
bench_disable_receiver() {
    local conn="$1" id="$2" label="$3" code
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 8 -X PATCH \
        -H 'Content-Type: application/json' \
        -d '{"master_enable":false,"activation":{"mode":"activate_immediate"}}' \
        "$conn/$id/staged")
    case "$code" in
        2??) echo "   unpatched $label -> $code" ;;
        400) echo "   unpatched $label -> 400, REFUSED (wedged)"
             BENCH_RECEIVERS_WEDGED=1 ;;
        000) echo "   unpatched $label -> no answer from the box; is it powered and on the network?" ;;
        *)   echo "   unpatched $label -> $code, unexpected" ;;
    esac
}

# The note a human needs when a receiver is already wedged. Printed once,
# by bench_disable_receivers, however many receivers refused.
bench_wedged_note() {
    echo
    echo "!! The converter answered 400 to the unpatch."
    echo "!!"
    echo "!! That is the wedged-receiver state (bench, 2026-09-23): a receiver"
    echo "!! left patched to a sender that has gone away refuses everything"
    echo "!! afterwards — unpatch and new-patch alike. No request clears it,"
    echo "!! which is why this is not retried."
    echo "!!"
    echo "!! Power-cycle the converter. The receiver comes back clean."
}

# $1 = .../single/receivers, then one "id:label" per receiver.
# Returns 1 if any receiver refused with 400, so a caller at the start of a
# run can stop rather than walk a human through a test that cannot patch.
bench_disable_receivers() {
    local conn="$1" pair
    shift
    BENCH_RECEIVERS_WEDGED=0
    for pair in "$@"; do
        bench_disable_receiver "$conn" "${pair%%:*}" "${pair##*:}"
    done
    [ "$BENCH_RECEIVERS_WEDGED" = 0 ] && return 0
    bench_wedged_note
    return 1
}
