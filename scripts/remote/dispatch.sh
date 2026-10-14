#!/bin/bash
# The only thing LunaLux's automation key can do on this machine.
#
# Installed at ~/.lunalux/dispatch.sh by scripts/remote/enroll.sh, and
# named in ~/.ssh/authorized_keys as:
#
#   restrict,command="$HOME/.lunalux/dispatch.sh" ssh-ed25519 AAAA… lunalux-bench-automation
#
# `restrict` disables pty allocation, port/agent/X11 forwarding — and
# `command=` means whatever the client asked to run is ignored: sshd runs
# this script instead, with the request in $SSH_ORIGINAL_COMMAND. So the
# automation key cannot open a shell, cannot read arbitrary files, cannot
# forward anything; it can do exactly the verbs below, and every request
# — allowed or refused — is appended to ~/.lunalux/dispatch.log for the
# owner to read.
#
# The verbs, deliberately enumerated (no generic "run a command"):
#   probe                          what machine, which build, is LunaLux up
#   api GET  /api/v1/…             read LunaLux's localhost-only page API
#   api POST /api/v1/… (allowlist)   start/stop runs, patch, toggle logging
#   run-tool pattern|probe <args>  launch a LunaLux CLI tool, --log forced on
#   stop                           stop LunaLux CLI tools started this way
#   reap                           kill orphaned viewer/pattern/probe (parent=launchd)
#   logs-tar                       the L-01 run-log folder, as a tarball on stdout
#   update                         ~/.lunalux/dev-update.sh (installed by enroll)
set -euo pipefail

# Non-interactive SSH does not load a shell profile; put Homebrew and the
# system dirs on PATH so gh/curl/python3 resolve the same as they do in a
# terminal.
export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:$PATH"

LX="$HOME/.lunalux"
BIN="$HOME/Applications/LunaLux/bin"
REQ="${SSH_ORIGINAL_COMMAND:-probe}"
mkdir -p "$LX"
printf '%s %s\n' "$(date -u +%FT%TZ)" "$REQ" >> "$LX/dispatch.log"

refuse() { echo "dispatch: refused: $1" >&2; exit 77; }

# One request, plain words. Shell metacharacters have no business in any
# verb below, so their presence is an attack or a bug — refuse either way.
case "$REQ" in *[';|&<>$`('']'*|*'('*) refuse "shell metacharacters";; esac
read -r -a A <<< "$REQ"

case "${A[0]:-}" in
probe)
    echo "$(scutil --get LocalHostName): up"
    echo "  Version: $(cat "$HOME/Applications/LunaLux/VERSION" 2>/dev/null || echo none)"
    # R-41: the engine is LunaLux.app from 0.4; LunaLux Bench.app before.
    if pgrep -fq "LunaLux.app/Contents/MacOS/lunalux|LunaLux Bench.app"; then
        echo "  LunaLux: running"
    else
        echo "  LunaLux: not running"
    fi
    ;;
api)
    METHOD="${A[1]:-}"; APIPATH="${A[2]:-}"
    [[ "$APIPATH" =~ ^/api/[A-Za-z0-9/_-]*$ ]] || refuse "path '$APIPATH'"
    case "$METHOD" in
    GET)
        curl -s --max-time 10 "http://127.0.0.1:7810$APIPATH"
        ;;
    POST)
        # Write access is the sharp edge, so it is an allowlist of the
        # operations remote testing actually needs — not "any POST".
        case "$APIPATH" in
        # R-41: the /api/v1/ names, and for one release the old ones.
        /api/v1/run|/api/v1/run/*|/api/v1/logging/set|/api/v1/connections/patch|/api/v1/connections/unpatch|\
        /api/run|/api/run/*|/api/logging/set|/api/connections/patch|/api/connections/unpatch)
            # Body (JSON) comes over stdin, capped so a stream cannot be
            # poured into curl's memory.
            curl -s --max-time 30 -X POST -H 'Content-Type: application/json' \
                --data-binary "@$(head -c 65536 > "$LX/body.tmp" && echo "$LX/body.tmp")" \
                "http://127.0.0.1:7810$APIPATH"
            rm -f "$LX/body.tmp"
            ;;
        *) refuse "POST $APIPATH is not on the allowlist" ;;
        esac
        ;;
    *) refuse "method '$METHOD'" ;;
    esac
    ;;
run-tool)
    TOOL="${A[1]:-}"
    case "$TOOL" in pattern|probe) ;; *) refuse "tool '$TOOL'" ;; esac
    # --log forced on: a remote run that leaves no file defeats the point.
    exec "$BIN/lunalux-$TOOL" "${A[@]:2}" --log
    ;;
stop)
    pkill -f "$BIN/lunalux-(pattern|probe)" 2>/dev/null \
        && echo "stopped" || echo "nothing running"
    ;;
logs-tar)
    # /api/v1/logging reports the bench/ subfolder as "directory"; its parent
    # is the per-tool logs/ root (probe/, pattern/, viewer/, bench/), which
    # is what a session wants — every tool's run, not only Bench's.
    BENCHDIR=$( { curl -sf --max-time 5 http://127.0.0.1:7810/api/v1/logging \
            || curl -sf --max-time 5 http://127.0.0.1:7810/api/logging; } 2>/dev/null \
        | /usr/bin/python3 -c 'import sys,json;print(json.load(sys.stdin).get("directory",""))' \
        2>/dev/null || true)
    if [ -n "$BENCHDIR" ] && [ -d "$BENCHDIR" ]; then
        RESULTS=$(dirname "$BENCHDIR")
    else
        RESULTS="$HOME/Library/Application Support/LunaLux/results/logs"
    fi
    [ -d "$RESULTS" ] || refuse "no run logs at $RESULTS"
    tar czf - -C "$RESULTS" .
    ;;
reap)
    # An orphaned viewer left by a re-patch (R-35) keeps rendering and
    # keeps its multicast memberships, invisibly doubling receive load.
    # Kill only tool processes whose parent is launchd (pid 1) — a
    # Bench-started one has Bench as its parent, and the Bench app itself
    # is never matched here.
    killed=0
    for pid in $(pgrep -f 'lunalux-(viewer-dev|pattern|probe)' 2>/dev/null); do
        ppid=$(ps -o ppid= -p "$pid" 2>/dev/null | tr -d ' ')
        if [ "$ppid" = "1" ]; then
            kill "$pid" 2>/dev/null && killed=$((killed + 1)) && echo "reaped orphan pid $pid"
        fi
    done
    [ "$killed" -eq 0 ] && echo "no orphaned tool processes"
    ;;
update)
    [ -x "$LX/dev-update.sh" ] || refuse "no updater installed; re-run enroll"
    exec bash "$LX/dev-update.sh"
    ;;
*)
    refuse "verb '${A[0]:-<empty>}'"
    ;;
esac
