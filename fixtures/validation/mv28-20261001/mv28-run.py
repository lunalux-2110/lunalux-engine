"""MV-28 acceptance run: one source on all four tiles of a 2x2 wall on lab-brat, over NMOS.

    python3 mv28-run.py raw|pyrowave OUTDIR

prawnstar sends one lunalux-pattern gradient (raw + PyroWave from the same frames);
lab-brat runs this branch's lunalux-multiview --layout 2x2 in a held ssh session; each
tile's IS-05 receiver on lab-brat's node is PATCHed with the chosen SDP. <= 45 s total.
"""
import json, os, subprocess, sys, time, urllib.request

KIND, OUT = sys.argv[1], sys.argv[2]
os.makedirs(OUT, exist_ok=True)
HOST = os.environ.get("MV28_HOST", "lab-brat")
NODE = os.environ.get("MV28_NODE", "http://10.0.0.99:7811")
WALL = os.environ.get("MV28_WALL", "/tmp/mv28/lunalux-multiview --layout 2x2 --duration 12")
PATTERN = os.path.expanduser("~/Applications/LunaLux/bin/lunalux-pattern")
RAW_SDP, CODED_SDP = f"{OUT}/raw.sdp", f"{OUT}/raw-pyrowave.sdp"


def get(url):
    with urllib.request.urlopen(url, timeout=5) as r:
        return json.loads(r.read())


def patch(url, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method="PATCH",
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        return r.status, json.loads(r.read() or b"{}")


TILES = int(os.environ.get("MV28_TILES", "4"))


def rcvbuf():
    if HOST != "the-brain":
        return None
    out = subprocess.run(["ssh", HOST, "nstat -az UdpRcvbufErrors"], capture_output=True, text=True).stdout
    return int(next(l.split()[1] for l in out.splitlines() if l.startswith("UdpRcvbufErrors")))


rcvbuf_before = rcvbuf()
pattern = subprocess.Popen(
    [PATTERN, "gradient", "--size", "1920x1080", "--rate", "60", "--moving", "--codec", "pyrowave",
     "--dest", "239.21.30.28:5028", "--codec-dest", "239.21.30.29:5028", "--sdp-out", RAW_SDP, "--codec-sdp-out", CODED_SDP, "--duration", "44", "--no-nmos",
     "--label", "MV-28", "--interval", "5"],
    stdout=open(f"{OUT}/pattern.txt", "w"), stderr=subprocess.STDOUT)
started = time.time()
while not (os.path.exists(RAW_SDP) and os.path.exists(CODED_SDP)) and time.time() - started < 10:
    time.sleep(0.2)
sdp = open(RAW_SDP if KIND == "raw" else CODED_SDP).read()

wall = subprocess.Popen(
    ["ssh", HOST, WALL],
    stdout=open(f"{OUT}/wall.txt", "w"), stderr=subprocess.STDOUT)

# The wall's four tiles appear as receivers on lab-brat's node.
tiles = []
deadline = time.time() + 15
while time.time() < deadline:
    try:
        receivers = get(f"{NODE}/x-nmos/node/v1.3/receivers")
        tiles = [r for r in receivers if r.get("format") == "urn:x-nmos:format:video"
                 and "Multiview" in json.dumps(r)]
        if len(tiles) >= 4:
            break
    except Exception:
        pass
    time.sleep(0.5)
with open(f"{OUT}/receivers.json", "w") as f:
    json.dump(tiles, f, indent=1)
print(f"{len(tiles)} tile receivers: {[t['label'] for t in tiles]}")

devices = {d["id"]: d for d in get(f"{NODE}/x-nmos/node/v1.3/devices")}
results = []
for tile in tiles[:TILES]:
    controls = devices[tile["device_id"]]["controls"]
    conn = next(c["href"] for c in controls if "sr-ctrl" in c["type"]).rstrip("/")
    url = f"{conn}/single/receivers/{tile['id']}/staged"
    status, body = patch(url, {
        "sender_id": None, "master_enable": True,
        "activation": {"mode": "activate_immediate"},
        "transport_file": {"type": "application/sdp", "data": sdp},
    })
    results.append((tile["label"], status, body.get("master_enable")))
    print(f"  PATCH {tile['label']}: {status}")
for tile in tiles[TILES:4]:
    controls = devices[tile["device_id"]]["controls"]
    conn = next(c["href"] for c in controls if "sr-ctrl" in c["type"]).rstrip("/")
    status, _ = patch(f"{conn}/single/receivers/{tile['id']}/staged", {
        "master_enable": False, "activation": {"mode": "activate_immediate"}})
    print(f"  unrouted {tile['label']}: {status}")
with open(f"{OUT}/patches.json", "w") as f:
    json.dump(results, f, indent=1)

wall.wait(timeout=60)
pattern.wait(timeout=60)
print(f"run took {time.time() - started:.1f} s; {TILES} tile(s) routed")
if rcvbuf_before is not None:
    print(f"kernel UdpRcvbufErrors during the run: +{rcvbuf() - rcvbuf_before}")
for line in open(f"{OUT}/wall.txt", errors="replace"):
    if "frames ok" in line or "decode " in line or "error" in line.lower():
        print(line.rstrip())
