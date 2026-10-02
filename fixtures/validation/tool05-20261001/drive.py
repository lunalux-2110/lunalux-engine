"""TOOL-05 end to end: the real Bench's /api/timing answers, through the real page."""
import base64, importlib.util, json, os, re, sys, tempfile, urllib.parse, urllib.request
spec = importlib.util.spec_from_file_location("urc", "scripts/ui-render-check.py")
urc = importlib.util.module_from_spec(spec); spec.loader.exec_module(urc)
BASE = "http://127.0.0.1:7897/"
listing = json.load(urllib.request.urlopen(BASE + "api/timing"))
tick = ["lat-02-20261001-174941-raw-pyrowave/obs.log", "lat-02-20261001-175403-raw-pyrowave/obs.log",
        "logs/multiview/wall-tool05.jsonl"]
for log in listing["logs"]:
    log["text"] = urllib.request.urlopen(BASE + "api/timing/log?id=" + urllib.parse.quote(log["id"], safe="")).read().decode()
print("listed:", [l["id"] for l in listing["logs"]])
urc.SCENARIOS = [{"name": "timing-real-bench", "panel": "timing", "timing": listing, "tick": tick}]
out = sys.argv[1]
with tempfile.TemporaryDirectory() as work:
    page = urc.build_page(os.path.abspath(urc.DEFAULT_PAGE), work)
    chrome = urc.find_chrome()
    dom = urc.run_chrome(chrome, "file://" + page, os.path.join(work, "p"), ["--dump-dom"], until=lambda o: b"</html>" in o)
    r = json.loads(base64.b64decode(re.search(rb'data-results="([^"]+)"', dom).group(1)))["timing-real-bench"]
    shot = os.path.join(out, "timing-real-bench.png")
    urc.run_chrome(chrome, "file://" + page + "#only=timing-real-bench", os.path.join(work, "q"), [f"--screenshot={shot}"],
                   until=lambda _: os.path.exists(shot) and os.path.getsize(shot) > 0, size=(1400, 2000))
print(json.dumps({k: r[k] for k in ("charts", "table")}, indent=1, ensure_ascii=False))
print("series:", [(s["name"], round(s["last"], 2), s["count"]) for s in r["series"]])
print("canvases:", [(c["id"], c["colours"], c["png"][:14]) for c in r["canvases"]])
