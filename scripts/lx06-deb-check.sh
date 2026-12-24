#!/bin/bash
# LX-06: the Ubuntu .deb installed, used, upgraded and removed on the Linux box,
# with the owner's eyes on the screen. LX-12 added step 4 (the bench-day
# crash) and a known starting state.
#
#   bash scripts/lx06-deb-check.sh [host] [media-iface]
#
# Run it on this Mac, in a real terminal, while you can see the Linux box's
# monitor. apt needs your password on the Linux box; it asks through this
# terminal (ssh -t), up to four times: install, upgrade, remove, purge.
#
# The steps:
#   1. Install the .deb. Check that the grants were made for you: the
#      capabilities, the clock group, the service running.
#   2. Open LunaLux Settings from the app grid (the TV). Turn PTP on in
#      Settings. The check reads back "hardware" timestamps and a lock,
#      and what DNS-SD found.
#   3. Open LunaLux Viewer from the app grid (the cat): its Dock icon, and
#      no endless busy cursor. The check says which binary the grid ran.
#   4. A Viewer window on the network (V-06): listed on Viewer's page and
#      advertised by the node. Route it over NMOS (IS-05, as a controller
#      would), quit Viewer (SIGTERM) and open it again: the window comes
#      back routed, with no crash — the bench day's "internal error"
#      (LX-12).
#   5. Upgrade to a newer build of the same .deb. The capabilities are
#      back on the new file and PTP is still hardware.
#   6. Remove it, the way an operator does (`apt remove`). The windows the
#      package had open close, and nothing of it is left running. Then
#      **purge** it (`apt purge`), so the box is left with no trace of the
#      package — not even dpkg's record of its configuration.
#
# A known starting state. The dev install and the package share one
# settings folder (~/.config/lunalux) — right for an operator upgrading,
# wrong for a check, where the package would inherit the dev install's
# routes and restart its sending rows (bench day, 2026-09-27). So for the
# check, the routing memory (nmos-node-state.active.json) and the started
# rows (pattern-rows.started.json) are set aside, and put back at the end.
# The settings themselves (config.toml: PTP, interface; viewer.json:
# Viewer's windows) are kept.
#
# The dev launchers in ~/.local/share/applications have the same names as
# the packaged ones, and win (that is how the desktop resolves them). So
# they are moved aside before the install — early, so the desktop has
# long forgotten them by step 2 — and put back when this ends. So is the
# dev engine's own user service (LX-07): in ~/.config/systemd/user it
# outranks the package's. Everything set aside comes back on any exit,
# Ctrl-C included. Nothing else of the dev install is touched.
#
# Processes are read by their command line (`ps`), never by
# /proc/<pid>/exe: the package's binaries carry file capabilities, which
# makes their /proc entries unreadable to the owner's own account. Before
# LX-12 this check could not see a single packaged process.
#
# Every answer and reading lands in fixtures/validation/lx-06-deb/<stamp>/.
# No step waits more than 45 s on the machine; the waiting is on you.
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1

HOST="${1:-${LUNALUX_LINUX}}"
RIFACE="${2:-ens6}"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/lx-06-deb/$STAMP"
RDIR="lunalux/scratch/lx06"  # LX-08: the layout's scratch
ASIDE="$RDIR/dev-launchers-aside"
UNIT_ASIDE="$RDIR/dev-unit-aside"
STATE_ASIDE="$RDIR/dev-state-aside"
STATE_FILES="nmos-node-state.active.json pattern-rows.started.json"
BENCH_URL="http://127.0.0.1:7810"

ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" true 2>/dev/null || {
    echo "cannot ssh $HOST" >&2; exit 1; }

# ------------------------------------------------------------ the packages
# The build under test, and the same build with a higher version for the
# upgrade step: a real version change, so dpkg replaces every file (and
# with it, the capabilities) exactly as a release upgrade would.
VERSION_RAW=$(git describe --tags --always --dirty)
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
    echo "commit first: the package version comes from the commit" >&2; exit 1
fi
bash scripts/build-deb.sh "$HOST" >/dev/null || { echo "build failed" >&2; exit 1; }
DEB_A=$(ls -t dist/lunalux_*_amd64.deb | head -1)
VERSION_A=$(basename "$DEB_A" | cut -d_ -f2)
LUNALUX_DEB_VERSION="$VERSION_A.1" bash scripts/build-deb.sh "$HOST" >/dev/null || {
    echo "upgrade build failed" >&2; exit 1; }
DEB_B="dist/lunalux_${VERSION_A}.1_amd64.deb"
[ -f "$DEB_B" ] || { echo "no $DEB_B" >&2; exit 1; }

mkdir -p "$OUT" || exit 1
ANSWERS="$OUT/owner-confirmation.txt"
ssh "$HOST" "mkdir -p $RDIR" || exit 1
scp -q "$DEB_A" "$DEB_B" "$HOST:$RDIR/" || exit 1
A="$RDIR/$(basename "$DEB_A")"
B="$RDIR/$(basename "$DEB_B")"

# Everything set aside for the check, put back. Safe to run twice, and on
# a check that stopped before setting anything aside.
restore_dev() {
    ssh "$HOST" "[ -d $ASIDE ] && mv -f $ASIDE/*.desktop ~/.local/share/applications/ 2>/dev/null; rmdir $ASIDE 2>/dev/null" 2>/dev/null
    # The state the package wrote during the check goes; the dev
    # install's own comes back (or none, if it had none).
    ssh "$HOST" "[ -d $STATE_ASIDE ] || exit 0
        for f in $STATE_FILES; do
            rm -f ~/.config/lunalux/\$f
            [ -f $STATE_ASIDE/\$f ] && mv -f $STATE_ASIDE/\$f ~/.config/lunalux/
        done
        rmdir $STATE_ASIDE" 2>/dev/null
    ssh "$HOST" "[ -f $UNIT_ASIDE/lunalux.service ] || exit 0
        mv -f $UNIT_ASIDE/lunalux.service ~/.config/systemd/user/ && rmdir $UNIT_ASIDE
        systemctl --user daemon-reload
        systemctl --user is-active --quiet graphical-session.target && systemctl --user restart lunalux.service" 2>/dev/null
}
trap 'restore_dev; echo; echo "==> $OUT"; ls -1 "$OUT" | sed "s/^/    /"' EXIT
trap 'exit 130' INT TERM

ask() {
    local answer
    echo ""
    read -r -p "  $1
  [y / n, and anything you want to add] > " answer
    printf '%s\n  -> %s\n\n' "$1" "${answer:-(no answer)}" >> "$ANSWERS"
}

# The machine's LunaLux-relevant state, as one file per moment.
snapshot() {
    ssh "$HOST" 'bash -s' > "$OUT/$1" 2>&1 <<'SNAP'
echo "## package";      dpkg-query -W -f='${Status} ${Version}\n' lunalux 2>&1
echo "## /usr files";   ls -li /usr/bin/lunalux /usr/bin/lunalux-* 2>&1
echo "## capabilities"; getcap /usr/bin/lunalux /usr/bin/lunalux-* 2>&1
echo "## groups (database, then this login)"; id -nG "$USER"; id -nG
echo "## /dev/ptp2";    getfacl -p /dev/ptp2 2>&1
echo "## service";      systemctl --user is-enabled lunalux.service 2>&1
                        systemctl --user is-active lunalux.service 2>&1
echo "## processes (command lines: /usr/bin is the package, ~/.local/bin the dev install)"
ps -eo pid=,args= | grep -E '(/|^ *[0-9]+ )(lunalux|lunalux-[a-z-]+|viewer-dev)( |$)' | grep -v -E 'grep|bash -s' || echo "none"
echo "## port 7810";    ss -ltnp 2>/dev/null | grep ':7810 ' || echo "nothing listening"
echo "## launchers";    ls -l /usr/share/applications/org.lunalux.* ~/.local/share/applications/org.lunalux.* 2>&1
echo "## dev install (sha256)"
sha256sum ~/.local/bin/lunalux ~/.local/bin/lunalux-* ~/.local/bin/viewer-dev ~/.local/share/applications/org.lunalux.* 2>&1
SNAP
}

# Crashes of anything LunaLux since the check began: the kernel logs
# every segfault, readable by the owner's account (adm).
crashes_since() {
    ssh "$HOST" "journalctl -k --since '$1' --no-pager -o short 2>/dev/null | grep -E 'lunalux|viewer-dev' | grep -E 'segfault|general protection|trap' || true"
}

ptp_json() { ssh "$HOST" "curl -s --max-time 3 $BENCH_URL/node-service/v1/ptp"; }

{
    echo "# LX-06/LX-12 check, $STAMP"
    echo "# host: $HOST ($(ssh "$HOST" 'lsb_release -ds; uname -r' | tr '\n' ' '))"
    echo "# packages: $(basename "$DEB_A"), $(basename "$DEB_B")"
    echo "# commit: $VERSION_RAW"
    echo "# ends with: apt remove (step 6), then apt purge"
    echo ""
} > "$ANSWERS"
CHECK_START=$(ssh "$HOST" "date '+%Y-%m-%d %H:%M:%S'")

# ------------------------------------------------------------- 0. before
echo "==> 0/6  before: what is on $HOST now"
ssh "$HOST" "dpkg-query -W -f='\${Status}' lunalux 2>/dev/null | grep -q 'ok installed'" && {
    echo "   lunalux is already installed there; this check starts from a box without it."
    echo "   Remove it first:  ssh -t $HOST sudo apt purge -y lunalux"
    exit 1
}
snapshot 0-before.txt

echo "   Setting your dev install aside for the check (all of it comes back at the end):"
ssh "$HOST" "if [ -f ~/.config/systemd/user/lunalux.service ]; then
        systemctl --user stop lunalux.service
        mkdir -p $UNIT_ASIDE && mv -f ~/.config/systemd/user/lunalux.service $UNIT_ASIDE/
        systemctl --user daemon-reload
        echo '     - the dev LunaLux service, stopped'
    fi
    mkdir -p $STATE_ASIDE
    for f in $STATE_FILES; do
        [ -f ~/.config/lunalux/\$f ] && mv -f ~/.config/lunalux/\$f $STATE_ASIDE/ && echo \"     - ~/.config/lunalux/\$f (routes / started rows)\"
    done
    mkdir -p $ASIDE && mv -f ~/.local/share/applications/org.lunalux.*.desktop $ASIDE/ 2>/dev/null \
        && echo '     - the dev launchers (LunaLux Settings / Viewer / Multiview / Sender in the grid)'
    true"

# ------------------------------------------------------------ 1. install
echo ""
echo "==> 1/6  installing $(basename "$DEB_A") on $HOST (your password, once)"
ssh -t "$HOST" "sudo apt-get install -y ./$A 2>&1 | tee $RDIR/1-install.txt" || {
    echo "install failed"; exit 1; }
scp -q "$HOST:$RDIR/1-install.txt" "$OUT/"
sleep 3
snapshot 1-installed.txt
echo ""
sed -n '/## capabilities/,/## service/p' "$OUT/1-installed.txt" | sed 's/^/   /'
sed -n '/## service/,/## processes/p' "$OUT/1-installed.txt" | sed 's/^/   /'
crashes_since "$CHECK_START" | tee "$OUT/1-crashes.txt" | sed 's/^/   CRASH: /'
ask "1. apt finished without an error, no \"internal error\" dialog, and nothing to do by hand?"

# ------------------------------------------------ 2. Settings from the grid
echo ""
echo "==> 2/6  LunaLux Settings from the app grid"
cat <<T

  On $HOST's screen: press Super, type LunaLux.
    - LunaLux Settings is there with the TV icon (the Mac's Settings icon),
      and LunaLux Sender with the colour bars.
    - Click Settings: its window opens on the page. No terminal, no second LunaLux.
    - Under PTP clock, turn PTP on: follow, on $RIFACE, the domain the converter
      uses. Save.
T
ask "2a. LunaLux Settings (the TV) and LunaLux Sender (the bars) in the grid, and Settings opened the page?"
echo ""
echo "   Waiting for PTP to lock (at most 45 s)..."
for _ in $(seq 1 45); do
    ptp_json > "$OUT/2-ptp.json" 2>/dev/null
    grep -q '"locked": *true' "$OUT/2-ptp.json" && break
    sleep 1
done
python3 -m json.tool "$OUT/2-ptp.json" 2>/dev/null | grep -E '"(enabled|running|interface|domain|mechanism|timestamp_note|state|locked|offset_ns)"' | sed 's/^/   /'
ssh "$HOST" "curl -s --max-time 3 $BENCH_URL/api/v1/catalog" > "$OUT/2-catalog.json"
# What the engine's own DNS-SD browse found: the catalog's device names.
python3 - "$OUT/2-catalog.json" > "$OUT/2-dnssd-devices.txt" 2>&1 <<'PY'
import json, sys
def names(node):
    if isinstance(node, dict):
        for key in ("label", "name"):
            if isinstance(node.get(key), str):
                yield node[key]
        for value in node.values():
            yield from names(value)
    elif isinstance(node, list):
        for value in node:
            yield from names(value)
try:
    found = sorted(set(names(json.load(open(sys.argv[1])))))
except Exception as e:
    found = [f"(could not read the catalog: {e})"]
print("\n".join(found) or "(nothing discovered)")
PY
echo "   What the engine's DNS-SD browse found:"
sed 's/^/     /' "$OUT/2-dnssd-devices.txt"
ask "2b. The Settings page shows PTP locked on hardware timestamps, and the devices you expect?"

# ------------------------------------------------ 3. Viewer from the grid
echo ""
echo "==> 3/6  LunaLux Viewer from the app grid"
cat <<T

  Press Super, type LunaLux, click LunaLux Viewer (the cat).
    - A window opens, named, showing NO SIGNAL until something is routed.
    - The cat icon is in the Dock while it is open.
    - The mouse pointer is a normal arrow within a few seconds, not a
      spinner that never stops.
T
ask "3. Viewer opened from the grid, with the cat in the Dock and no endless spinner?"
ssh "$HOST" "ps -eo pid=,args= | grep -E 'lunalux-viewer-dev' | grep -v grep" > "$OUT/3-viewer-process.txt"
echo "   the viewer that ran:"
sed 's/^/     /' "$OUT/3-viewer-process.txt"
if grep -q '/.local/bin/' "$OUT/3-viewer-process.txt"; then
    echo "   NOTE: the grid started your source build (~/.local/bin), not the package's."
    echo "         Step 3's answer is about the dev copy. Recorded."
    echo "   NOTE: the grid ran the dev copy (~/.local/bin)" >> "$OUT/3-viewer-process.txt"
elif ! grep -q '/usr/bin/lunalux-viewer-dev' "$OUT/3-viewer-process.txt"; then
    echo "   NOTE: no viewer is running now."
fi

# ------------------------- 4. a Viewer window on the network, quit, back
# V-06: Viewer is one application. It keeps its windows (viewer.json), and
# each window that is open is on NMOS through the node service as
# `lunalux-viewer:window/<id>`, labelled `<machine>.viewer.<name>`. The
# engine opens nothing for a route any more.
#
# What step 4 proved about slots, proved about windows: a window the
# operator made is listed on Viewer's page and advertised by the node; a
# route to it is made over IS-05, as a controller does; Viewer is quit
# (SIGTERM) and opened again with that route waiting, which is the
# bench-day crash's moment — the window's GPU start-up and the codec's at
# once (LX-12). A PyroWave stream when this account has the codec,
# otherwise uncompressed; a quiet group, so the window shows NO SIGNAL.
#
# Viewer is started with `systemd-run --user`, bare, as its icon would:
# the user manager has the desktop session's display, and ssh does not.
# At most 41 s of waiting on the machine, in the worst case.
echo ""
echo "==> 4/6  a Viewer window on the network, routed, then Viewer quit and reopened"
ssh "$HOST" "cat > $RDIR/viewer-check.py" <<'PY'
import glob, json, os, subprocess, sys, urllib.request

def get(url, timeout=2):
    with urllib.request.urlopen(url, timeout=timeout) as r:
        return json.load(r)

def address(iface):
    return subprocess.run(["ip", "-4", "-o", "addr", "show", iface], capture_output=True,
                          text=True).stdout.split()[3].split("/")[0]

def node(iface):
    status = get("http://127.0.0.1:7810/api/v1/status", 3)
    port = next(n["port"] for n in status["nodes"]["found"] if n.get("is_self"))
    return f"http://{address(iface)}:{port}"

def viewer_port():
    # viewer.json's page_port first (Viewer writes down the port it really
    # got), then 7815 and the ports after it.
    ports = []
    try:
        ports.append(int(json.load(open(os.path.expanduser(
            "~/.config/lunalux/viewer.json"))).get("page_port", 7815)))
    except Exception:
        pass
    for port in ports + [p for p in range(7815, 7836) if p not in ports]:
        try:
            answer = get(f"http://127.0.0.1:{port}/api/v1/viewer", 1)
        except Exception:
            continue
        if isinstance(answer, dict) and isinstance(answer.get("windows"), list):
            return port
    return None

what, *args = sys.argv[1:]
if what == "port":
    print(viewer_port() or "")
elif what == "windows":
    for w in get(f"http://127.0.0.1:{args[0]}/api/v1/viewer")["windows"]:
        state = w.get("state") or {}
        print(f"{w['id']}\t{'open' if w.get('open') else 'closed'}\t"
              f"{'on-network' if state.get('on_network') else 'off-network'}\t{w['name']}")
elif what == "advertised":
    iface, name = args
    for r in get(f"{node(iface)}/x-nmos/node/v1.3/receivers", 3):
        if r["label"].endswith("viewer." + name):
            print(f"{r['id']}\t{r['label']}")
            break
elif what == "route":
    iface, receiver = args
    addr = address(iface)
    pyrowave = glob.glob(os.path.expanduser("~/.local/share/lunalux/codecs/*pyrowave*")) or \
        glob.glob(os.path.expanduser("~/Library/Application Support/LunaLux/codecs/*pyrowave*"))
    encoding, fmtp = (("pyrowave", "sampling=YCbCr-4:4:4;width=1920;height=1080;exactframerate=60;"
                       "depth=10;colorimetry=BT709;SSN=ST2110-22:2019;TP=2110TPW")
                      if pyrowave else
                      ("raw", "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60;"
                       "depth=10;colorimetry=BT709;PM=2110GPM;SSN=ST2110-20:2017;TP=2110TPN"))
    sdp = "\r\n".join([
        "v=0", f"o=- 1 0 IN IP4 {addr}", "s=LX-12 check (a quiet group)", "t=0 0",
        "m=video 5004 RTP/AVP 97", "c=IN IP4 239.21.99.12/64",
        f"a=source-filter: incl IN IP4 239.21.99.12 {addr}",
        f"a=rtpmap:97 {encoding}/90000", f"a=fmtp:97 {fmtp}",
        "a=ts-refclk:localmac=00-00-00-00-00-00", "a=mediaclk:direct=0", "a=sendonly", ""])
    body = json.dumps({"master_enable": True, "activation": {"mode": "activate_immediate"},
                       "transport_file": {"type": "application/sdp", "data": sdp}}).encode()
    req = urllib.request.Request(
        f"{node(iface)}/x-nmos/connection/v1.1/single/receivers/{receiver}/staged",
        data=body, method="PATCH", headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        print(f"patched: HTTP {r.status}, {encoding}")
elif what == "active":
    iface, receiver = args
    active = get(f"{node(iface)}/x-nmos/connection/v1.1/single/receivers/{receiver}/active", 3)
    print("routed" if active.get("master_enable") else "not routed")
PY
# The Viewer app: bare, by path (systemd-run) or by name (the grid's
# launcher). A Watch window carries --sdp and is not it.
viewer_pid() { ssh "$HOST" "pgrep -f -- '^(/usr/bin/)?lunalux-viewer-dev\$' | head -1"; }
viewer_check() { ssh "$HOST" "python3 $RDIR/viewer-check.py $*" 2>>"$OUT/4-errors.txt"; }
# Viewer's page, waited for at most $1 seconds.
viewer_page() {
    local port=""
    for _ in $(seq 1 "$1"); do
        port=$(viewer_check port)
        [ -n "$port" ] && break
        sleep 1
    done
    echo "$port"
}
launch_viewer() {
    ssh "$HOST" "systemd-run --user --collect --quiet /usr/bin/lunalux-viewer-dev" \
        >>"$OUT/4-errors.txt" 2>&1
}

ROUTE_START=$(ssh "$HOST" "date '+%Y-%m-%d %H:%M:%S'")
PID=$(viewer_pid)
if [ -n "$PID" ]; then
    echo "   Viewer from step 3 is running (pid $PID)."
else
    echo "   Opening LunaLux Viewer, bare, as its icon would."
    launch_viewer
fi
VPORT=$(viewer_page 10)
WINDOW=""
if [ -z "$VPORT" ]; then
    echo "   Viewer's page did not answer within 10 s (7815-7835); step 4 skipped."
    ssh "$HOST" "ps -eo pid=,args= | grep lunalux-viewer-dev | grep -v grep" > "$OUT/4-viewer-process.txt"
else
    echo "   Viewer's page: http://127.0.0.1:$VPORT/"
    viewer_check windows "$VPORT" > "$OUT/4-windows.txt"
    if ! grep -q $'\topen\t' "$OUT/4-windows.txt"; then
        cat <<T

  Viewer has no open window yet. On $HOST: in Viewer, choose New window
  (Ctrl+N, or on its page http://127.0.0.1:$VPORT/), and name it.
T
        read -r -p "  Press Enter when the window is open. > " _
        viewer_check windows "$VPORT" > "$OUT/4-windows.txt"
    fi
    echo "   Viewer's windows (id, open, NMOS, name):"
    sed 's/^/     /' "$OUT/4-windows.txt"
    WINDOW=$(awk -F'\t' '$2 == "open" {print $4; exit}' "$OUT/4-windows.txt")
fi

RECEIVER=""
if [ -n "$WINDOW" ]; then
    for _ in $(seq 1 6); do
        viewer_check advertised "$RIFACE" "'$WINDOW'" > "$OUT/4-advertised.txt"
        [ -s "$OUT/4-advertised.txt" ] && break
        sleep 1
    done
    RECEIVER=$(cut -f1 "$OUT/4-advertised.txt")
    if [ -n "$RECEIVER" ]; then
        echo "   the node advertises it: $(cut -f2 "$OUT/4-advertised.txt")"
        viewer_check route "$RIFACE" "$RECEIVER" | tee "$OUT/4-route.txt" | sed 's/^/   /'
    else
        echo "   the node does NOT advertise a receiver labelled …viewer.$WINDOW"
    fi
fi

if [ -n "$RECEIVER" ]; then
    cat <<T

  On $HOST's screen: the "$WINDOW" window shows NO SIGNAL (the group is a
  quiet one). Watch it: the check now quits Viewer, and opens it again
  with the route waiting.
T
    sleep 2
    PID=$(viewer_pid)
    ssh "$HOST" "kill -TERM $PID"
    gone=""
    for _ in $(seq 1 5); do
        sleep 1
        [ -z "$(viewer_pid)" ] && { gone=yes; break; }
    done
    left=""
    [ -z "$(viewer_check advertised "$RIFACE" "'$WINDOW'")" ] && left=yes
    echo "   SIGTERM: Viewer $( [ "$gone" = yes ] && echo "quit" || echo "was STILL RUNNING 5 s later"), \
its window $( [ "$left" = yes ] && echo "left the network" || echo "is STILL ADVERTISED")" \
        | tee "$OUT/4-quit.txt"
    launch_viewer
    VPORT=$(viewer_page 12)
    came_back=""
    for _ in $(seq 1 6); do
        [ -n "$(viewer_check advertised "$RIFACE" "'$WINDOW'")" ] && { came_back=yes; break; }
        sleep 1
    done
    routed=$(viewer_check active "$RIFACE" "$RECEIVER")
    echo "   reopened: the \"$WINDOW\" window $( [ "$came_back" = yes ] && echo "is back on the network" || echo "did NOT come back"), ${routed:-route unknown}" \
        | tee -a "$OUT/4-quit.txt"
    [ -n "$VPORT" ] && viewer_check windows "$VPORT" > "$OUT/4-windows-after.txt"
    crashes_since "$ROUTE_START" | tee "$OUT/4-crashes.txt" | sed 's/^/   CRASH: /'
    [ -s "$OUT/4-crashes.txt" ] || echo "   no crash in the kernel log since the route" | tee -a "$OUT/4-quit.txt"
    ask "4. Viewer closed on the quit, the \"$WINDOW\" window came back routed, and no error dialog appeared?"
else
    echo "   no window to route; the rest of step 4 skipped (see $OUT/4-*.txt)"
fi

# ------------------------------------------------------------ 5. upgrade
echo ""
echo "==> 5/6  upgrading to $(basename "$DEB_B") (your password)"
ssh -t "$HOST" "sudo apt-get install -y ./$B 2>&1 | tee $RDIR/5-upgrade.txt" || {
    echo "upgrade failed"; exit 1; }
scp -q "$HOST:$RDIR/5-upgrade.txt" "$OUT/"
sleep 3
snapshot 5-upgraded.txt
echo "   Waiting for PTP to lock again (at most 45 s)..."
for _ in $(seq 1 45); do
    ptp_json > "$OUT/5-ptp.json" 2>/dev/null
    grep -q '"locked": *true' "$OUT/5-ptp.json" && break
    sleep 1
done
echo "   inode before -> after, and capabilities after:"
grep 'lunalux$' "$OUT/1-installed.txt" | awk '{print "     before: inode " $1}'
grep 'lunalux$' "$OUT/5-upgraded.txt" | awk '{print "     after:  inode " $1}'
sed -n '/## capabilities/,/## groups/p' "$OUT/5-upgraded.txt" | grep -E "lunalux( |$)" | sed 's/^/     /'
python3 -m json.tool "$OUT/5-ptp.json" 2>/dev/null | grep -E '"(mechanism|state|locked)"' | sed 's/^/   /'
ask "5. After the upgrade, is the Settings page back, with PTP still locked on hardware?"

# ------------------------------------------------------------- 6. remove
# Nothing is closed by hand first: closing the package's windows is the
# prerm's job, and this is where it is checked. The dev install stays
# set aside until the owner has looked, so its own windows cannot be
# mistaken for the package's.
echo ""
echo "==> 6/6  apt remove (your password), as an operator would"
ssh "$HOST" "ps -eo pid=,args= | grep -E '^ *[0-9]+ /usr/bin/lunalux-' | grep -v grep" > "$OUT/6-running-before-remove.txt"
echo "   running from the package before the removal:"
sed 's/^/     /' "$OUT/6-running-before-remove.txt"
ssh -t "$HOST" "sudo apt-get remove -y lunalux 2>&1 | tee $RDIR/6-remove.txt" || {
    echo "remove failed"; exit 1; }
scp -q "$HOST:$RDIR/6-remove.txt" "$OUT/"
sleep 2
snapshot 6-removed.txt
sed -n '/## processes/,/## port/p' "$OUT/6-removed.txt" | sed 's/^/   /'
cat <<T

  On $HOST's screen: every LunaLux window the package had open has
  closed — LunaLux Viewer and its "${WINDOW:-routed}" window.
  (A browser tab showing the Settings page stays: it is the browser's.)
  Super, type LunaLux: nothing is there (your dev launchers are still
  set aside).
T
ask "6. The package's windows closed, and nothing LunaLux is left in the grid?"

echo ""
echo "   apt purge (your password): no record of the package left at all"
ssh -t "$HOST" "sudo apt-get purge -y lunalux 2>&1 | tee $RDIR/6-purge.txt" || echo "   purge failed"
scp -q "$HOST:$RDIR/6-purge.txt" "$OUT/" 2>/dev/null
ssh "$HOST" "dpkg-query -W -f='\${Status}\n' lunalux 2>&1" | sed 's/^/   dpkg says: /' | tee "$OUT/6-purged.txt"
crashes_since "$CHECK_START" > "$OUT/6-crashes-whole-check.txt"
echo "   crashes in the whole check: $( [ -s "$OUT/6-crashes-whole-check.txt" ] && wc -l < "$OUT/6-crashes-whole-check.txt" || echo none)"

# ----------------------------------------------- the dev install, back
restore_dev
sleep 2
snapshot 7-dev-restored.txt
echo "   dev install, before vs after:"
if diff <(sed -n '/## dev install/,$p' "$OUT/0-before.txt") \
        <(sed -n '/## dev install/,$p' "$OUT/7-dev-restored.txt") > "$OUT/7-dev-diff.txt"; then
    echo "     identical, byte for byte" | tee -a "$OUT/7-dev-diff.txt"
else
    sed 's/^/     /' "$OUT/7-dev-diff.txt"
fi
ssh "$HOST" 'export PATH=$HOME/.cargo/bin:$PATH
    echo "## dev engine:"; ~/.local/bin/lunalux --check
    echo "## dev viewer:"; ~/.local/bin/lunalux-viewer-dev --version
    echo "## dev build:";  cd ~/lunalux/engine && timeout 45 cargo build --release --bin lunalux-probe 2>&1 | tail -2' \
    > "$OUT/7-dev-still-works.txt" 2>&1
sed 's/^/   /' "$OUT/7-dev-still-works.txt"
cat <<T

  Your dev install is back: its launchers, its LunaLux service, its routes
  and its sending rows. Super, type LunaLux: your dev copies are there.
T
ask "7. Your dev LunaLux is back as you left it?"
echo ""
echo "   To install the package again for daily use:"
echo "     ssh -t $HOST sudo apt install ./$A"
