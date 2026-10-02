"""TOOL-08 end to end: a real Bench's /api/timing, serving a real OBS run log
and a real wall log from one loopback run, drawn by the real page by the clock."""
import base64, importlib.util, json, os, re, sys, tempfile, urllib.parse, urllib.request
spec = importlib.util.spec_from_file_location("urc", "scripts/ui-render-check.py")
urc = importlib.util.module_from_spec(spec); spec.loader.exec_module(urc)
BASE = sys.argv[2] if len(sys.argv) > 2 else "http://127.0.0.1:7898/"
listing = json.load(urllib.request.urlopen(BASE + "api/timing"))
for log in listing["logs"]:
    log["text"] = urllib.request.urlopen(BASE + "api/timing/log?id=" + urllib.parse.quote(log["id"], safe="")).read().decode()
print("listed:", [(l["id"], l["tool"]) for l in listing["logs"]])
tick = [l["id"] for l in listing["logs"]]
urc.SCENARIOS = [{"name": "timing-tool08-real", "panel": "timing", "timing": listing, "tick": tick,
                  "align": "clock"}]
out = sys.argv[1]
with tempfile.TemporaryDirectory() as work:
    page = urc.build_page(os.path.abspath(urc.DEFAULT_PAGE), work)
    chrome = urc.find_chrome()
    dom = urc.run_chrome(chrome, "file://" + page, os.path.join(work, "p"), ["--dump-dom"], until=lambda o: b"</html>" in o)
    r = json.loads(base64.b64decode(re.search(rb'data-results="([^"]+)"', dom).group(1)))["timing-tool08-real"]
    shot = os.path.join(out, "timing-obs-beside-wall.png")
    if os.path.exists(shot):
        os.remove(shot)  # the wait below is for this run's file
    urc.run_chrome(chrome, "file://" + page + "#only=timing-tool08-real", os.path.join(work, "q"), [f"--screenshot={shot}"],
                   until=lambda _: os.path.exists(shot) and os.path.getsize(shot) > 0, size=(1400, 1100))
if "error" in r:
    sys.exit(r["error"])
print("charts:", r["charts"])
for d in r["drawn"]:
    print(f"chart {d['chart']}: axis {d['t0']:.2f}-{d['t1']:.2f} s")
    for l in d["lines"]:
        print(f"  {l['name']}: {l['from']:.2f}-{l['to']:.2f} s")
