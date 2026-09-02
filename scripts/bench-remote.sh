#!/bin/bash
# Drive another LunaLux dev machine — through the dispatcher's verb list,
# never a shell. The far machine's authorized_keys binds the automation
# key to ~/.lunalux/dispatch.sh with restrict,command=, so the transport
# is SSH but the *capability* is the dispatcher's enumerated verbs: this
# script could not run anything else even if it tried, and neither could
# a misbehaving session on this Mac. Enrollment (one command, no sudo,
# revocable by deleting one line) is scripts/remote/enroll.sh.
#
#   bash scripts/bench-remote.sh probe    <host>
#   bash scripts/bench-remote.sh api      <host> GET  /api/status
#   bash scripts/bench-remote.sh api      <host> POST /api/stop [< body.json]
#   bash scripts/bench-remote.sh run-tool <host> pattern|probe <args…>
#   bash scripts/bench-remote.sh stop     <host>
#   bash scripts/bench-remote.sh logs     <host> [dest]
#   bash scripts/bench-remote.sh update   <host>
#
# `logs` lands in fixtures/validation/remote-<host>/<stamp>/ — the results
# convention, so a session analyzes in place. The 45-second cap on
# agent-attended measurement applies over SSH exactly as locally.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1

CMD="${1:-}"; HOST="${2:-}"
[ -n "$CMD" ] && [ -n "$HOST" ] || { sed -n '10,17p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
SSH=(ssh -o ConnectTimeout=3 -o BatchMode=yes "$HOST")

case "$CMD" in
probe)   "${SSH[@]}" probe ;;
api)     METHOD="${3:?GET|POST}"; APIPATH="${4:?/api/...}"
         "${SSH[@]}" "api $METHOD $APIPATH" ;;
run-tool) shift 2; "${SSH[@]}" "run-tool $*" ;;
stop)    "${SSH[@]}" stop ;;
logs)
    DEST="${3:-fixtures/validation/remote-${HOST//[@.]/-}/$(date -u +%Y%m%dT%H%M%SZ)}"
    mkdir -p "$DEST"
    "${SSH[@]}" logs-tar | tar xzf - -C "$DEST"
    echo "logs: pulled to $DEST"
    find "$DEST" -name '*.jsonl' | head -5
    ;;
update)  "${SSH[@]}" update ;;
*) echo "bench-remote: unknown command '$CMD'" >&2; exit 2 ;;
esac
