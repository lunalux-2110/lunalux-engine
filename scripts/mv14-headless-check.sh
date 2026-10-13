#!/bin/bash
# MV-14's acceptance, on the box: did LunaLux come up headless after a
# reboot, and was its wall re-sending within a minute?
#
#   bash scripts/mv14-headless-check.sh            after a reboot, logged in over ssh
#   bash scripts/mv14-headless-check.sh --analyze DIR    say a run's numbers again
#
# Before the reboot, once: `sudo lunalux-headless on`, and a wall with an
# output on (from LunaLux Settings on another machine, under Machines).
# Then reboot the box and do not log in at its desktop.
#
# Changes nothing. Reads the service, the engine's API and each wall's
# page, and writes everything to one folder:
#   ~/lunalux/scratch/mv14/<stamp>/
#     summary.txt        the verdict, and how long each step took from boot
#     service.txt        lunalux-headless status, systemctl show
#     journal.txt        the service's log since boot (if this account may read it)
#     status.json        the engine's /api/v1/status
#     engine.json        the engine's /api/v1/engine
#     wall-<port>.json   each wall's /api/v1/wall
#     wall-<port>.png    each wall's picture
#
# The owner's half, which no script can do: a converter shows the wall,
# and Settings on prawnstar changes a tile's route and the picture follows.
set -uo pipefail

WITHIN=60
SCRATCH="$HOME/lunalux/scratch/mv14"

analyze() {
    local dir="$1"
    cat "$dir/summary.txt"
}

if [ "${1:-}" = --analyze ]; then
    [ -n "${2:-}" ] || { echo "usage: $0 --analyze DIR" >&2; exit 2; }
    analyze "$2"
    exit 0
fi

DIR="$SCRATCH/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$DIR"
UNIT="lunalux-headless@$(id -un).service"
BENCH="$(command -v lunalux-bench || echo "$HOME/.local/bin/lunalux-bench")"

get() { curl -fsS --max-time 10 "$@"; }
field() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(eval(sys.argv[2]))" "$@" 2>/dev/null; }
since_boot() {
    # Seconds from boot to a systemd timestamp ("Thu 2026-10-01 10:00:05 EDT").
    local at
    at=$(date -d "$1" +%s 2>/dev/null) || { echo "?"; return; }
    echo $((at - BOOT))
}

BOOT=$(date -d "$(uptime -s)" +%s)
{
    echo "boot: $(uptime -s)"
    lunalux-headless status 2>&1 || "$HOME/.local/bin/lunalux-headless" status 2>&1
    systemctl show "$UNIT" -p ActiveState -p SubState -p ActiveEnterTimestamp -p NRestarts -p ExecMainStartTimestamp
} >"$DIR/service.txt" 2>&1
journalctl -b -u "$UNIT" -o short-iso --no-pager >"$DIR/journal.txt" 2>&1

URL=$("$BENCH" --check 2>/dev/null || echo "http://127.0.0.1:7810")
get "$URL/api/v1/status" >"$DIR/status.json" || echo '{}' >"$DIR/status.json"
get "$URL/api/v1/engine" >"$DIR/engine.json" || echo '{}' >"$DIR/engine.json"

active_at=$(systemctl show "$UNIT" -p ActiveEnterTimestamp --value)
{
    echo "MV-14 headless check, $(hostname), $(date)"
    echo "folder: $DIR"
    echo
    echo "boot                      $(uptime -s)"
    echo "engine service active     $(since_boot "$active_at") s after boot ($(systemctl is-active "$UNIT"))"
    echo "engine says headless      $(field "$DIR/status.json" 'd.get("headless")')"
    echo "engine page               $URL"
    echo
} >"$DIR/summary.txt"

verdict=FAIL
walls=0
for port in $(seq 7820 7859); do
    get "http://127.0.0.1:$port/api/v1/wall" >"$DIR/wall-$port.json" 2>/dev/null || { rm -f "$DIR/wall-$port.json"; continue; }
    walls=$((walls + 1))
    get "http://127.0.0.1:$port/api/v1/wall/snapshot" >"$DIR/wall-$port.png" 2>/dev/null || rm -f "$DIR/wall-$port.png"
    j="$DIR/wall-$port.json"
    name=$(field "$j" 'd["wall"]["name"]')
    id=$(field "$j" 'd["wall"]["id"]')
    # When the engine started this wall, and when its first output said it
    # was sending, from the service's log (if readable).
    started=$(grep -m1 "started wall $id " "$DIR/journal.txt" | cut -d' ' -f1)
    sending=$(grep -m1 -E "wall $id: .*(sending|composing the wall)" "$DIR/journal.txt" | cut -d' ' -f1)
    {
        echo "wall $id ($name), page :$port"
        echo "  headless               $(field "$j" 'd["window"]["headless"]')"
        echo "  starts with machine    $(field "$j" 'd["wall"]["open_at_login"]')"
        echo "  compressed output      $(field "$j" 'd["outputs"]["resend"]["state"]')"
        echo "  uncompressed output    $(field "$j" 'd["outputs"]["resend20"]["state"]')"
        echo "  tiles routed           $(field "$j" 'sum(1 for t in d["tiles"] if t.get("routed"))') of $(field "$j" 'len(d["tiles"])')"
        echo "  started by the engine  ${started:+$(since_boot "$started") s after boot}${started:-not in the log}"
        echo "  composing              ${sending:+$(since_boot "$sending") s after boot}${sending:-not in the log}"
        echo "  picture                $([ -s "$DIR/wall-$port.png" ] && echo "wall-$port.png" || echo "none")"
    } >>"$DIR/summary.txt"
    states=$(field "$j" '" ".join(d["outputs"][k]["state"] for k in ("resend","resend20"))')
    if [[ " $states " == *" sending "* ]]; then
        if [ -n "$sending" ] && [ "$(since_boot "$sending")" != "?" ] && [ "$(since_boot "$sending")" -le "$WITHIN" ]; then
            verdict=PASS
        elif [ -z "$sending" ] && [ "$verdict" != PASS ]; then
            verdict="SENDING (when it began is not in the log this account can read: see journal.txt)"
        fi
    fi
done
{
    echo
    [ "$walls" -gt 0 ] || echo "No wall answered on 7820-7859."
    echo "VERDICT: $verdict (a wall sending within $WITHIN s of boot)"
    echo
    echo "Still owed by eyes: a converter shows the wall; a route changed from"
    echo "Settings on another machine shows on it."
} >>"$DIR/summary.txt"
analyze "$DIR"
