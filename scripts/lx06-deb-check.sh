#!/bin/bash
# LX-06: the Ubuntu .deb installed, used, upgraded and removed on the-brain,
# with the owner's eyes on the screen.
#
#   bash scripts/lx06-deb-check.sh [host] [media-iface]
#
# Run it on this Mac, in a real terminal, while you can see the-brain's
# monitor. apt needs your password on the-brain; it asks through this
# terminal (ssh -t), up to three times: install, upgrade, remove.
#
# The steps:
#   1. Install the .deb. Check that the grants were made for you: the
#      capabilities, the clock group, the service running.
#   2. Open LunaLux Bench from the app grid (the TV). Turn PTP on in
#      Settings. The check reads back "hardware" timestamps and a lock,
#      and what DNS-SD found.
#   3. Open LunaLux Viewer from the app grid (the cat).
#   4. Upgrade to a newer build of the same .deb. The capabilities are
#      back on the new file and PTP is still hardware.
#   5. Remove it. Nothing left running, no files in /usr, and your
#      source build in ~/.local is byte-for-byte what it was.
#
# The dev launchers in ~/.local/share/applications have the same names as
# the packaged ones, and win (that is how the desktop resolves them). So
# for steps 2-3 they are moved aside, and put back when this ends,
# Ctrl-C included. So is the dev Bench's own user service (LX-07): in
# ~/.config/systemd/user it outranks the package's, so it is stopped and
# set aside before the install and put back, and started again, at the
# end. Nothing else of the dev install is touched.
#
# Every answer and reading lands in fixtures/validation/lx-06-deb/<stamp>/.
# No step waits more than 45 s on the machine; the waiting is on you.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

HOST="${1:-the-brain}"
RIFACE="${2:-ens6}"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/lx-06-deb/$STAMP"
RDIR="lunalux-lx06"
ASIDE="$RDIR/dev-launchers-aside"
UNIT_ASIDE="$RDIR/dev-unit-aside"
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

restore_launchers() {
    ssh "$HOST" "[ -d $ASIDE ] && mv -f $ASIDE/*.desktop ~/.local/share/applications/ 2>/dev/null; rmdir $ASIDE 2>/dev/null" 2>/dev/null
    ssh "$HOST" "[ -f $UNIT_ASIDE/lunalux-bench.service ] || exit 0
        mv -f $UNIT_ASIDE/lunalux-bench.service ~/.config/systemd/user/ && rmdir $UNIT_ASIDE
        systemctl --user daemon-reload
        systemctl --user is-active --quiet graphical-session.target && systemctl --user restart lunalux-bench.service" 2>/dev/null
}
trap 'restore_launchers; echo; echo "==> $OUT"; ls -1 "$OUT" | sed "s/^/    /"' EXIT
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
echo "## /usr files";   ls -li /usr/bin/lunalux-* 2>&1
echo "## capabilities"; getcap /usr/bin/lunalux-* 2>&1
echo "## groups (database, then this login)"; id -nG "$USER"; id -nG
echo "## /dev/ptp2";    getfacl -p /dev/ptp2 2>&1
echo "## service";      systemctl --user is-enabled lunalux-bench.service 2>&1
                        systemctl --user is-active lunalux-bench.service 2>&1
echo "## processes";    for l in /proc/[0-9]*/exe; do t=$(readlink "$l" 2>/dev/null) || continue
                            case "$t" in *lunalux*|*viewer-dev*) p=${l#/proc/}; echo "${p%/exe} $t";; esac; done
echo "## port 7810";    ss -ltnp 2>/dev/null | grep ':7810 ' || echo "nothing listening"
echo "## launchers";    ls -l /usr/share/applications/org.lunalux.* ~/.local/share/applications/org.lunalux.* 2>&1
echo "## dev install (sha256)"
sha256sum ~/.local/bin/lunalux-* ~/.local/bin/viewer-dev ~/.local/share/applications/org.lunalux.* 2>&1
SNAP
}

ptp_json() { ssh "$HOST" "curl -s --max-time 3 $BENCH_URL/node-service/v1/ptp"; }

{
    echo "# LX-06 check, $STAMP"
    echo "# host: $HOST ($(ssh "$HOST" 'lsb_release -ds; uname -r' | tr '\n' ' '))"
    echo "# packages: $(basename "$DEB_A"), $(basename "$DEB_B")"
    echo "# commit: $VERSION_RAW"
    echo ""
} > "$ANSWERS"

# ------------------------------------------------------------- 0. before
echo "==> 0/5  before: what is on $HOST now"
ssh "$HOST" "dpkg-query -W lunalux >/dev/null 2>&1" && {
    echo "   lunalux is already installed there; this check starts from a box without it."
    echo "   Remove it first:  ssh -t $HOST sudo apt remove -y lunalux"
    exit 1
}
snapshot 0-before.txt

# ------------------------------------------------------------ 1. install
echo ""
echo "==> 1/5  installing $(basename "$DEB_A") on $HOST (your password, once)"
ssh "$HOST" "[ -f ~/.config/systemd/user/lunalux-bench.service ] || exit 0
    systemctl --user stop lunalux-bench.service
    mkdir -p $UNIT_ASIDE && mv -f ~/.config/systemd/user/lunalux-bench.service $UNIT_ASIDE/
    systemctl --user daemon-reload
    echo '   (your dev Bench service is stopped and set aside until this ends)'"
ssh -t "$HOST" "sudo apt-get install -y ./$A 2>&1 | tee $RDIR/1-install.txt" || {
    echo "install failed"; exit 1; }
scp -q "$HOST:$RDIR/1-install.txt" "$OUT/"
sleep 3
snapshot 1-installed.txt
echo ""
sed -n '/## capabilities/,/## service/p' "$OUT/1-installed.txt" | sed 's/^/   /'
sed -n '/## service/,/## processes/p' "$OUT/1-installed.txt" | sed 's/^/   /'
ask "1. apt finished without an error, and asked you nothing else to do by hand?"

# ------------------------------------------------ 2. Bench from the grid
echo ""
echo "==> 2/5  LunaLux Bench from the app grid"
ssh "$HOST" "mkdir -p $ASIDE && mv -f ~/.local/share/applications/org.lunalux.*.desktop $ASIDE/ 2>/dev/null; true"
echo "   (your dev launchers are moved aside until this ends)"
cat <<T

  On $HOST's screen: press Super, type LunaLux.
    - LunaLux Bench is there with the TV icon (the Mac's Bench icon).
    - Click it: the browser opens the Bench page. No terminal, no second Bench.
    - In Settings, turn PTP on: follow, on $RIFACE, the domain the converter
      uses. Save.
T
ask "2a. LunaLux Bench in the grid with the TV icon, and the click opened the page?"
echo ""
echo "   Waiting for PTP to lock (at most 45 s)..."
for _ in $(seq 1 45); do
    ptp_json > "$OUT/2-ptp.json" 2>/dev/null
    grep -q '"locked": *true' "$OUT/2-ptp.json" && break
    sleep 1
done
python3 -m json.tool "$OUT/2-ptp.json" 2>/dev/null | grep -E '"(enabled|running|interface|domain|mechanism|timestamp_note|state|locked|offset_ns)"' | sed 's/^/   /'
ssh "$HOST" "curl -s --max-time 3 $BENCH_URL/api/catalog" > "$OUT/2-catalog.json"
# What Bench's own DNS-SD browse found: the catalog's device names.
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
echo "   What Bench's DNS-SD browse found:"
sed 's/^/     /' "$OUT/2-dnssd-devices.txt"
ask "2b. The Bench page shows PTP locked on hardware timestamps, and the devices you expect?"

# ------------------------------------------------ 3. Viewer from the grid
echo ""
echo "==> 3/5  LunaLux Viewer from the app grid"
cat <<T

  Press Super, type LunaLux, click LunaLux Viewer (the cat).
    - It opens the configured device's stream, or explains in a dialog why not.
    - The window has the cat icon in the dock.
T
ask "3. LunaLux Viewer opened from the grid, with the cat icon?"
ssh "$HOST" 'for l in /proc/[0-9]*/exe; do t=$(readlink $l 2>/dev/null); case "$t" in */lunalux-viewer-dev) echo "${l#/proc/} $t";; esac; done' > "$OUT/3-viewer-process.txt"
echo "   the viewer that ran: $(cat "$OUT/3-viewer-process.txt")"

# ------------------------------------------------------------ 4. upgrade
echo ""
echo "==> 4/5  upgrading to $(basename "$DEB_B") (your password)"
ssh -t "$HOST" "sudo apt-get install -y ./$B 2>&1 | tee $RDIR/4-upgrade.txt" || {
    echo "upgrade failed"; exit 1; }
scp -q "$HOST:$RDIR/4-upgrade.txt" "$OUT/"
sleep 3
snapshot 4-upgraded.txt
echo "   Waiting for PTP to lock again (at most 45 s)..."
for _ in $(seq 1 45); do
    ptp_json > "$OUT/4-ptp.json" 2>/dev/null
    grep -q '"locked": *true' "$OUT/4-ptp.json" && break
    sleep 1
done
echo "   inode before -> after, and capabilities after:"
grep 'lunalux-bench$' "$OUT/1-installed.txt" | awk '{print "     before: inode " $1}'
grep 'lunalux-bench$' "$OUT/4-upgraded.txt" | awk '{print "     after:  inode " $1}'
sed -n '/## capabilities/,/## groups/p' "$OUT/4-upgraded.txt" | grep bench | sed 's/^/     /'
python3 -m json.tool "$OUT/4-ptp.json" 2>/dev/null | grep -E '"(mechanism|state|locked)"' | sed 's/^/   /'
ask "4. After the upgrade, is Bench's page back, with PTP still locked on hardware?"

# ------------------------------------------------------------- 5. remove
echo ""
echo "==> 5/5  removing (your password)"
ssh "$HOST" "pkill -x lunalux-viewer-dev" 2>/dev/null
ssh -t "$HOST" "sudo apt-get remove -y lunalux 2>&1 | tee $RDIR/5-remove.txt" || {
    echo "remove failed"; exit 1; }
scp -q "$HOST:$RDIR/5-remove.txt" "$OUT/"
restore_launchers
sleep 2
snapshot 5-removed.txt
echo "   dev install, before vs after:"
if diff <(sed -n '/## dev install/,$p' "$OUT/0-before.txt") \
        <(sed -n '/## dev install/,$p' "$OUT/5-removed.txt") > "$OUT/5-dev-diff.txt"; then
    echo "     identical, byte for byte" | tee -a "$OUT/5-dev-diff.txt"
else
    sed 's/^/     /' "$OUT/5-dev-diff.txt"
fi
ssh "$HOST" 'export PATH=$HOME/.cargo/bin:$PATH
    echo "## dev bench:";  ~/.local/bin/lunalux-bench --check
    echo "## dev viewer:"; ~/.local/bin/lunalux-viewer-dev --version
    echo "## dev build:";  cd ~/lunalux-engine && timeout 45 cargo build --release --bin lunalux-probe 2>&1 | tail -2' \
    > "$OUT/5-dev-still-works.txt" 2>&1
sed 's/^/   /' "$OUT/5-dev-still-works.txt"
sed -n '/## processes/,/## launchers/p' "$OUT/5-removed.txt" | sed 's/^/   /'
cat <<T

  On $HOST's screen: Super, type LunaLux.
    - LunaLux Bench is gone from the grid.
    - LunaLux Viewer is still there: that is your dev copy's launcher, put back.
T
ask "5. Bench gone, nothing of the package left running, your dev LunaLux still there?"
echo ""
echo "   To install it again for daily use:"
echo "     ssh -t $HOST sudo apt install ./$A"
