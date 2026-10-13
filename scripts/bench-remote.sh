#!/bin/bash
# Drive another LunaLux dev machine — through the dispatcher's verb list,
# never a shell. The far machine's authorized_keys binds the automation
# key to ~/.lunalux/dispatch.sh with restrict,command=, so the transport
# is SSH but the *capability* is the dispatcher's enumerated verbs: this
# script could not run anything else even if it tried, and neither could
# a misbehaving session on this Mac. Enrollment (one command, no sudo,
# revocable by deleting one line) is scripts/remote/enroll.sh.
#
#   bash scripts/bench-remote.sh enroll   <host>   # once, right after ssh-copy-id
#   bash scripts/bench-remote.sh probe    <host>
#   bash scripts/bench-remote.sh api      <host> GET  /api/v1/status
#   bash scripts/bench-remote.sh api      <host> POST /api/v1/run/stop [< body.json]
#   bash scripts/bench-remote.sh run-tool <host> pattern|probe <args…>
#   bash scripts/bench-remote.sh stop     <host>
#   bash scripts/bench-remote.sh reap     <host>   # kill orphaned viewers left by a re-patch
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
enroll)
    # Runs from the dev Mac right after `ssh-copy-id`, while the key is
    # still an ordinary login key. Copies the dispatcher and updater over,
    # then rewrites authorized_keys to bind the key to the dispatcher with
    # restrict,command= — so the last thing this does is take away its own
    # shell. No remote gh needed (that is only for the `update` verb after).
    [ -f "$HOME/.ssh/id_ed25519.pub" ] || { echo "enroll: no automation key at ~/.ssh/id_ed25519.pub" >&2; exit 1; }
    KEY=$(cat "$HOME/.ssh/id_ed25519.pub")
    "${SSH[@]}" 'mkdir -p ~/.lunalux ~/.ssh && chmod 700 ~/.ssh && cat > ~/.lunalux/dispatch.sh' < scripts/remote/dispatch.sh
    "${SSH[@]}" 'cat > ~/.lunalux/dev-update.sh' < scripts/dev-update.sh
    "${SSH[@]}" "chmod 755 ~/.lunalux/*.sh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && grep -v lunalux-bench-automation ~/.ssh/authorized_keys > ~/.ssh/ak.tmp || true && printf 'restrict,command=\"%s/.lunalux/dispatch.sh\" %s\n' \"\$HOME\" '$KEY' >> ~/.ssh/ak.tmp && mv ~/.ssh/ak.tmp ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys"
    echo "enroll: $HOST is enrolled — its key is now restricted to the dispatcher."
    "${SSH[@]}" probe
    ;;
probe)   "${SSH[@]}" probe ;;
api)     METHOD="${3:?GET|POST}"; APIPATH="${4:?/api/v1/...}"
         "${SSH[@]}" "api $METHOD $APIPATH" ;;
run-tool) shift 2; "${SSH[@]}" "run-tool $*" ;;
stop)    "${SSH[@]}" stop ;;
reap)    "${SSH[@]}" reap ;;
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
