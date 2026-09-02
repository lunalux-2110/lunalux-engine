#!/bin/bash
# Drive another LunaLux dev machine over SSH — start/stop tests, pull its
# run logs, push it the latest build — without that machine exposing one
# byte more to the network than it already does.
#
#   bash scripts/bench-remote.sh probe  <host>            # is it reachable?
#   bash scripts/bench-remote.sh run    <host> -- <cmd>   # run a command there
#   bash scripts/bench-remote.sh api    <host> <path>     # GET its Bench API
#   bash scripts/bench-remote.sh logs   <host> [dest]     # pull its L-01 run logs
#   bash scripts/bench-remote.sh update <host>            # dev-update.sh, remotely
#
# The security posture is the point (R-30, ADR 0020): Bench's page API
# binds 127.0.0.1 and stays that way. `api` reaches it by running curl
# *on the far machine* over SSH — the tunnel is authenticated by SSH
# keys, and nothing new listens anywhere. Logs come back over the same
# channel (L-01 deliberately does not serve them off-box).
#
# One-time per remote machine (the owner's hands, ~2 min):
#   1. System Settings -> General -> Sharing -> Remote Login: on.
#   2. From this Mac:  ssh-copy-id <user>@<host>.local   (password, once)
#   3. On the remote:  brew install gh && gh auth login  (for `update`)
#   4. Optional, for a lid-closed laptop:  keep it on power; macOS answers
#      SSH on power with the lid open. A Mini just works.
#
# `logs` pulls into fixtures/validation/remote-<host>/<stamp>/ by default,
# which is the results convention — a session can analyze straight from
# there. The 45-second cap on agent-attended measurement applies over SSH
# exactly as it does locally; long runs stay a human activity, and the
# script-then-analyze workflow is what `logs` exists to close.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1

CMD="${1:-}"; HOST="${2:-}"
[ -n "$CMD" ] && [ -n "$HOST" ] || {
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
SSH=(ssh -o ConnectTimeout=3 -o BatchMode=yes "$HOST")

case "$CMD" in
probe)
    if out=$("${SSH[@]}" 'echo "$(scutil --get LocalHostName): up"' 2>/dev/null); then
        echo "$out"
        "${SSH[@]}" 'v=$(cat "$HOME/Applications/LunaLux/VERSION" 2>/dev/null || echo none); echo "  LunaLux: $v"; pgrep -fq "LunaLux Bench.app" && echo "  Bench: running" || echo "  Bench: not running"'
    else
        echo "$HOST: unreachable (off, asleep, or Remote Login not set up)"; exit 1
    fi
    ;;
run)
    shift 2; [ "${1:-}" = "--" ] && shift
    "${SSH[@]}" "$@"
    ;;
api)
    PATH_ARG="${3:?usage: api <host> </api/...>}"
    "${SSH[@]}" "curl -s --max-time 5 'http://127.0.0.1:7810${PATH_ARG}'"
    ;;
logs)
    DEST="${3:-fixtures/validation/remote-${HOST}/$(date -u +%Y%m%dT%H%M%SZ)}"
    mkdir -p "$DEST"
    # The results folder is configurable; ask the machine rather than guess.
    REMOTE_RESULTS=$("${SSH[@]}" \
        'curl -s --max-time 5 http://127.0.0.1:7810/api/logging 2>/dev/null' \
        | /usr/bin/python3 -c 'import sys,json;print(json.load(sys.stdin).get("folder",""))' \
        2>/dev/null || true)
    [ -n "$REMOTE_RESULTS" ] || REMOTE_RESULTS="\$HOME/Library/Application Support/LunaLux/results/logs"
    rsync -az -e "ssh -o ConnectTimeout=3 -o BatchMode=yes" \
        "$HOST:$REMOTE_RESULTS/" "$DEST/" 2>/dev/null \
        || { echo "logs: nothing to pull from $HOST ($REMOTE_RESULTS)"; exit 1; }
    echo "logs: pulled to $DEST"
    find "$DEST" -name '*.jsonl' | head -5
    ;;
update)
    "${SSH[@]}" 'bash -s' < scripts/dev-update.sh
    ;;
*)
    echo "bench-remote: unknown command '$CMD'" >&2; exit 2
    ;;
esac
