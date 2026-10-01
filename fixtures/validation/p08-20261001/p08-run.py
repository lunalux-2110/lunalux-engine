"""P-08 acceptance: a pattern with no --dest keeps out of Settings' Pattern 1.

    python3 p08-run.py PATTERN_BIN OUTDIR

prawnstar: Settings' "Pattern 1" already sending (239.21.10.1:5004, the
default send group). This runs PATTERN_BIN (the branch's build) as
`gradient` with **no --dest**, on this machine's own settings, and reads
where it chose to send from the SDP it wrote. lab-brat runs the installed
wall, 2x2, in a held ssh session; tile 1 is PATCHed (IS-05) to Pattern 1,
tile 2 to the new pattern, tiles 3-4 unrouted. The wall's own closing
lines count each tile's frames; its --snapshot is the picture. <= 45 s.
Adapted from mv28-run.py.
"""
import json, os, subprocess, sys, time, urllib.request

PATTERN, OUT = sys.argv[1], sys.argv[2]
os.makedirs(OUT, exist_ok=True)
HOST = "lab-brat"
NODE = "http://10.0.0.99:7811"
OWN_NODE = "http://10.0.0.100:7811"
WALL = ("mkdir -p /tmp/p08 && ~/Applications/LunaLux/bin/lunalux-multiview --layout 2x2 "
        "--duration 22 --snapshot /tmp/p08/wall.png --snapshot-after 16")


def get(url):
    with urllib.request.urlopen(url, timeout=5) as r:
        return r.read()


def patch(url, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method="PATCH",
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        return r.status


# Pattern 1, as this machine's node advertises it.
senders = json.loads(get(f"{OWN_NODE}/x-nmos/node/v1.3/senders"))
p1 = next(s for s in senders if s["label"].endswith(".Pattern 1"))
p1_sdp = get(p1["manifest_href"]).decode()
open(f"{OUT}/pattern1.sdp", "w").write(p1_sdp)

started = time.time()
pattern = subprocess.Popen(
    [PATTERN, "gradient", "--size", "1280x720", "--rate", "60", "--moving",
     "--sdp-out", f"{OUT}/p08.sdp", "--duration", "40", "--interval", "5", "--no-nmos"],
    stdout=open(f"{OUT}/pattern-stats.txt", "w"), stderr=open(f"{OUT}/pattern-said.txt", "w"))
while not os.path.exists(f"{OUT}/p08.sdp") and time.time() - started < 10:
    time.sleep(0.2)
time.sleep(0.3)
p08_sdp = open(f"{OUT}/p08.sdp").read()
group = lambda sdp: next(l for l in sdp.splitlines() if l.startswith("c="))
print("Pattern 1:", group(p1_sdp))
print("new pattern:", group(p08_sdp))
print("it said:", open(f"{OUT}/pattern-said.txt").read().strip())

wall = subprocess.Popen(["ssh", HOST, WALL], stdout=open(f"{OUT}/wall.txt", "w"),
                        stderr=subprocess.STDOUT)
tiles = []
deadline = time.time() + 15
while time.time() < deadline:
    try:
        receivers = json.loads(get(f"{NODE}/x-nmos/node/v1.3/receivers"))
        tiles = sorted([r for r in receivers if r.get("format") == "urn:x-nmos:format:video"
                        and "multiviewer" in json.dumps(r)], key=lambda r: r["label"])
        if len(tiles) >= 4:
            break
    except Exception:
        pass
    time.sleep(0.5)
print(f"{len(tiles)} tile receivers: {[t['label'] for t in tiles]}")
devices = {d["id"]: d for d in json.loads(get(f"{NODE}/x-nmos/node/v1.3/devices"))}
for i, tile in enumerate(tiles[:4]):
    conn = next(c["href"] for c in devices[tile["device_id"]]["controls"]
                if "sr-ctrl" in c["type"]).rstrip("/")
    body = {"master_enable": False, "activation": {"mode": "activate_immediate"}}
    if i < 2:
        body = {"sender_id": None, "master_enable": True,
                "activation": {"mode": "activate_immediate"},
                "transport_file": {"type": "application/sdp",
                                   "data": p1_sdp if i == 0 else p08_sdp}}
    status = patch(f"{conn}/single/receivers/{tile['id']}/staged", body)
    print(f"  {tile['label']}: {'Pattern 1' if i == 0 else 'new pattern' if i == 1 else 'unrouted'} -> {status}")

wall.wait(timeout=60)
pattern.wait(timeout=60)
subprocess.run(["scp", "-q", f"{HOST}:/tmp/p08/wall.png", f"{OUT}/wall.png"])
subprocess.run(["ssh", HOST, "rm -rf /tmp/p08"])
print(f"run took {time.time() - started:.1f} s")
for line in open(f"{OUT}/wall.txt", errors="replace"):
    if "frames ok" in line or "error" in line.lower() or "damaged" in line:
        print(line.rstrip())
