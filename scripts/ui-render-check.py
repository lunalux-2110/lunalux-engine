#!/usr/bin/env python3
"""Render Bench's Connections panel in headless Chrome and check what it shows.

    python3 scripts/ui-render-check.py                   # check the page in this checkout
    python3 scripts/ui-render-check.py --page old.html   # check some other copy of it
    python3 scripts/ui-render-check.py --screenshots DIR # and save a PNG per scenario

TOOL-02. UI-01, UI-02 and UI-03 each wrote a throwaway browser driver to
check their change — "rendered and looked at" was every one's acceptance —
and each threw it away. This is that driver, kept, so the next UI brief runs
it instead of writing a fourth.

How it works, and why it needs nothing but a Chrome:

- It builds a standalone copy of `tools/lunalux-bench/src/ui/index.html`
  with a small fake server in front of it: `fetch` is replaced, before the
  page's own script runs, by one that answers `/api/connections` from a
  fixture and acts on `/api/connections/patch` and `/unpatch` the way a
  real converter does — including one that refuses.
- A driver script appended to the page walks the scenarios below in the
  page's own JavaScript: it picks sources and presses buttons the way an
  operator does, and reads back button labels, disabled states, colours
  and heights *off the rendered DOM* — computed style, not source.
- Plain headless Chrome runs it (`--dump-dom`, with virtual time so the
  page's own settle delays cost nothing). No CDP client, no Python
  packages, no node. The results come back inside the dumped DOM.
- The expectations are here, in Python, so a failure says which row and
  which rule.

Opt-in: it is not part of `scripts/test-gate.sh`, and must never be — a gate
that needs a browser is a gate that fails on a machine without one. Without
Chrome it says so and exits 0. `CHROME=/path/to/chrome` picks one.

The scenarios are the bugs this page has actually had:

- a free row offers one green Patch, disabled until a source is chosen;
- a receiving row always offers red Unpatch — whatever is chosen, and
  whether or not the sender behind it can be identified (UI-03);
- a patch the wire cannot attribute still leaves the row with Unpatch
  (UI-03, the owner's bench sequence);
- a refused unpatch leaves the button live, not dead (UI-03);
- an unpatch that works frees the row;
- the panel's geometry does not depend on the chosen source's name (UI-02);
- a compressed (PyroWave) source is never offered to a receiver whose caps
  say it cannot decode it — the converter's Patch is disabled with the
  reason, a LunaLux viewer with the decoder still patches (OBS-10);
- a patched row whose source has stopped says NO SIGNAL in red, not
  "receiving", and keeps its Unpatch; sources say sending or idle (N-11).

Add a scenario when a UI brief fixes a bug this would have caught.
"""

import argparse
import base64
import json
import os
import re
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_PAGE = os.path.join(HERE, "..", "tools", "lunalux-bench", "src", "ui", "index.html")

# The bench this project actually has: this Mac sending a pattern, a second
# Mac sending a programme, and a converter with four inputs in the four
# states a row can be in.
SHORT_NAME = "Pattern Sender"
LONG_NAME = "LunaLux (10.0.0.100).Pattern 1 — the owner's actual bench name, and then some"


def fixture(pattern_name=SHORT_NAME):
    def source(ident, name, destination):
        return {"id": ident, "name": name, "essence": "video",
                "format": "1920x1080 @ 60", "destination": destination,
                "also_called": None, "note": None}

    def destination(ident, name, **state):
        row = {"id": ident, "name": name, "essence": "video", "receiving": False,
               "source": None, "source_node": None, "source_id": None,
               "listening_to": None, "also_called": None, "note": None}
        row.update(state)
        return row

    return {
        "supported": True, "running": True, "message": None,
        "self_note": None, "network_note": None,
        "nodes": [
            {"key": "self", "label": "LunaLux (10.0.0.100)", "endpoint": "prawnstar.local:7811",
             "is_self": True, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "LunaLux", "sources": [
                 source("pattern", pattern_name, "239.20.20.1:5004")], "destinations": []}]},
            {"key": "mac-b", "label": "Mac B", "endpoint": "lab-brat.local:7811",
             "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "LunaLux", "sources": [
                 source("programme", "Programme", "239.20.20.9:5004")], "destinations": []}]},
            {"key": "unit-a", "label": "BMD_Unit_A", "endpoint": "10.0.0.2:8090",
             "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "BMD_Unit_A", "sources": [], "destinations": [
                 destination("sdi1", "SDI 1"),
                 # Receiving, and the controller cannot say from whom: the
                 # sender does not publish where it sends. The bench row.
                 destination("sdi2", "SDI 2", receiving=True,
                             listening_to="239.20.20.1:6000"),
                 destination("sdi3", "SDI 3", receiving=True, source="Programme on Mac B",
                             source_node="mac-b", source_id="programme",
                             listening_to="239.20.20.9:5004"),
                 # A converter that answers an unpatch with 400.
                 destination("sdi4", "SDI 4", receiving=True, source="Programme on Mac B",
                             source_node="mac-b", source_id="programme",
                             listening_to="239.20.20.9:5004", wedged=True),
             ]}]},
        ],
    }


def fixture_compressed():
    """The bench of OBS-10's acceptance: an OBS output sending PyroWave, a
    converter whose SDI outputs take `video/raw` only, and a LunaLux viewer
    slot on this Mac with the PyroWave decoder installed."""
    state = fixture()
    obs = {"id": "obs-video", "name": "OBS Program", "essence": "video",
           "format": "1920x1080p60", "destination": "239.21.10.9:5004",
           "also_called": None, "note": None, "media_type": "video/pyrowave"}
    state["nodes"][1]["devices"][0]["sources"].append(obs)
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        row["media_types"] = ["video/raw"]
    state["nodes"][0]["devices"][0]["destinations"] = [
        {"id": "wall", "name": "MultiviewTopLeft", "essence": "video", "receiving": False,
         "source": None, "source_node": None, "source_id": None, "listening_to": None,
         "also_called": None, "note": None, "media_types": ["video/raw", "video/pyrowave"]}]
    return state


def fixture_no_signal():
    """The bench-day finding (N-11): Mac B's Programme has stopped, and
    SDI 3 and SDI 4 are still patched to it. This machine's pattern is
    sending; SDI 2's source cannot be named, so it is not judged."""
    state = fixture()
    state["nodes"][0]["devices"][0]["sources"][0]["sending"] = True
    state["nodes"][1]["devices"][0]["sources"][0]["sending"] = False
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        if row["source_id"] == "programme":
            row["signal"] = False
    return state


# The fake server and the fetch it answers through. Runs before the page's
# own script, so the page never sees a real network.
STUB = r"""
<script>
window.__FAKE = { state: null };
window.fetch = async function (url, options) {
  const method = (options && options.method) || 'GET';
  const path = String(url).split('?')[0];
  const body = options && options.body ? JSON.parse(options.body) : {};
  const reply = (value, status) =>
    new Response(JSON.stringify(value), {status: status || 200,
      headers: {'Content-Type': 'application/json'}});
  const state = window.__FAKE.state;
  const find = (node, id) => {
    for (const n of (state ? state.nodes : [])) {
      if (n.key !== node) continue;
      for (const d of n.devices) for (const r of d.destinations) if (r.id === id) return r;
    }
    return null;
  };
  if (path === '/api/connections' && state) return reply(JSON.parse(JSON.stringify(state)));
  if (path === '/api/connections/patch' && method === 'POST') {
    const row = find(body.to_node, body.receiver);
    if (!row) return reply({error: 'No such receiver.'});
    // The owner's 2026-09-23 sequence: the box confirms the route, and the
    // wire cannot say who is sending there.
    Object.assign(row, {receiving: true, source: null, source_node: null, source_id: null,
                        listening_to: '239.20.20.1:5004'});
    return reply({message: `Patched ${row.name}.`});
  }
  if (path === '/api/connections/unpatch' && method === 'POST') {
    const row = find(body.node, body.receiver);
    if (!row) return reply({error: 'No such receiver.'});
    if (row.wedged) return reply({error: `${row.name} refused the change (400).`});
    Object.assign(row, {receiving: false, source: null, source_node: null, source_id: null,
                        listening_to: null});
    return reply({message: `Unpatched ${row.name}.`});
  }
  // Everything else on the page: an empty answer. The panel under test
  // does not depend on it, and the page tolerates it.
  return reply({});
};
</script>
"""

# The operator, and the eyes. Appended after the page's script, so the
# page's globals (renderConnections, PATCH_FROM, ...) are in scope.
DRIVER = r"""
<script>
(async () => {
  const SCENARIOS = __SCENARIOS__;
  const ONLY = (location.hash.match(/only=([^&]+)/) || [])[1];
  const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
  const results = {};
  await sleep(50);                       // let the page's own start-up run
  try { stopPolling(); } catch (e) {}

  const colour = (value) => {
    const probe = document.createElement('span');
    probe.style.color = value;
    document.body.appendChild(probe);
    const rgb = getComputedStyle(probe).color;
    probe.remove();
    return rgb;
  };
  const css = getComputedStyle(document.documentElement);
  const tokens = {good: colour(css.getPropertyValue('--good').trim()),
                  bad: colour(css.getPropertyValue('--bad').trim())};

  const rowNamed = (name) => [...document.querySelectorAll('#connections-destinations .port-row')]
    .find((row) => row.querySelector('.port b').textContent === name);
  const read = () => {
    const rows = {};
    for (const row of document.querySelectorAll('#connections-destinations .port-row')) {
      rows[row.querySelector('.port b').textContent] = {
        text: row.querySelector('.port').textContent,
        stateColour: getComputedStyle(row.querySelector('.port span')).color,
        height: row.getBoundingClientRect().height,
        buttons: [...row.querySelectorAll('button')].map((b) => ({
          label: b.textContent, disabled: b.disabled, title: b.title,
          background: getComputedStyle(b).backgroundColor,
          width: b.getBoundingClientRect().width})),
      };
    }
    const result = document.getElementById('connections-result');
    const sources = [...document.querySelectorAll('#connections-sources button.port')]
      .map((b) => b.textContent);
    return {
      rows,
      sources,
      column: document.getElementById('connections-destinations').getBoundingClientRect().height,
      patchbay: document.querySelector('#connections-section .patchbay').getBoundingClientRect().height,
      result: result.classList.contains('hidden') ? null
        : {text: result.textContent, bad: result.classList.contains('bad'),
           ok: result.classList.contains('ok')},
    };
  };

  for (const scenario of SCENARIOS) {
    if (ONLY && scenario.name !== ONLY) continue;
    try {
      window.__FAKE.state = JSON.parse(JSON.stringify(scenario.fixture));
      PATCH_FROM = null;
      patchFromMissing = 0;
      const result = document.getElementById('connections-result');
      result.classList.add('hidden');
      // Rendered the way a real refresh renders it: through `changed()`,
      // so the page remembers this payload. Rendering around it would make
      // the next re-read look new and rebuild every button — which hides
      // exactly the bug where an unchanged answer leaves a dead one.
      const first = JSON.parse(JSON.stringify(window.__FAKE.state));
      delete LAST_PAYLOAD.connections;
      changed('connections', first);
      renderConnections(first);
      for (const step of scenario.steps) {
        if (step.choose) {
          const button = [...document.querySelectorAll('#connections-sources button.port')]
            .find((b) => b.querySelector('b').textContent === step.choose);
          if (!button) throw new Error(`no source named ${step.choose}`);
          button.click();
        } else if (step.press) {
          const row = rowNamed(step.press.row);
          if (!row) throw new Error(`no destination named ${step.press.row}`);
          // By the label's first word: older pages said "Patch <name> here",
          // and a check that cannot press the button cannot find the bug.
          const button = [...row.querySelectorAll('button')]
            .find((b) => b.textContent.split(' ')[0] === step.press.button);
          if (!button) throw new Error(`${step.press.row} has no ${step.press.button} button`);
          button.click();
          // The page re-reads for up to ~2.5 s after an action; virtual
          // time makes this free.
          await sleep(3000);
        }
      }
      results[scenario.name] = read();
    } catch (e) {
      results[scenario.name] = {error: String(e && e.stack || e)};
    }
  }
  const out = document.createElement('div');
  out.id = 'ui-render-check';
  out.dataset.tokens = btoa(JSON.stringify(tokens));
  out.dataset.results = btoa(unescape(encodeURIComponent(JSON.stringify(results))));
  document.body.appendChild(out);
})();
</script>
"""

SCENARIOS = [
    {"name": "nothing-chosen", "fixture": fixture(), "steps": []},
    {"name": "source-chosen", "fixture": fixture(), "steps": [{"choose": SHORT_NAME}]},
    {"name": "long-name-chosen", "fixture": fixture(LONG_NAME), "steps": [{"choose": LONG_NAME}]},
    {"name": "patched-unattributable", "fixture": fixture(),
     "steps": [{"choose": SHORT_NAME}, {"press": {"row": "SDI 1", "button": "Patch"}}]},
    {"name": "unpatch-refused", "fixture": fixture(),
     "steps": [{"press": {"row": "SDI 4", "button": "Unpatch"}}]},
    {"name": "unpatched", "fixture": fixture(),
     "steps": [{"press": {"row": "SDI 3", "button": "Unpatch"}}]},
    {"name": "compressed-chosen", "fixture": fixture_compressed(),
     "steps": [{"choose": "OBS Program"}]},
    {"name": "raw-chosen-beside-caps", "fixture": fixture_compressed(),
     "steps": [{"choose": SHORT_NAME}]},
    {"name": "source-stopped", "fixture": fixture_no_signal(), "steps": []},
]


# ------------------------------------------------------------------ Chrome


def find_chrome():
    explicit = os.environ.get("CHROME")
    if explicit:
        return explicit if os.path.exists(explicit) or shutil.which(explicit) else None
    for path in (
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
    ):
        if os.path.exists(path):
            return path
    for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
        found = shutil.which(name)
        if found:
            return found
    return None


def run_chrome(chrome, url, profile, extra, until, timeout=60):
    """Run headless Chrome and stop it once `until()` says the job is done.

    Current Chrome's headless mode does its `--dump-dom` or `--screenshot`
    and then does not exit, so waiting for the process is waiting forever.
    It runs in its own process group, and the whole group is killed once the
    output is in — which is also what keeps a stray renderer from outliving
    the check.
    """
    command = [chrome, "--headless=new", "--disable-gpu", "--no-first-run",
               "--no-default-browser-check", "--disable-extensions",
               "--hide-scrollbars", f"--user-data-dir={profile}",
               "--window-size=1400,1100", "--virtual-time-budget=60000", *extra, url]
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                               start_new_session=True)
    selector = selectors.DefaultSelector()
    selector.register(process.stdout, selectors.EVENT_READ)
    out = b""
    deadline = time.time() + timeout
    try:
        while time.time() < deadline and not until(out):
            if selector.select(timeout=0.2):
                chunk = os.read(process.stdout.fileno(), 1 << 16)
                if not chunk and process.poll() is not None:
                    break
                out += chunk
    finally:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()
    return out


def build_page(page_path, work):
    with open(page_path, encoding="utf-8") as handle:
        page = handle.read()
    # The page leaves out <head> and <body> (HTML5 lets it), so the fake
    # server goes in front of its first script, and the driver after
    # everything.
    first_script = page.find("<script")
    if first_script < 0 or "connections-destinations" not in page:
        raise SystemExit(f"{page_path} has no script or no Connections panel; "
                         "is it the Bench page?")
    driver = DRIVER.replace("__SCENARIOS__", json.dumps(SCENARIOS))
    page = page[:first_script] + STUB + page[first_script:] + driver
    path = os.path.join(work, "connections.html")
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(page)
    return path


# ------------------------------------------------------------------ the rules


def check(results, tokens):
    problems = []

    def fail(scenario, message):
        problems.append(f"{scenario}: {message}")

    def buttons(scenario, row):
        found = results[scenario].get("rows", {}).get(row)
        if found is None:
            fail(scenario, f"{row} is not on the page")
            return []
        return found["buttons"]

    def offers(scenario, row, label, enabled=True):
        for button in buttons(scenario, row):
            if button["label"].split(" ")[0] == label:
                if enabled and button["disabled"]:
                    fail(scenario, f"{row} offers {label}, but it is disabled")
                return button
        fail(scenario, f"{row} does not offer {label} "
                       f"(it offers {labels(scenario, row) or 'nothing'})")
        return None

    def labels(scenario, row):
        return ", ".join(
            f"{b['label']}{' (disabled)' if b['disabled'] else ''}"
            for b in results[scenario].get("rows", {}).get(row, {}).get("buttons", []))

    def red(scenario, row, button):
        if button and button["background"] != tokens["bad"]:
            fail(scenario, f"{row}'s {button['label']} is {button['background']}, "
                           f"not --bad {tokens['bad']}")

    def green(scenario, row, button):
        if button and button["background"] != tokens["good"]:
            fail(scenario, f"{row}'s {button['label']} is {button['background']}, "
                           f"not --good {tokens['good']}")

    ran = set()
    for name, result in results.items():
        if "error" in result:
            fail(name, f"the scenario did not run: {result['error'].splitlines()[0]}")
        else:
            ran.add(name)

    # Nothing chosen: a free row's only action is a disabled Patch, not in
    # go-green; a busy row's is red Unpatch.
    s = "nothing-chosen"
    if s in ran:
        free = buttons(s, "SDI 1")
        if [(b["label"], b["disabled"]) for b in free] != [("Patch", True)]:
            fail(s, f"SDI 1 (free) should offer one disabled Patch; it offers {labels(s, 'SDI 1')}")
        elif free[0]["background"] == tokens["good"]:
            fail(s, "SDI 1's disabled Patch is still green — a dimmed go reads as go")
        for row in ("SDI 2", "SDI 3", "SDI 4"):
            red(s, row, offers(s, row, "Unpatch"))

    # A source chosen: a free row patches in green; a busy row keeps
    # Unpatch whether or not the controller knows who is sending (UI-03).
    s = "source-chosen"
    if s in ran:
        green(s, "SDI 1", offers(s, "SDI 1", "Patch"))
        for row in ("SDI 2", "SDI 3", "SDI 4"):
            red(s, row, offers(s, row, "Unpatch"))
            offers(s, row, "Patch")  # R-34's one-click re-route

    # The owner's sequence: patch a free row, the wire cannot say who is
    # sending, and the row must still have a way back (UI-03).
    s = "patched-unattributable"
    if s in ran:
        if "receiving" not in results[s]["rows"].get("SDI 1", {}).get("text", ""):
            fail(s, "SDI 1 does not say it is receiving after the patch")
        red(s, "SDI 1", offers(s, "SDI 1", "Unpatch"))

    # A refused unpatch: said in red, and the button still works (UI-03).
    s = "unpatch-refused"
    if s in ran:
        said = results[s]["result"]
        if not said or not said["bad"]:
            fail(s, f"the refusal is not on the result line in red (it says {said})")
        red(s, "SDI 4", offers(s, "SDI 4", "Unpatch"))

    # An unpatch that works frees the row.
    s = "unpatched"
    if s in ran:
        after = buttons(s, "SDI 3")
        if [(b["label"], b["disabled"]) for b in after] != [("Patch", True)]:
            fail(s, f"SDI 3 should be free again (one disabled Patch); "
                    f"it offers {labels(s, 'SDI 3')}")

    # OBS-10: a PyroWave source is not offered to a converter that takes
    # video/raw only — its Patch is disabled and says why — while a viewer
    # slot that lists video/pyrowave patches as usual, and the source row
    # names its codec.
    s = "compressed-chosen"
    if s in ran:
        refused = offers(s, "SDI 1", "Patch", enabled=False)
        if refused and not refused["disabled"]:
            fail(s, "SDI 1 takes video/raw only and is still offered the PyroWave source")
        if refused and "cannot decode" not in refused.get("title", ""):
            fail(s, f"SDI 1's disabled Patch does not say why (title: {refused.get('title')!r})")
        if refused and refused["background"] == tokens["good"]:
            fail(s, "SDI 1's refused Patch is still green")
        green(s, "MultiviewTopLeft", offers(s, "MultiviewTopLeft", "Patch"))
        for row in ("SDI 2", "SDI 3", "SDI 4"):
            for button in buttons(s, row):
                if button["label"] == "Patch" and not button["disabled"]:
                    fail(s, f"{row} offers a live Patch for a stream it cannot decode")
        if not any("pyrowave" in text for text in results[s].get("sources", [])):
            fail(s, "the PyroWave source's row does not say it is PyroWave")

    # …and uncompressed video is still offered everywhere it was.
    s = "raw-chosen-beside-caps"
    if s in ran:
        green(s, "SDI 1", offers(s, "SDI 1", "Patch"))
        green(s, "MultiviewTopLeft", offers(s, "MultiviewTopLeft", "Patch"))

    # N-11: patched is not receiving. A row whose source says it has
    # stopped is NO SIGNAL in red, and can still be unpatched; a row whose
    # source nobody can name is not judged; sources say sending or idle.
    s = "source-stopped"
    if s in ran:
        rows = results[s]["rows"]
        for row in ("SDI 3", "SDI 4"):
            text = rows.get(row, {}).get("text", "")
            if "no signal" not in text or "receiving" in text:
                fail(s, f"{row}'s source has stopped and it says {text!r}")
            if rows.get(row, {}).get("stateColour") != tokens["bad"]:
                fail(s, f"{row}'s no signal is {rows.get(row, {}).get('stateColour')}, "
                        f"not --bad {tokens['bad']}")
            red(s, row, offers(s, row, "Unpatch"))
        if "receiving" not in rows.get("SDI 2", {}).get("text", ""):
            fail(s, "SDI 2's source cannot be named, and it was judged anyway")
        sources = results[s].get("sources", [])
        if not any(SHORT_NAME in t and "sending" in t for t in sources):
            fail(s, f"this machine's pattern does not say it is sending: {sources}")
        if not any("Programme" in t and "idle" in t for t in sources):
            fail(s, f"Mac B's Programme does not say it is idle: {sources}")

    # The page is invariant to the chosen source's name (UI-02): every
    # character of a long name used to add height to every row.
    if {"source-chosen", "long-name-chosen"} <= ran:
        short, long_ = results["source-chosen"], results["long-name-chosen"]
        for what in ("patchbay", "column"):
            if short[what] != long_[what]:
                fail("long-name-chosen", f"the {what} is {long_[what]:.0f}px with a long source "
                                         f"name and {short[what]:.0f}px with a short one")
        for row, shape in short["rows"].items():
            other = long_["rows"].get(row)
            widths = [b["width"] for b in shape["buttons"]]
            if other and (other["height"] != shape["height"]
                          or [b["width"] for b in other["buttons"]] != widths):
                fail("long-name-chosen", f"{row} changes shape with the source's name "
                                         f"({shape['height']:.0f}px → {other['height']:.0f}px)")
    return problems


def summarise(results):
    for name, result in results.items():
        if "error" in result:
            continue
        rows = " · ".join(
            f"{row} [{', '.join(b['label'] + ('×' if b['disabled'] else '') for b in shape['buttons'])}]"
            for row, shape in result["rows"].items())
        print(f"  {name:<24} {rows}   column {result['column']:.0f}px")


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--page", default=DEFAULT_PAGE, help="the index.html to check")
    parser.add_argument("--screenshots", metavar="DIR",
                        help="also save a PNG of each scenario's final state here")
    args = parser.parse_args()

    chrome = find_chrome()
    if not chrome:
        print("SKIPPED: no Chrome or Chromium found. This check is opt-in and needs one;\n"
              "install Chrome, or point CHROME= at a chrome binary.")
        return 0

    with tempfile.TemporaryDirectory(prefix="ui-render-check-") as work:
        page = build_page(os.path.abspath(args.page), work)
        url = "file://" + page
        dom = run_chrome(chrome, url, os.path.join(work, "profile"), ["--dump-dom"],
                         until=lambda out: b"</html>" in out)
        tokens = re.search(rb'data-tokens="([^"]+)"', dom)
        found = re.search(rb'data-results="([^"]+)"', dom)
        if not found or not tokens:
            print(f"FAIL: the page never reported back — the driver did not run to the end.\n"
                  f"  page: {args.page}\n  chrome: {chrome}")
            return 1
        results = json.loads(base64.b64decode(found.group(1)).decode("utf-8"))
        tokens = json.loads(base64.b64decode(tokens.group(1)))

        if args.screenshots:
            os.makedirs(args.screenshots, exist_ok=True)
            for scenario in SCENARIOS:
                shot = os.path.join(os.path.abspath(args.screenshots), f"{scenario['name']}.png")
                if os.path.exists(shot):
                    os.remove(shot)
                profile = os.path.join(work, f"profile-{scenario['name']}")

                def written(_, shot=shot):
                    # Done when the file exists and has stopped growing.
                    if not os.path.exists(shot):
                        return False
                    size = os.path.getsize(shot)
                    time.sleep(0.3)
                    return size > 0 and size == os.path.getsize(shot)

                run_chrome(chrome, f"{url}#only={scenario['name']}", profile,
                           [f"--screenshot={shot}"], until=written)
            print(f"screenshots: {args.screenshots}")

    print(f"page: {os.path.relpath(args.page)}")
    summarise(results)
    problems = check(results, tokens)
    if problems:
        print("\nFAIL:")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print("\nOK: every scenario rendered the way the page promises.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
