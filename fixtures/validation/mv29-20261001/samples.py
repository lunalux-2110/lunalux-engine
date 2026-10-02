"""Per-second view of a run's samples.txt: socket drops, and where the busy threads ran."""
import sys
rows = []
for line in open(sys.argv[1]):
    p = line.split()
    if not p:
        continue
    if p[0] == "t":
        cur = {"t": float(p[1]), "udp": {}, "cpu": {}}
        rows.append(cur)
    elif p[0] == "udp" and len(p) == 3:
        cur["udp"][p[1]] = int(p[2])
    elif p[0] == "NET_RX:":
        cur["netrx"] = [int(x) for x in p[1:]]
    elif p[0] == "cpu" and len(p) == 4:
        cur["cpu"][p[1]] = (p[2], int(p[3]))
busy = sys.argv[2].split(",") if len(sys.argv) > 2 else []
prev = {}
prev_rx = None
t0 = rows[0]["t"]
for r in rows:
    d = sum(v - prev.get(k, 0) for k, v in r["udp"].items())
    prev = r["udp"]
    hot = ""
    if "netrx" in r and prev_rx:
        dd = [a - b for a, b in zip(r["netrx"], prev_rx)]
        hot = "netrx@" + ",".join(str(i) for i, v in sorted(enumerate(dd), key=lambda x: -x[1])[:2] if v > 1000)
    prev_rx = r.get("netrx")
    where = hot + "  " + " ".join(f"{r['cpu'][t][0][:8]}@{r['cpu'][t][1]}" for t in busy if t in r["cpu"])
    print(f"{r['t'] - t0:5.1f}s  drops +{d:>7}  {where}")
