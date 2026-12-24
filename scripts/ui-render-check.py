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
  page's own script runs, by one that answers `/api/v1/connections` from a
  fixture and acts on `/api/v1/connections/patch` and `/unpatch` the way a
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
  "receiving", and keeps its Unpatch; sources say sending or idle (N-11);
- a chosen source is judged by what it sends *now*: after the OBS output
  switches from PyroWave to raw, the converter's Patch comes back on the
  next poll, with nothing clicked (UI-06);
- Both / Video / Audio show what they say, and a pictures-only page patches
  without moving the audio (`follow_audio: false`); Both carries it (UI-06).

And the panel's layout (UI-06), each in a window of its own size — 1440 and
2560 px wide, the owner's Mac and a big display:

- both lists side by side, each half the width, the bar above them;
- no row's first line (name and state) wraps, and none is cut short;
- every row is at most two lines;
- each list scrolls on its own: scrolling the destinations moves neither
  the sources nor the page.

And the Test Pattern Sender (UI-04), from `/api/v1/demo` fixtures:

- every picture in the list has the one audio block; the sync test's Tone
  is ticked and locked (its beeps are its sound), every other picture's is
  the operator's;
- ticking Channel ID ticks Tone, and Start posts both; the block is folded
  away while tone is off;
- the shape hint says what each shape is for, and Tone starts in SDI embed
  on a machine with a converter configured;
- a sending row offers Apply, not Start, and says which clock its stream
  declares.

And the Utilization page (TOOL-06), from `/api/v1/utilization` fixtures:

- 3 Gb/s in and 3 Gb/s out on a 10 Gb/s link reads 30 % each way (full
  duplex, the owner's call), not red; a link with no speed says unknown;
  a sender row is measured and a receiver row is marked ≈;
- one direction past the server's `hot_above` is red — that direction
  only — and the header chip names it from any tab;
- before the first measurement the page says so instead of drawing zeros.

And the PTP clock page (UI-08), from `/api/v1/ptp` fixtures — off, locked
on software and on hardware timestamps, after a step, and not running:

- every figure is a labelled row, label left and value right on one line,
  and every value is a figure — "Clock steps: 2 (one while running)", the
  running step in amber, never a sentence wrapped in a tile;
- a badge beside the lock word says hardware or software with its accuracy;
  hardware is green, software neutral; no badge before a follower runs;
- PTP off shows one dim line under the switch and nothing amber or red —
  a warning is for something that is wrong.

And large packets (N-20, ADR 0035):

- a large-packet source is never offered to a receiver that has not said
  it takes one — the converter's Patch is disabled with the reason, a tile
  that advertised 8960 still patches, and the source's row says "large
  packets"; switched back to standard size, the Patch comes back;
- a route whose receiver reports nothing arriving says to check the switch;
- a source's switch follows its `kind`, never its device's name;
- the pattern row's checkbox is off by default, posted when ticked, greyed
  with the reason at MTU 1500 (and still untickable on a row sending with
  it), and ticking it on a sending row offers Apply;
- Machines shows each machine's MTU, and Groups in use marks a
  large-packet sender.

And the Settings window's way around (R-51):

- Open, and a wall's or Viewer's name on a Machines row, are buttons;
  a wall's name never wraps onto a second line;
- another machine's bar stays at the top of the window when the page is
  scrolled to its bottom, and its Back stays clickable even over the
  "not answering" cover.

And names (N-28):

- a machine's row is its host name with its address beside it, never
  "LunaLux (…)" — an older engine is named by its own word for itself;
- under a machine's heading its things are named without the machine
  again; the patching-from chip and a Patch's hover name both ends host
  first.

And the page's own polling (R-52), running, in every section — healthy,
then with every answer a 404, a refused connection, or no answer at all:

- at most five requests a second while the answers fail, and no one thing
  asked more than once a second, failing or not;
- once the answers are good again, every poll comes back within a hung
  request's timeout (25 s) and the longest backoff (30 s).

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
LONG_NAME = "LunaLux (10.0.0.10).Pattern 1 — a long real-world name, and then some"


def fixture(pattern_name=SHORT_NAME):
    # N-20: the engine says what each source is; both are pattern rows.
    def source(ident, name, destination):
        return {"id": ident, "name": name, "essence": "video",
                "format": "1920x1080 @ 60", "destination": destination,
                "also_called": None, "note": None, "kind": "pattern"}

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
            {"key": "self", "label": "LunaLux (10.0.0.10)", "endpoint": "studio-mac.local:7811",
             "is_self": True, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "LunaLux", "sources": [
                 source("pattern", pattern_name, "239.20.20.1:5004")], "destinations": []}]},
            {"key": "mac-b", "label": "Mac B", "endpoint": "edit-mac.local:7811",
             "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "LunaLux", "sources": [
                 source("programme", "Programme", "239.20.20.9:5004")], "destinations": []}]},
            {"key": "unit-a", "label": "Converter_A", "endpoint": "10.0.0.2:8090",
             "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
             "devices": [{"name": "Converter_A", "sources": [], "destinations": [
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


def fixture_host_first():
    """N-28: every LunaLux label leads with its machine — studio-mac's
    pattern is `studio-mac · Pattern 1`, edit-mac's window `edit-mac · Viewer ·
    Program` — and a converter's input is `SDI 1` on `Converter_A`, routed
    from studio-mac's pattern."""
    base = fixture()
    base["nodes"] = [
        {"key": "self", "label": "studio-mac", "endpoint": "10.0.0.10:7811",
         "is_self": True, "reachable": True, "can_be_routed": True, "note": None,
         "devices": [{"name": "studio-mac", "sources": [
             {"id": "pattern", "name": "studio-mac · Pattern 1", "essence": "video",
              "format": "1920x1080 @ 60", "destination": "239.21.10.1:5004",
              "also_called": None, "note": None, "kind": "pattern"}],
             "destinations": []}]},
        {"key": "lab", "label": "edit-mac", "endpoint": "10.0.0.11:7811",
         "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
         "devices": [{"name": "edit-mac", "sources": [], "destinations": [
             {"id": "w1", "name": "edit-mac · Viewer · Program", "essence": "video",
              "receiving": False, "source": None, "source_node": None,
              "source_id": None, "listening_to": None, "also_called": None,
              "note": None}]}]},
        {"key": "unit-a", "label": "Converter_A", "endpoint": "10.0.0.2:8090",
         "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
         "devices": [{"name": "SDI 1", "sources": [], "destinations": [
             {"id": "sdi1", "name": "SDI 1", "essence": "video", "receiving": True,
              "source": "studio-mac · Pattern 1", "source_node": "self",
              "source_id": "pattern", "listening_to": "239.21.10.1:5004",
              "also_called": None, "note": None}]}]},
    ]
    return base


def fixture_compressed():
    """The bench of OBS-10's acceptance: an OBS output sending PyroWave, a
    converter whose SDI outputs take `video/raw` only, and a LunaLux viewer
    slot on this Mac with the PyroWave decoder installed."""
    state = fixture()
    obs = {"id": "obs-video", "name": "OBS Program", "essence": "video",
           "format": "1920x1080p60", "destination": "239.21.10.9:5004",
           "also_called": None, "note": None, "media_type": "video/pyrowave", "kind": "obs"}
    state["nodes"][1]["devices"][0]["sources"].append(obs)
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        row["media_types"] = ["video/raw"]
    state["nodes"][0]["devices"][0]["destinations"] = [
        {"id": "wall", "name": "MultiviewTopLeft", "essence": "video", "receiving": False,
         "source": None, "source_node": None, "source_id": None, "listening_to": None,
         "also_called": None, "note": None, "media_types": ["video/raw", "video/pyrowave"]}]
    return state


def fixture_with_audio():
    """The bench with sound modelled apart, the way a converter does: this
    Mac's pattern has an audio sender, and SDI 1 has an audio input."""
    state = fixture()
    state["nodes"][0]["devices"][0]["sources"].append(
        {"id": "pattern-audio", "name": "Pattern Sender audio", "essence": "audio",
         "format": "48 kHz · 2 ch", "destination": "239.20.20.1:5006",
         "also_called": None, "note": None, "media_type": "audio/L24", "kind": "pattern"})
    state["nodes"][2]["devices"][0]["destinations"].insert(
        1, {"id": "sdi1a", "name": "SDI 1/Audio", "essence": "audio", "receiving": False,
            "source": None, "source_node": None, "source_id": None, "listening_to": None,
            "also_called": None, "note": None})
    return state


def fixture_unrouting():
    """UI-09, the owner unrouting a wall: a source chosen, then Unpatch on a
    video row whose audio was routed with it, answered in three lines.
    Nothing may move under the pointer — not a button, not a row, not the
    bar above the lists."""
    state = fixture_with_audio()
    rows = state["nodes"][2]["devices"][0]["destinations"]
    for row in rows:
        if row["id"] == "sdi3":
            row["unpatch_message"] = ("Unpatched SDI 3.\nIts audio, SDI 3/Audio, was unpatched too.\n"
                                      "Programme was stopped: nothing else needs it.")
    rows.insert(4, {"id": "sdi3a", "name": "SDI 3/Audio", "essence": "audio", "receiving": True,
                    "source": "Programme audio on Mac B", "source_node": "mac-b",
                    "source_id": "programme-audio", "listening_to": "239.20.20.9:5006",
                    "also_called": None, "note": None})
    return state


def this_machine_status(sending=None, receiving=None):
    """`/api/v1/status` on studio-mac with no converter set: one pattern
    sending, one Viewer window receiving."""
    return {
        "version": "v0.4.0-12-gabc", "machine": "studio-mac", "headless": False,
        "endpoint": ":8090", "interface": {"name": "en5", "address": "10.0.0.10"},
        "device_reachable": False, "device_configured": False, "ready_to_test": False,
        "headline": "", "advice": None, "detail": None, "arrival_paused": False,
        "channels": [], "registry": None, "nodes": {"missing": []},
        "groups": {
            "sending": [{"group": "239.21.155.1:5004", "name": "Pattern 1"}]
            if sending is None else sending,
            "receiving": [{"group": "239.21.99.1:5004", "name": "Viewer · Program"}]
            if receiving is None else receiving,
        },
    }


def fixture_tall():
    """A fleet too long for any screen: four Macs with six outputs each, and
    two converters with sixteen inputs each — so both lists have to scroll."""
    state = fixture()
    nodes = []
    for mac in range(4):
        nodes.append({
            "key": f"mac{mac}", "label": f"Mac {mac + 1}", "endpoint": f"mac{mac}.local:7811",
            "is_self": mac == 0, "reachable": True, "can_be_routed": True, "note": None,
            "devices": [{"name": "LunaLux", "destinations": [], "sources": [
                {"id": f"m{mac}s{n}", "name": f"Pattern {n + 1}", "essence": "video",
                 "format": "1920x1080p60", "destination": f"239.20.{mac}.{n}:5004",
                 "also_called": None, "note": None, "media_type": "video/raw",
                 "kind": "pattern", "sending": n % 2 == 0,
                 "received_by": [f"SDI {d + 1} on Converter {'AB'[b]}"
                                 for b in range(2) for d in range(16) if d % 3 == 0]
                 if (mac, n) == (0, 0) else []}
                for n in range(6)]}]})
    for box in range(2):
        nodes.append({
            "key": f"unit{box}", "label": f"Converter {'AB'[box]}", "endpoint": f"10.0.0.{2 + box}:8090",
            "is_self": False, "reachable": True, "can_be_routed": True, "note": None,
            "devices": [{"name": f"Converter {'AB'[box]}", "sources": [], "destinations": [
                {"id": f"u{box}d{n}", "name": f"SDI {n + 1}", "essence": "video",
                 "receiving": n % 3 == 0, "source": "Pattern 1 on Mac 1" if n % 3 == 0 else None,
                 "source_node": "mac0" if n % 3 == 0 else None,
                 "source_id": "m0s0" if n % 3 == 0 else None,
                 "listening_to": "239.20.0.0:5004" if n % 3 == 0 else None,
                 "also_called": f"SDI {n + 1} output", "note": None}
                for n in range(16)]}]})
    state["nodes"] = nodes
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


RASTER_REASON = ("The stream is sending 1280x720, smaller than its description. "
                 "Re-route it.")


def fixture_raster_mismatch():
    """MV-16: Mac B's Programme went 720p with no new SDP. SDI 3's receiver
    reports it: no signal, and why."""
    state = fixture()
    state["nodes"][1]["devices"][0]["sources"][0]["sending"] = True
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        if row["id"] == "sdi3":
            row["signal"] = False
            row["signal_by"] = "receiver"
            row["signal_reason"] = RASTER_REASON
    return state


TWO_SENDERS_REASON = "Two senders on 239.20.20.3:5004: 10.0.0.12 and 10.0.0.11."


def fixture_two_senders():
    """N-31: SDI 3 hears two senders on its group. Frames still arrive, so it
    has a signal, and the row still says so, in red, naming both."""
    state = fixture()
    state["nodes"][1]["devices"][0]["sources"][0]["sending"] = True
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        if row["id"] == "sdi3":
            row["signal"] = True
            row["signal_by"] = "receiver"
            row["signal_reason"] = TWO_SENDERS_REASON
            row["two_senders"] = True
    return state


def fixture_broken():
    """N-12 (MV-07): Mac B's Programme is PyroWave now, and SDI 3 — which
    takes video/raw only — keeps the route it had. The row reads broken."""
    state = fixture()
    state["nodes"][1]["devices"][0]["sources"][0]["media_type"] = "video/pyrowave"
    for row in state["nodes"][2]["devices"][0]["destinations"]:
        if row["id"] == "sdi3":
            row["media_types"] = ["video/raw"]
            row["broken"] = ("Programme on Mac B is video/pyrowave.\nThis receiver now takes "
                             "video/raw only, so nothing here can decode it.")
    return state


def fixture_senders(states, refusing=(), no_input=()):
    """N-21: the bench converter's own senders, as `/api/v1/connections` lists
    them. `states` is (name, essence, sending, received_by) per sender; a
    name in `refusing` answers Turn on with the device's refusal. N-27: a
    name in `no_input` is on with nothing coming in on its input — IS-05
    on, IS-04 not transmitting — which `/api/v1/connections` says as
    `signal_in: false`; it still describes its stream, as Unit B's audio
    does."""
    state = fixture()
    sources = []
    for n, (name, essence, sending, received_by) in enumerate(states):
        sources.append({
            "id": f"bmd-s{n}", "name": name, "essence": essence,
            "format": "48 kHz · 2 ch" if essence == "audio" else "1920x1080p60",
            "destination": f"239.21.10.{n + 1}:5004", "also_called": None, "note": None,
            "media_type": "audio/L24" if essence == "audio" else "video/raw",
            "sending": sending, "received_by": received_by, "kind": "third-party",
            "signal_in": (name not in no_input) if sending else None,
            "refuses": name in refusing})
    device = state["nodes"][2]["devices"][0]
    device.update({"id": "bmd-a", "name": "Converter A", "sources": sources})
    return state


JUMBO_SENTENCE = "Nothing is arriving. Check that the switch passes jumbo frames."


def fixture_large(nothing_arriving=False):
    """N-20 (ADR 0035): this Mac's pattern sends large packets (MAXUDP 8020).
    The converter's inputs say nothing, so take 1460; a wall tile on this
    Mac advertised 8960. With `nothing_arriving`, the tile is patched to it
    and its receiver reports nothing arriving."""
    state = fixture()
    pattern = state["nodes"][0]["devices"][0]["sources"][0]
    pattern.update({"format": "1920x1080p60", "media_type": "video/raw", "sending": True,
                    "max_udp": 8020, "large_packets": True})
    tile = {"id": "tile1", "name": "Tile 1", "essence": "video", "receiving": False,
            "source": None, "source_node": None, "source_id": None, "listening_to": None,
            "also_called": None, "note": None, "media_types": ["video/raw"], "max_udp": 8960}
    if nothing_arriving:
        tile.update({"receiving": True, "source": f"{SHORT_NAME} on LunaLux (10.0.0.10)",
                     "source_node": "self", "source_id": "pattern",
                     "listening_to": "239.20.20.1:5004", "signal": False,
                     "signal_by": "receiver", "signal_reason": JUMBO_SENTENCE})
    state["nodes"][0]["devices"][0]["destinations"] = [tile]
    return state


def fixture_kinds():
    """N-20: the page reads each source's `kind`, never a device's name. A
    LunaLux engine whose device is not called "LunaLux" sends a wall output
    and an OBS output; a third-party node whose device *is* called
    "LunaLux" owns its on/off, so its switch is clickable."""
    state = fixture()
    state["nodes"][1]["devices"][0]["name"] = "linux-box"
    state["nodes"][1]["devices"][0]["sources"] = [
        {"id": "wall20", "name": "multiview.PGM raw", "essence": "video",
         "format": "1920x1080p60", "destination": "239.20.2.2:20002", "also_called": None,
         "note": None, "media_type": "video/raw", "sending": False, "kind": "wall"},
        {"id": "obs", "name": "Camera 4", "essence": "video", "format": "1920x1080p60",
         "destination": "239.21.10.9:5004", "also_called": None, "note": None,
         "media_type": "video/raw", "sending": True, "kind": "obs"}]
    state["nodes"][2]["devices"][0].update({"id": "odd", "name": "LunaLux", "sources": [
        {"id": "odd-s1", "name": "Out 1", "essence": "video", "format": "1920x1080p60",
         "destination": "239.21.10.2:5004", "also_called": None, "note": None,
         "media_type": "video/raw", "sending": False, "received_by": [],
         "kind": "third-party"}]})
    return state


# A power cycle: every sender off, addresses kept.
POWER_CYCLED = [("SDI 1", "video", False, []), ("SDI 1/Audio", "audio", False, []),
                ("SDI 2", "video", False, [])]
# N-23: no longer a line of its own — the device heading switch's hover.
ALL_OFF_LINE = "All of Converter A's senders are off. A power cycle does that."
# One off among others: SDI 1 is received, SDI 3 is on and received by
# nothing.
ONE_OFF = [("SDI 1", "video", True, ["SDI 3 on Mac B"]), ("SDI 2", "video", False, []),
           ("SDI 3", "video", True, [])]
# N-27: Unit A at the bench, 2026-10-10 — every sender on, nothing on its
# audio input; and Unit B, every sender on and sending.
ALL_ON = [("SDI 1", "video", True, []), ("SDI 1/Audio", "audio", True, []),
          ("SDI 2", "video", True, [])]


def machines_doc():
    """N-12: `/api/v1/machines` on studio-mac — itself, edit-mac answering
    with a hot CPU, a wall and a broken route, and linux-box refusing the
    token; two senders on one group. N-18: studio-mac's OBS and wall on its
    own build, plus an OBS too old to say; edit-mac's OBS plugin and wall
    built with an older library. LX-16: studio-mac's receive work pinned to
    four CPUs, edit-mac's on every CPU (the fixture's, not the Macs').
    LX-17: studio-mac's receive ring at the X540's 512, short of what the
    installer sets."""
    engine = lambda name, cpu, **more: {
        "machine": name, "label": name, "version": "v0.4.0-12-gabc",
        "ptp": {"enabled": True, "running": True, "state": "locked", "domain": 127},
        "senders": [], "receivers": [], "apps": [], "media_interface_mtu": 9000,
        "utilization": {**utilization(cpu=cpu), "host": name}, **more}
    return {
        "self_key": "n-prawn", "looking": True, "site_token": "studio-b-7f3a",
        "self": engine("studio-mac", 0.2, address="10.0.0.10", receive_cpus={
            "interrupts": "0-1,8-9", "readers": "2-7,10-15", "cpus": 16, "from": "auto",
            "warning": None, "ring": 512, "ring_max": 8192,
            "ring_warning": "The network card's receive ring is 512."}, senders=[
            {"id": "p1", "name": "Pattern 1", "essence": "video",
             "destination": "239.21.10.1:5004", "sending": True}],
            apps=[{"kind": "wall", "name": "Desk wall", "port": 7820, "page": "apps/7820/"}],
            attached=[
                {"app": "lunalux-obs", "instance": "1", "nodes": 3,
                 "version": "v0.3.1-12-gplugin", "library": "v0.4.0-12-gabc"},
                {"app": "lunalux-obs", "instance": "2", "nodes": 1,
                 "version": None, "library": None},
                {"app": "lunalux-multiview", "instance": "9", "nodes": 4,
                 "version": "v0.4.0-12-gabc", "library": "v0.4.0-12-gabc"}]),
        "machines": [
            # N-28: an engine from before host-first names still calls its
            # node "LunaLux (…)"; its own word for itself is the host name.
            {"key": "n-lab", "label": "LunaLux (10.0.0.11)", "href": "http://10.0.0.11:7810/",
             "address": "10.0.0.11",
             "is_self": False, "found_by": ["dns-sd"], "problem": None,
             "engine": engine("edit-mac", 0.95, media_interface_mtu=1500,
                 label="LunaLux (10.0.0.11)",
                 receive_cpus={"interrupts": "0-7", "readers": "0-7", "cpus": 8,
                               "from": "not_pinned",
                               "warning": "Network receive work runs on every CPU here."},
                 apps=[{"kind": "wall", "name": "Studio wall", "port": 7820,
                        "page": "apps/7820/"}],
                 attached=[
                     {"app": "lunalux-obs", "instance": "1", "nodes": 2,
                      "version": "v0.3.1-9-gold", "library": "v0.4.0-3-gstale"},
                     {"app": "lunalux-multiview", "instance": "7", "nodes": 4,
                      "version": "v0.4.0-3-gstale", "library": "v0.4.0-3-gstale"}],
                 receivers=[{"id": "t1", "name": "Tile 1", "essence": "video",
                             "receiving": True, "source": "Pattern 1 on studio-mac",
                             "broken": "Pattern 1 on studio-mac is video/raw."}])},
            {"key": "n-brain", "label": "linux-box", "href": "http://10.0.0.13:7810/",
             "is_self": False, "found_by": ["registry"], "engine": None,
             "problem": "This machine has a different site token.\nSet the same one on every machine."},
        ],
        "groups": [
            {"group": "239.21.10.1:5004", "node": "BMD Converter", "sender": "SDI 1",
             "essence": "video", "sending": True, "lunalux": False, "shared": True},
            {"group": "239.21.10.1:5004", "node": "studio-mac", "sender": "Pattern 1",
             "essence": "video", "sending": True, "lunalux": True, "shared": True},
            {"group": "239.21.99.1:5004", "node": "edit-mac", "sender": "Wall out",
             "essence": "video", "sending": False, "lunalux": True, "shared": False},
            {"group": "239.21.99.2:5004", "node": "studio-mac", "sender": "Pattern 2",
             "essence": "video", "sending": True, "lunalux": True, "large_packets": True,
             "shared": False},
        ],
    }


# The fake server and the fetch it answers through. Runs before the page's
# own script, so the page never sees a real network.
STUB = r"""
<script>
window.__FAKE = { state: null };
window.fetch = async function (url, options) {
  const method = (options && options.method) || 'GET';
  // N-12: the page's URLs are relative (it may be served under
  // /machines/<key>/); an older page's are absolute. Either is one route.
  const path = '/' + String(url).split('?')[0].replace(/^\/+/, '');
  const body = options && options.body ? JSON.parse(options.body) : {};
  const reply = (value, status) =>
    new Response(JSON.stringify(value), {status: status || 200,
      headers: {'Content-Type': 'application/json'}});
  // R-52: what the page asked for, and a failure on every answer when a
  // scenario says so — an error status, a refused connection, or no answer
  // until the page gives up on it, as a real fetch would.
  const fake = window.__FAKE;
  if (fake.asked) fake.asked[path] = (fake.asked[path] || 0) + 1;
  if (fake.fail === '404') return reply({error: 'Not found'}, 404);
  if (fake.fail === 'refused') throw new TypeError('Failed to fetch');
  if (fake.fail === 'hang') {
    return new Promise((_, refuse) => {
      const signal = options && options.signal;
      if (signal) signal.addEventListener('abort', () => refuse(new DOMException('aborted', 'AbortError')));
    });
  }
  if (fake.routes && path in fake.routes) return reply(JSON.parse(JSON.stringify(fake.routes[path])));
  const state = window.__FAKE.state;
  const find = (node, id) => {
    for (const n of (state ? state.nodes : [])) {
      if (n.key !== node) continue;
      for (const d of n.devices) for (const r of d.destinations) if (r.id === id) return r;
    }
    return null;
  };
  if (path === '/api/v1/connections' && state) return reply(JSON.parse(JSON.stringify(state)));
  if (path === '/api/v1/connections/patch' && method === 'POST') {
    window.__FAKE.lastPatch = body;
    const row = find(body.to_node, body.receiver);
    if (!row) return reply({error: 'No such receiver.'});
    // The owner's 2026-09-23 sequence: the box confirms the route, and the
    // wire cannot say who is sending there.
    Object.assign(row, {receiving: true, source: null, source_node: null, source_id: null,
                        listening_to: '239.20.20.1:5004'});
    return reply({message: `Patched ${row.name}.`});
  }
  if (path === '/api/v1/connections/unpatch' && method === 'POST') {
    const row = find(body.node, body.receiver);
    if (!row) return reply({error: 'No such receiver.'});
    if (row.wedged) return reply({error: `${row.name} refused the change (400).`});
    Object.assign(row, {receiving: false, source: null, source_node: null, source_id: null,
                        listening_to: null});
    return reply({message: row.unpatch_message || `Unpatched ${row.name}.`});
  }
  // N-21: a sender's switch, and a device's Turn all on.
  const sourcesOf = (node) => {
    for (const n of (state ? state.nodes : [])) if (n.key === node) return n.devices;
    return [];
  };
  if (path === '/api/v1/connections/switch' && method === 'POST') {
    window.__FAKE.lastSwitch = {path, ...body};
    for (const d of sourcesOf(body.node)) for (const src of d.sources) {
      if (src.id !== body.sender) continue;
      if (src.refuses) {
        return reply({error: `${src.name} would not turn on. The device said: "Sender is locked"`}, 400);
      }
      src.sending = body.on;
      return reply({ok: true, message: `${src.name} is ${body.on ? 'on' : 'off'}.`});
    }
    return reply({error: 'No such sender.'}, 400);
  }
  if (path === '/api/v1/connections/switch-all' && method === 'POST') {
    window.__FAKE.lastSwitch = {path, ...body};
    const device = sourcesOf(body.node).find((d) => d.id === body.device);
    if (!device) return reply({error: 'No such device.'}, 400);
    let turned = 0;
    const refused = [];
    for (const src of device.sources) {
      if (src.sending !== false) continue;
      if (src.refuses) refused.push(`${src.name} would not turn on. The device said: "Sender is locked"`);
      else { src.sending = true; turned += 1; }
    }
    const total = device.sources.length;
    if (refused.length) {
      return reply({error: [`Turned on ${turned} of ${total} senders on ${device.name}.`,
                            ...refused].join('\n')}, 400);
    }
    return reply({ok: true, message: `Turned on ${turned} senders on ${device.name}.`});
  }
  if (path === '/api/v1/demo') return reply(window.__FAKE.demo || {senders: [], groups: []});
  if (path === '/api/v1/demo/start' && method === 'POST') {
    window.__FAKE.started = body;
    window.__FAKE.posts = (window.__FAKE.posts || 0) + 1;
    // N-29: as the server refuses a group someone else has.
    const taken = window.__FAKE.demo && window.__FAKE.demo.taken;
    if (taken && body.destination === taken.group && !body.use_anyway) {
      return reply({ok: false, use_anyway: true,
                    error: `${taken.group.split(':')[0]} is in use by ${taken.by}.\n` +
                           'Pick another group, or use it anyway.'});
    }
    // As the server does (UI-05): the row now advertises what was typed.
    const row = window.__FAKE.demo && window.__FAKE.demo.senders[body.sender || 0];
    if (row && body.destination) row.destination = body.destination;
    return reply({ok: true, message: 'Pattern 1 is starting.'});
  }
  // V-06: the Viewer card — Viewer's own page, and Open Viewer.
  if (path === '/api/v1/viewer') return reply({page: 'http://127.0.0.1:7900/'});
  if (path === '/api/v1/viewer/open' && method === 'POST') {
    window.__FAKE.viewerOpened = (window.__FAKE.viewerOpened || 0) + 1;
    return reply({ok: true, message: 'Opening LunaLux Viewer.'});
  }
  if (path === '/api/v1/machines') return reply(window.__FAKE.machines || {});
  // TOOL-09: each machine's events — this one's, and another's through
  // its `machines/<key>/` door; a machine with none is an older engine.
  const events = path === '/api/v1/events' ? 'here'
    : (path.match(/^\/machines\/([^/]+)\/api\/v1\/events$/) || [])[1];
  if (events) {
    const kept = (window.__FAKE.events || {})[decodeURIComponent(events)];
    if (!kept) return reply({error: 'Not found'}, 404);
    const after = Number((String(url).match(/[?&]after=(\d+)/) || [])[1] || 0);
    return reply({machine: kept.machine, newest: Math.max(0, ...kept.events.map((e) => e.seq)),
                  events: kept.events.filter((e) => e.seq > after)
                    .sort((a, b) => b.seq - a.seq)});
  }
  // UI-08: this machine's clock, as the node service reports it.
  if (path === '/api/v1/ptp') return reply(window.__FAKE.ptp || {});
  // TOOL-05: the Timing page's list, and one log's text.
  if (path === '/api/v1/timing') {
    const t = window.__FAKE.timing || {root: '/results', logs: []};
    return reply({root: t.root, logs: t.logs.map(({text, ...log}) => log)});
  }
  if (path === '/api/v1/timing/log') {
    const id = decodeURIComponent((String(url).match(/[?&]id=([^&]*)/) || [])[1] || '');
    const log = ((window.__FAKE.timing || {}).logs || []).find((l) => l.id === id);
    if (!log) return reply({error: `There is no log ${id}.`}, 404);
    return new Response(log.text, {status: 200, headers: {'Content-Type': 'text/plain'}});
  }
  if (path === '/api/v1/utilization') {
    const u = window.__FAKE.utilization;
    if (u && u.status) return reply(u.body, u.status);
    return reply(u || {error: 'no fixture'}, u ? 200 : 503);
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
  // …all of it: the polls are registered at its end, and stopped here.
  for (let i = 0; i < 50 && typeof POLLERS !== 'undefined' && !POLLERS.length; i++) await sleep(20);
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
                  bad: colour(css.getPropertyValue('--bad').trim()),
                  warn: colour(css.getPropertyValue('--warn').trim()),
                  accent: colour(css.getPropertyValue('--accent').trim()),
                  dim: colour(css.getPropertyValue('--dim').trim())};

  // TOOL-06: the Utilization page, read the way an operator reads it.
  const shown = (id) => !document.getElementById(id).classList.contains('hidden')
    && document.getElementById(id).getBoundingClientRect().height > 0;
  const readUtilization = () => {
    const cell = (td) => {
      const dir = td.querySelector('.util-dir');
      const bar = td.querySelector('.bar span');
      return {text: td.textContent, hot: dir.classList.contains('util-hot'),
              color: getComputedStyle(dir).color,
              bar: bar ? getComputedStyle(bar).backgroundColor : null,
              width: bar ? bar.style.width : null};
    };
    const nics = {};
    for (const tr of document.querySelectorAll('#util-nic-rows tr')) {
      const tds = tr.querySelectorAll('td');
      nics[tr.dataset.nic] = {name: tds[0].textContent, nameColor: getComputedStyle(tds[0]).color,
                              link: tds[1].textContent, in: cell(tds[2]), out: cell(tds[3])};
    }
    const fact = (id) => ({text: document.getElementById(id).textContent,
                           color: getComputedStyle(document.getElementById(id)).color});
    const panel = document.querySelector('#section-utilization .panel').getBoundingClientRect();
    const table = document.getElementById('util-nics').getBoundingClientRect();
    const indicator = document.getElementById('util-indicator');
    return {
      panel: 'utilization',
      waiting: shown('util-waiting') ? document.getElementById('util-waiting').textContent : null,
      facts: shown('util-facts') ? {cpu: fact('util-cpu'), lunalux: fact('util-lunalux-cpu'),
                                    gpu: fact('util-gpu'), memory: fact('util-memory')} : null,
      nics,
      sessions: [...document.querySelectorAll('#util-session-rows tr')].map((tr) => tr.textContent),
      // N-13: the middle cell — receiving, fps and loss, or no signal.
      sessionStates: [...document.querySelectorAll('#util-session-rows tr')].map((tr) => ({
        label: tr.querySelector('td').textContent,
        text: tr.querySelectorAll('td')[1].textContent,
        color: getComputedStyle(tr.querySelectorAll('td')[1]).color})),
      estimated: shown('util-estimated-note'),
      other: document.getElementById('util-other').textContent,
      processes: [...document.querySelectorAll('#util-process-rows tr')].map((tr) => tr.textContent),
      indicator: indicator.classList.contains('hidden') ? null : indicator.textContent,
      overflows: table.right > panel.right + 1,
    };
  };

  // UI-06: the panel's geometry, in a window of the scenario's own size.
  const readLayout = () => {
    const picks = [...document.querySelectorAll('#connections-section .pick')];
    const box = (el) => { const r = el.getBoundingClientRect();
                          return {left: r.left, top: r.top, width: r.width, height: r.height}; };
    const oneLine = (el) => {
      const size = parseFloat(getComputedStyle(el).fontSize);
      return el.getBoundingClientRect().height <= size * 1.8;
    };
    const lines = [...document.querySelectorAll('#connections-section .port .line')];
    const rows = [...document.querySelectorAll(
      '#connections-sources button.port, #connections-destinations .port-row .port')];
    const tallest = Math.max(0, ...rows.map((row) => {
      const size = parseFloat(getComputedStyle(row).fontSize);
      const pad = parseFloat(getComputedStyle(row).paddingTop) +
        parseFloat(getComputedStyle(row).paddingBottom);
      return (row.getBoundingClientRect().height - pad) / size;
    }));
    // The bar reaches the top of the window; then each list scrolls.
    window.scrollTo(0, document.documentElement.scrollHeight);
    const [sources, destinations] = picks;
    // UI-09: the scroll affordance, read before anything is scrolled — the
    // well, and the shaded "more" edge at the foot of each list with rows
    // cut off — then again with the destinations scrolled to their end.
    const shadeOf = (pick) => {
      const shade = pick.parentElement.querySelector('.shade.below');
      if (!shade) return null;
      const r = shade.getBoundingClientRect(), p = pick.getBoundingClientRect();
      return {shown: getComputedStyle(shade).display !== 'none' && r.height > 0,
              atFoot: Math.abs(r.bottom - p.bottom) < 3, text: shade.textContent.trim()};
    };
    const panelBg = getComputedStyle(document.querySelector('#connections-section .panel')).backgroundColor;
    if (typeof updateScrollShades === 'function') updateScrollShades();
    const affordance = {
      well: picks.map((p) => getComputedStyle(p).backgroundColor !== panelBg),
      shadeAtStart: picks.map(shadeOf),
    };
    const pageAt = window.scrollY;
    const before = sources.scrollTop;
    destinations.scrollTop = 400;
    const scrolled = {
      destinations: destinations.scrollTop,
      sourcesAfter: sources.scrollTop - before,
      pageAfter: window.scrollY - pageAt,
      sourcesOverflow: sources.scrollHeight > sources.clientHeight,
      destinationsOverflow: destinations.scrollHeight > destinations.clientHeight,
    };
    sources.scrollTop = 300;
    scrolled.sources = sources.scrollTop;
    scrolled.destinationsAfter = destinations.scrollTop;
    destinations.scrollTop = destinations.scrollHeight;
    if (typeof updateScrollShades === 'function') updateScrollShades();
    affordance.shadeAtEnd = shadeOf(destinations);
    affordance.headingShadowAtEnd = getComputedStyle(destinations.querySelector('h3')).boxShadow;
    // Back to the top, so a screenshot shows the "more" edge an operator
    // first sees.
    destinations.scrollTop = 0;
    if (typeof updateScrollShades === 'function') updateScrollShades();
    const bar = document.getElementById('patchbar');
    return {
      panel: 'layout',
      window: {width: innerWidth, height: innerHeight},
      main: box(document.querySelector('main')),
      columns: picks.map(box),
      bar: bar ? box(bar) : null,
      wrapped: lines.filter((line) => !oneLine(line)).map((line) => line.textContent),
      cut: [...document.querySelectorAll('#connections-section .port .line b')]
        .filter((b) => b.scrollWidth > b.clientWidth + 1).map((b) => b.textContent),
      lines: lines.length,
      tallestRowInLines: tallest,
      scrolled,
      affordance,
    };
  };

  // UI-09: where every row and every button is, to the pixel, so a step
  // can be checked for moving anything under the pointer.
  const geometry = () => {
    const at = (el) => { const r = el.getBoundingClientRect();
                         return {left: r.left, top: r.top, width: r.width, height: r.height}; };
    const rows = {};
    for (const row of document.querySelectorAll('#connections-destinations .port-row')) {
      const buttons = {};
      for (const b of row.querySelectorAll('button')) buttons[b.textContent] = at(b);
      rows[row.querySelector('.port b').textContent] = {row: at(row), buttons};
    }
    return {rows, bar: at(document.getElementById('patchbar')),
            bay: at(document.querySelector('#connections-section .patchbay'))};
  };

  // UI-09: no section opens with prose. Every page, every section heading:
  // the first thing an operator reads under it is not a sentence, and its
  // help is there, hidden, until asked.
  const readProse = () => {
    const words = (text) => text.trim().split(/\s+/).filter(Boolean).length;
    const shownEl = (el) => !el.closest('.hidden') && el.getBoundingClientRect().height > 0
      && getComputedStyle(el).visibility !== 'hidden';
    const pages = {};
    const names = [...document.querySelectorAll('#sidenav a')].map((a) => a.dataset.section);
    for (const name of names) {
      location.hash = '#' + name;
      showSection();
      const page = document.getElementById('section-' + name);
      const sections = [];
      for (const h2 of page.querySelectorAll('h2')) {
        if (!shownEl(h2) || h2.closest('template')) continue;
        const help = h2.querySelector('.help');
        const tip = help && help.querySelector('.tip');
        const hiddenTip = tip ? getComputedStyle(tip).display === 'none' : null;
        let askedTip = null;
        if (help) { help.focus(); askedTip = getComputedStyle(tip).display !== 'none'; help.blur(); }
        // The first visible element under the heading that holds words of
        // its own, in reading order.
        const holder = h2.parentElement;
        let first = null;
        for (const el of holder.querySelectorAll('*')) {
          if (el === h2 || h2.contains(el) || !(h2.compareDocumentPosition(el) & 4)) continue;
          if (!shownEl(el)) continue;
          const own = [...el.childNodes].filter((n) => n.nodeType === 3).map((n) => n.textContent).join(' ');
          if (words(own) === 0) continue;
          // What the page writes there as things happen (an id or a card
          // field) is a status, not the section's introduction.
          first = {tag: el.tagName, cls: el.className, text: el.textContent.trim().slice(0, 120),
                   words: words(el.textContent), live: !!(el.id || (el.dataset && el.dataset.f))};
          break;
        }
        sections.push({title: [...h2.childNodes].filter((n) => n.nodeType === 3)
                         .map((n) => n.textContent).join('').trim(),
                       help: !!help, hiddenTip, askedTip,
                       tipText: tip ? tip.textContent.trim() : null, first});
      }
      pages[name] = sections;
      // UI-09's words: no "box", no "bench", no "This Mac" on screen.
      // A process's own name (`lunalux-bench-app`) is its name, not a word.
      const said = document.body.innerText.match(/(?<![\w-])(box|boxes|bench|this mac)(?![\w-])/gi);
      if (said) pages[name].push({badWords: [...new Set(said)]});
    }
    return {panel: 'prose', pages,
            nav: [...document.querySelectorAll('#sidenav a')].map((a) => a.textContent.trim()),
            statusTitle: document.querySelector('.statusbar h2').textContent.trim()};
  };

  const rowNamed = (name) => [...document.querySelectorAll('#connections-destinations .port-row')]
    .find((row) => row.querySelector('.port b').textContent === name);
  const read = () => {
    const rows = {};
    for (const row of document.querySelectorAll('#connections-destinations .port-row')) {
      rows[row.querySelector('.port b').textContent] = {
        text: row.querySelector('.port').textContent,
        stateColour: getComputedStyle(row.querySelector('.port span')).color,
        stateTitle: row.querySelector('.port span').title,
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
    // N-23: each source row's switch, by name — no label any more, so what
    // it means is read off its classes, its disabled state and its hover —
    // and the device heading's own switch, the same way.
    const switchOf = (el) => {
      const sw = el.querySelector('.switch');
      if (!sw) return null;
      return {on: sw.classList.contains('on'), noInput: sw.classList.contains('no-input'),
              mixed: sw.classList.contains('mixed'), disabled: sw.disabled, title: sw.title,
              background: getComputedStyle(sw).backgroundColor};
    };
    const sourceRows = {};
    for (const row of document.querySelectorAll('#connections-sources .source-row')) {
      const port = row.querySelector('.port');
      const pad = parseFloat(getComputedStyle(port).paddingTop) +
        parseFloat(getComputedStyle(port).paddingBottom);
      sourceRows[row.querySelector('.port b').textContent] = {
        text: port.textContent,
        sub: port.querySelector('.sub').textContent,
        switch: switchOf(row),
        // N-23: the switch sits beside the card, so the card's own height
        // (less its padding, the same way readLayout's tallestRowInLines
        // reads it) is what says whether it is still two lines.
        heightEm: (port.getBoundingClientRect().height - pad) /
          parseFloat(getComputedStyle(port).fontSize)};
    }
    const deviceLines = [...document.querySelectorAll('#connections-sources .device-line')]
      .map((line) => ({text: line.querySelector('span').textContent, switch: switchOf(line)}));
    return {
      rows,
      sources,
      sourceRows,
      deviceLines,
      // N-28: what the "patching from" chip calls the chosen source.
      chip: document.getElementById('patch-from-chip').classList.contains('hidden') ? null
        : document.getElementById('patch-from-chip').textContent.replace(/\s+/g, ' ').trim(),
      // R-40: the too-few-BPF-devices line, wherever it landed.
      warnings: [...document.querySelectorAll('#connections-section .bpf-warning')].map((p) => ({
        text: p.firstChild ? p.firstChild.textContent : '', color: getComputedStyle(p).color,
        // R-46: its one action, when there is one.
        setup: [...p.querySelectorAll('button.capture-setup')].map((b) => ({
          label: b.textContent, disabled: b.disabled})),
        self: !!p.closest('#connections-destinations') &&
          p.closest('details').querySelector('summary').textContent.includes('this machine')})),
      column: document.getElementById('connections-destinations').getBoundingClientRect().height,
      patchbay: document.querySelector('#connections-section .patchbay').getBoundingClientRect().height,
      result: result.classList.contains('hidden') ? null
        : {text: result.textContent, bad: result.classList.contains('bad'),
           ok: result.classList.contains('ok')},
    };
  };

  // UI-04: one pattern row's card, read the way an operator reads it.
  const card = (index) => DEMO_CARDS[index || 0];
  const visible = (el) => !!el && !el.closest('.hidden') && el.getBoundingClientRect().height > 0;
  const readCard = (c) => {
    const f = (name) => $f(c, name);
    return {
      pattern: f('demo-pattern').value,
      block: visible(c.querySelector('.audio-block')),
      tone: {checked: f('demo-tone').checked, disabled: f('demo-tone').disabled},
      ident: {checked: f('demo-channel-id').checked, disabled: f('demo-channel-id').disabled},
      options: visible(f('demo-audio-options')),
      shape: f('demo-shape').value,
      hint: f('demo-shape-hint').textContent,
      advanced: visible(f('demo-audio-advanced')),
      note: f('demo-audio-note').textContent,
      start: f('demo-start').textContent,
      startDisabled: f('demo-start').disabled,
      where: f('demo-where').textContent,
      message: {text: f('demo-message').textContent,
                color: getComputedStyle(f('demo-message')).color},
      // LX-14: the pacer refused real-time priority.
      priority: {shown: visible(f('demo-priority')), text: f('demo-priority').textContent,
                 color: getComputedStyle(f('demo-priority')).color},
      blocks: c.querySelectorAll('.audio-block').length,
      picker: visible(f('demo-color-pick')),
      // N-20: the large-packets checkbox, and why it is greyed.
      large: f('demo-large-packets') ? {checked: f('demo-large-packets').checked,
               disabled: f('demo-large-packets').disabled,
               title: f('demo-large-label').title,
               hint: f('demo-large-hint').textContent} : null,
      // UI-05: where it sends — a box anything can be typed in, and the
      // range offered beside it.
      destination: {type: f('demo-group').type, value: f('demo-group').value,
                    offers: f('demo-group').list
                      ? [...f('demo-group').list.options].map((o) => o.value) : []},
      // N-29: a group someone else has, named, and "Use it anyway".
      refused: {shown: visible(f('demo-group-refused')),
                text: f('demo-group-refused').textContent,
                color: getComputedStyle(f('demo-group-refused')).color},
      anyway: visible(f('demo-group-anyway')),
    };
  };
  const readSender = () => ({panel: 'sender', cards: DEMO_CARDS.map(readCard),
                              started: window.__FAKE.started || null});

  for (const scenario of SCENARIOS) {
    if (ONLY && scenario.name !== ONLY) continue;
    // A layout scenario is measured in a window of its own size (main()).
    if (scenario.window && !ONLY) continue;
    if (scenario.panel === 'sender') {
      const was = location.hash;
      try {
        window.__FAKE.demo = JSON.parse(JSON.stringify(scenario.demo));
        window.__FAKE.started = null;
        location.hash = '#sender';
        showSection();
        DEMO_SHAPE = null;
        delete LAST_PAYLOAD.demo;
        renderDemo(JSON.parse(JSON.stringify(scenario.demo)));
        const pictures = {};
        for (const step of scenario.steps) {
          const c = card(step.card);
          if (step.pattern) {
            $f(c, 'demo-pattern').value = step.pattern;
            $f(c, 'demo-pattern').onchange();
          } else if (step.click) {
            $f(c, step.click).click();
          } else if (step.type) {
            // Bubbling, as a browser's own is: the card listens for any
            // edit to decide whether Apply is offered (UI-07).
            $f(c, step.type.field).value = step.type.value;
            $f(c, step.type.field).dispatchEvent(new Event('input', {bubbles: true}));
          } else if (step.refresh) {
            // The page's own poll arriving while the operator is typing.
            renderDemo(JSON.parse(JSON.stringify(scenario.demo)));
          } else if (step.select) {
            $f(c, step.select.field).value = step.select.value;
            $f(c, step.select.field).dispatchEvent(new Event('change', {bubbles: true}));
          } else if (step.everyPicture) {
            for (const option of [...$f(c, 'demo-pattern').options]) {
              $f(c, 'demo-pattern').value = option.value;
              $f(c, 'demo-pattern').onchange();
              pictures[option.value] = readCard(c);
            }
          } else if (step.start) {
            $f(c, 'demo-start').click();
            await sleep(500);
          } else if (step.anyway) {
            pictures.refusedBefore = readCard(c);
            $f(c, 'demo-group-anyway').click();
            await sleep(500);
          }
        }
        results[scenario.name] = {...readSender(), pictures};
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        // Back where the Connections scenarios expect to be, even when
        // this one threw — a hidden section measures zero height. Left
        // alone for a screenshot.
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      }
      continue;
    }
    if (scenario.panel === 'viewer') {
      const was = location.hash;
      try {
        window.__FAKE.viewerOpened = 0;
        location.hash = '#viewer';
        showSection();
        await refreshViewerCard();
        const open = document.getElementById('viewer-open');
        open.click();
        await sleep(100);
        const link = document.getElementById('viewer-settings');
        const card = document.getElementById('viewer-card');
        results[scenario.name] = {
          panel: 'viewer',
          // UI-09: the card's one line is its heading's hover help now.
          advice: (card.closest('section').querySelector('h2 .tip')
                   || card.querySelector('.advice')).textContent.trim(),
          open: {label: open.textContent.trim(), disabled: open.disabled,
                 background: getComputedStyle(open).backgroundColor},
          link: {label: link.textContent.trim(), href: link.getAttribute('href'),
                 target: link.getAttribute('target')},
          opened: window.__FAKE.viewerOpened,
          slotsOnPage: document.querySelectorAll('#slot-list, #slot-target, #set-slots').length,
        };
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      }
      continue;
    }
    if (scenario.panel === 'remote-bar') {
      // R-51: what N-12's /machines/<key>/ page shows, without serving the
      // page from there: the bar as `refreshStatus` sets it, a page long
      // enough to scroll, scrolled to its end, then the cover over it.
      const was = location.hash;
      const tall = document.createElement('div');
      tall.style.height = '4000px';
      try {
        location.hash = '#machines';
        showSection();
        document.querySelector('main').appendChild(tall);
        $('remote-banner-text').textContent = 'linux-box';
        $('remote-banner-where').textContent = '· 10.0.0.12';
        $('remote-banner').classList.remove('hidden');
        document.body.classList.add('remote');
        window.scrollTo(0, document.documentElement.scrollHeight);
        const bar = $('remote-banner').getBoundingClientRect();
        const back = $('remote-back').getBoundingClientRect();
        const at = (r) => document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        const scrolled = window.scrollY;
        const onTop = at(back) === $('remote-back');
        $('dead-overlay').classList.remove('hidden');
        const overCover = at(back) === $('remote-back');
        results[scenario.name] = {
          panel: 'remote-bar', scrolled, top: bar.top, height: bar.height,
          text: $('remote-banner').textContent.replace(/\s+/g, ' ').trim(),
          backTag: $('remote-back').tagName, onTop, overCover,
          navTop: $('sidenav').getBoundingClientRect().top,
        };
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        // Alone (a screenshot), the window is left as measured.
        if (!ONLY) {
          tall.remove();
          $('dead-overlay').classList.add('hidden');
          $('remote-banner').classList.add('hidden');
          document.body.classList.remove('remote');
          window.scrollTo(0, 0);
          history.replaceState(null, '', was || '#');
          showSection();
        }
      }
      continue;
    }
    if (scenario.panel === 'machines') {
      const was = location.hash;
      try {
        window.__FAKE.machines = scenario.machines;
        delete LAST_PAYLOAD.machines;
        location.hash = '#machines';
        showSection();
        await refreshMachines();
        const rows = {};
        for (const tr of document.querySelectorAll('#machines-rows tr')) {
          const tds = [...tr.querySelectorAll('td')];
          const open = tr.querySelector('.open');
          rows[tr.dataset.key] = {
            cells: tds.map((td) => td.textContent),
            problem: tr.querySelector('.problem') ? {
              text: tr.querySelector('.problem').textContent,
              color: getComputedStyle(tr.querySelector('.problem')).color} : null,
            // An older page's Open and app names were links (`--page`).
            open: open ? (open.dataset.href || open.getAttribute('href')) : null,
            // R-51: buttons, and a name on one line.
            openTag: open ? open.tagName : null,
            appButtons: [...tr.querySelectorAll('td.list .app')].map((b) => ({
              tag: b.tagName, text: b.textContent, lines: b.getClientRects().length,
              height: b.getBoundingClientRect().height,
              lineHeight: parseFloat(getComputedStyle(b).fontSize) * 2,
              whiteSpace: getComputedStyle(b).whiteSpace})),
            hot: [...tr.querySelectorAll('.util-hot')].map((el) => ({
              text: el.textContent, color: getComputedStyle(el).color})),
            broken: [...tr.querySelectorAll('.broken')].map((el) => ({
              text: el.textContent, title: el.title, color: getComputedStyle(el).color})),
            apps: [...tr.querySelectorAll('td.list [data-href], td.list a')]
              .map((a) => a.dataset.href || a.getAttribute('href')),
            tags: [...tr.querySelectorAll('td.list .tag')].map((el) => ({
              text: el.textContent, title: el.title, color: getComputedStyle(el).color})),
          };
        }
        results[scenario.name] = {
          panel: 'machines',
          order: [...document.querySelectorAll('#machines-rows tr')].map((tr) => tr.dataset.key),
          rows,
          groups: [...document.querySelectorAll('#groups-rows tr')].map((tr) => ({
            text: tr.textContent, shared: tr.classList.contains('shared'),
            color: getComputedStyle(tr.querySelector('td')).color})),
          token: document.getElementById('site-token').value,
          // N-25: ten presses of New token, read back off the box.
          newTokens: (() => {
            const before = document.getElementById('site-token').value;
            const made = [];
            for (let i = 0; i < 10; i++) {
              document.getElementById('site-token-new').click();
              made.push(document.getElementById('site-token').value);
            }
            document.getElementById('site-token').value = before;
            document.activeElement.blur();
            return made;
          })(),
          tokenAdvice: (document.querySelector('#site-token').closest('section')
            .querySelector('h2 .tip') || document.querySelector('#site-token').closest('section')
            .querySelector('.advice')).textContent,
        };
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      }
      continue;
    }
    if (scenario.panel === 'ptp') {
      // UI-08: the PTP page, drawn from one `/api/v1/ptp` answer.
      const was = location.hash;
      try {
        window.__FAKE.ptp = JSON.parse(JSON.stringify(scenario.ptp));
        STATUS = scenario.status || null;
        ptpShown = null;
        location.hash = '#ptp';
        showSection();
        await refreshPtp();
        const el = (id) => document.getElementById(id);
        const box = (node) => node.getBoundingClientRect();
        const word = el('ptp-state-word');
        const stamps = el('ptp-stamps');
        const rows = [];
        for (const dt of el('ptp-facts').querySelectorAll('dt')) {
          const dd = dt.nextElementSibling;
          if (!visible(dt)) continue;
          const k = box(dt), v = box(dd);
          const size = parseFloat(getComputedStyle(dd).fontSize);
          rows.push({label: dt.textContent.trim(), value: dd.textContent.trim(),
                     // Label left, value right, on one line.
                     leftOfValue: k.right <= v.left, sameLine: Math.abs(k.top - v.top) < 2,
                     oneLine: v.height <= size * 1.8 + 12,
                     amber: [...dd.querySelectorAll('*')].filter((n) =>
                       getComputedStyle(n).color === tokens.warn).map((n) => n.textContent)});
        }
        // Anything on the clock panel written in a warning colour, and
        // visible — a warning is for something that is wrong.
        const panel = document.querySelector('#section-ptp .panel');
        const coloured = (rgb) => [...panel.querySelectorAll('*')]
          .filter((n) => visible(n) && n.childNodes.length && [...n.childNodes].some(
            (c) => c.nodeType === 3 && c.textContent.trim()) && getComputedStyle(n).color === rgb
            && n.tagName !== 'BUTTON')
          .map((n) => n.textContent.trim());
        // An older page (--page) has no badge and no pre-enable line: read
        // them as absent, so the rules say what is missing.
        const w = box(word), b = stamps ? box(stamps) : null;
        const before = el('ptp-before');
        results[scenario.name] = {
          panel: 'ptp',
          word: {text: word.textContent, color: getComputedStyle(word).color},
          stamps: stamps && visible(stamps) ? {text: stamps.textContent, color: getComputedStyle(stamps).color,
                                     besideWord: b.left >= w.right && b.top < w.bottom && b.bottom > w.top}
                                  : null,
          facts: visible(el('ptp-facts')) ? rows : null,
          before: before && visible(before) ? {text: before.textContent.trim(),
                                               color: getComputedStyle(before).color,
                                               underSwitch: box(before).top >= box(el('ptp-toggle')).bottom
                                                 && box(before).top - box(el('ptp-toggle')).bottom < 24}
                                             : null,
          mechanism: el('ptp-mechanism').textContent.trim(),
          // PTP-09: the last lock loss's reason, under the readout.
          lossWhy: el('ptp-loss-why') && visible(el('ptp-loss-why'))
            ? el('ptp-loss-why').textContent.trim() : null,
          amber: coloured(tokens.warn),
          red: coloured(tokens.bad),
          dim: getComputedStyle(el('ptp-toggle-hint')).color,
        };
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      }
      continue;
    }
    if (scenario.panel === 'polling') {
      // R-52: the page's own polls, running, counted in every section —
      // healthy, then with every answer failing one way, then healthy
      // again to see the page come back.
      try {
        Object.assign(window.__FAKE, JSON.parse(JSON.stringify(scenario.fake)));
        window.__FAKE.asked = {};
        const sections = [...document.querySelectorAll('#sidenav a')].map((a) => a.dataset.section);
        startPolling(true);
        await sleep(3000);
        const out = {panel: 'polling', seconds: scenario.seconds, pollers: POLLERS.length, modes: []};
        for (const mode of scenario.modes) {
          window.__FAKE.fail = mode === 'healthy' ? null : mode;
          const bySection = {};
          for (const section of sections) {
            location.hash = '#' + section;
            await sleep(1000);             // the section's own first refresh
            window.__FAKE.asked = {};
            await sleep(scenario.seconds * 1000);
            bySection[section] = window.__FAKE.asked;
          }
          window.__FAKE.fail = null;
          window.__FAKE.asked = {};
          await sleep(scenario.recover * 1000);
          out.modes.push({mode, sections: bySection, recovered: window.__FAKE.asked,
                          last: sections.at(-1)});
        }
        stopPolling();
        results[scenario.name] = out;
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    if (scenario.panel === 'processes') {
      // N-19: the Processes panel, drawn from one `/api/v1/ps` answer.
      try {
        const was = location.hash;
        location.hash = '#system';
        showSection();
        renderPs(JSON.parse(JSON.stringify(scenario.ps)));
        const itself = document.getElementById('ps-itself');
        // UI-09: it lives in the heading's hover help, so it is read
        // whether or not the help is open.
        results[scenario.name] = {
          panel: 'processes',
          itself: !itself.classList.contains('hidden') && itself.textContent ? itself.textContent : null,
          chip: shown('ps-indicator') ? document.getElementById('ps-indicator').textContent : null,
          rows: [...document.querySelectorAll('#ps-rows tr')].map((tr) => ({
            text: tr.textContent, color: getComputedStyle(tr).color})),
        };
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    if (scenario.panel === 'events') {
      // TOOL-09: System → Events, every machine's, then each filter as an
      // operator would pick it.
      try {
        window.__FAKE.machines = scenario.machines;
        window.__FAKE.events = scenario.events;
        const was = location.hash;
        location.hash = '#settings';
        showSection();
        await refreshEvents();
        const read = () => ({
          rows: [...document.querySelectorAll('#events-rows tr')].map((tr) => ({
            cells: [...tr.children].map((td) => td.textContent),
            tone: tr.className,
            whatColour: getComputedStyle(tr.querySelector('.what')).color})),
          empty: shown('events-empty') ? document.getElementById('events-empty').textContent : null,
        });
        const all = read();
        const head = [...document.querySelectorAll('#events-table th')].map((th) => th.textContent);
        const machines = [...document.getElementById('events-machine').options].map((o) => o.textContent);
        const pick = (id, value) => {
          const el = document.getElementById(id);
          el.value = value;
          el.dispatchEvent(new Event(el.tagName === 'INPUT' ? 'input' : 'change'));
          return read();
        };
        const problems = pick('events-kind', 'problem');
        const routes = pick('events-kind', 'route');
        pick('events-kind', '');
        const lab = pick('events-machine', 'lab');
        pick('events-machine', '');
        const wall = pick('events-stream', 'wall 1');
        const none = pick('events-stream', 'nothing called this');
        pick('events-stream', '');
        results[scenario.name] = {panel: 'events', head, machines, all, problems, routes, lab, wall, none,
                                  hover: document.querySelector('#events-section h2').title};
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    if (scenario.panel === 'timing') {
      try {
        window.__FAKE.timing = scenario.timing;
        TIMING.loaded.clear();
        drawTiming();
        const was = location.hash;
        location.hash = '#timing';
        showSection();
        await refreshTiming();
        for (const id of scenario.tick || []) {
          const row = [...document.querySelectorAll('#timing-list label')]
            .find((l) => l.querySelector('.what').title === id);
          if (!row) throw new Error(`no row for ${id}`);
          row.querySelector('input').click();
          await sleep(150);
        }
        if (scenario.align) {
          // As an operator picks it from the menu.
          const align = document.getElementById('timing-align');
          align.value = scenario.align;
          align.dispatchEvent(new Event('change'));
          await sleep(50);
        }
        const canvases = [...document.querySelectorAll('#timing-charts canvas')];
        const inked = (canvas) => {
          // How many different colours the chart drew: a blank canvas is one.
          const data = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data;
          const seen = new Set();
          for (let i = 0; i < data.length; i += 4 * 97) seen.add(`${data[i]},${data[i + 1]},${data[i + 2]}`);
          return seen.size;
        };
        const table = document.getElementById('timing-budget-table');
        results[scenario.name] = {
          panel: 'timing',
          rows: [...document.querySelectorAll('#timing-list label')].map((l) => l.textContent),
          root: document.getElementById('timing-root').textContent,
          empty: shown('timing-empty'),
          charts: [...document.querySelectorAll('#timing-charts .timing-chart')].map((c) => c.id),
          canvases: canvases.map((c) => ({id: c.parentNode.id, width: c.width, height: c.height,
                                          colours: inked(c), png: c.toDataURL('image/png').slice(0, 22)})),
          saves: [...document.querySelectorAll('#timing-charts .timing-save')].map((b) => b.textContent),
          table: table ? [...table.querySelectorAll('tr')].map((tr) =>
            [...tr.children].map((td) => td.textContent)) : null,
          series: [...TIMING.loaded.values()].flatMap((src) => src.series.map((x) => ({
            chart: x.chart, name: x.name, last: x.points[x.points.length - 1][1],
            count: x.points.length}))),
          drawn: TIMING.drawn || [],
        };
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    if (scenario.panel === 'this-machine') {
      // UI-09: the status bar, drawn from one `/api/v1/status` answer.
      try {
        renderStatus(JSON.parse(JSON.stringify(scenario.status)));
        const el = (id) => document.getElementById(id);
        const items = (id) => [...el(id).querySelectorAll('.item')].map((i) => ({
          group: i.querySelector('.group').textContent, name: i.querySelector('.who').textContent}));
        const dts = [...document.querySelectorAll('#status-onair dt')];
        results[scenario.name] = {
          panel: 'this-machine',
          title: document.querySelector('.statusbar h2').textContent.trim(),
          labels: dts.map((dt) => dt.textContent.trim()),
          // Label left of its list, on the same line.
          beside: dts.every((dt) => { const k = dt.getBoundingClientRect(),
                                          v = dt.nextElementSibling.getBoundingClientRect();
                                      return k.right <= v.left && Math.abs(k.top - v.top) < 2; }),
          sending: items('status-sending'), receiving: items('status-receiving'),
          sendingText: el('status-sending').textContent.trim(),
          receivingText: el('status-receiving').textContent.trim(),
          headline: el('status-headline').classList.contains('hidden') ? null : el('status-headline').textContent,
          advice: el('status-advice').classList.contains('hidden') ? null : el('status-advice').textContent,
          channels: !el('channels-section').classList.contains('hidden'),
          where: el('where').textContent,
        };
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    if (scenario.panel === 'prose') {
      const was = location.hash;
      try {
        results[scenario.name] = readProse();
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      } finally {
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      }
      continue;
    }
    if (scenario.panel === 'utilization') {
      try {
        window.__FAKE.utilization = scenario.utilization;
        delete LAST_PAYLOAD.utilization;
        const was = location.hash;
        location.hash = '#utilization';
        showSection();
        await refreshUtilization();
        results[scenario.name] = readUtilization();
        // Back where the Connections scenarios expect to be: a hidden
        // section measures zero height. Left alone for a screenshot.
        if (!ONLY) { history.replaceState(null, '', was || '#'); showSection(); }
      } catch (e) {
        results[scenario.name] = {error: String(e && e.stack || e)};
      }
      continue;
    }
    try {
      window.__FAKE.state = JSON.parse(JSON.stringify(scenario.fixture));
      // What /api/v1/status said about this machine (R-40's BPF line).
      STATUS = scenario.status || null;
      PATCH_FROM = null;
      patchFromMissing = 0;
      window.__FAKE.lastPatch = null;
      window.__FAKE.lastSwitch = null;
      // UI-06: every scenario starts on Both, the default, unless it says.
      if (typeof setEssences === 'function') setEssences(scenario.essences || 'both');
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
      const snaps = {};
      for (const step of scenario.steps) {
        if (step.snap) {
          // UI-09: where everything is right now.
          snaps[step.snap] = geometry();
        } else if (step.choose) {
          const button = [...document.querySelectorAll('#connections-sources button.port')]
            .find((b) => b.querySelector('b').textContent === step.choose);
          if (!button) throw new Error(`no source named ${step.choose}`);
          button.click();
        } else if (step.essences) {
          const button = document.querySelector(`#essences button[data-essences="${step.essences}"]`);
          if (!button) throw new Error(`no ${step.essences} toggle`);
          button.click();
        } else if (step.change) {
          // What the next poll says about a source: the OBS output was
          // switched to another codec, and nobody clicked anything.
          for (const n of window.__FAKE.state.nodes) {
            for (const d of n.devices) {
              for (const src of d.sources) {
                if (src.id === step.change.source) Object.assign(src, step.change.to);
              }
            }
          }
          await refreshConnections();
        } else if (step.pressSource || step.pressDevice) {
          // N-23: a source row's switch, or a device heading's.
          const within = step.pressSource
            ? [...document.querySelectorAll('#connections-sources .source-row')]
                .find((row) => row.querySelector('.port b').textContent === step.pressSource)
            : document.querySelector('#connections-sources .device-line');
          if (!within) throw new Error(`nothing to press ${JSON.stringify(step)}`);
          const button = within.querySelector('.switch');
          if (!button) throw new Error('no switch there');
          button.click();
          await sleep(3000);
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
      results[scenario.name] = scenario.panel === 'layout' ? readLayout()
        : {...read(), snaps, lastPatch: window.__FAKE.lastPatch || null,
           // ADR 0036: no "patch at" anywhere on the panel.
           patchAt: !!document.getElementById('patch-at')
             || /patch at/i.test(document.getElementById('connections-section').innerText),
           lastSwitch: window.__FAKE.lastSwitch || null,
           destinationsShown: [...document.querySelectorAll('#connections-destinations .port-row .port b')]
             .map((b) => b.textContent),
           sourcesShown: [...document.querySelectorAll('#connections-sources button.port b')]
             .map((b) => b.textContent)};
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

GB = 1_000_000_000


def ps_lunalux_itself():
    """`/api/v1/ps` on studio-mac, 2026-09-29: the engine and its Settings
    window, both launchd's children, which the owner could not tell from
    orphans (N-19)."""
    row = lambda pid, name, part: {
        "pid": pid, "name": name, "runtime": "10:56:23", "cpu_percent": 0.0,
        "started_by": "launchd (pid 1) — this app was opened normally",
        "unwatched": False, "part": part, "sender": None}
    return {"processes": [row(78403, "lunalux-bench-ap", "app"),
                          row(78445, "lunalux-settings", "settings")],
            "error": None}


def ps_with_a_stray():
    """LunaLux, and a pattern nobody is watching: the chip's own case."""
    doc = ps_lunalux_itself()
    doc["processes"].append({
        "pid": 731, "name": "lunalux-pattern", "runtime": "05:24:00", "cpu_percent": 63.0,
        "started_by": "orphaned — its parent is launchd (pid 1)", "unwatched": True,
        "part": None, "sender": None})
    return doc


def utilization(rx=3 * GB, tx=3 * GB, cpu=0.37, gpu=0.18):
    """One `/api/v1/utilization` document: studio-mac, with en5 as the
    media interface at 10 Gb/s and Wi-Fi (no link speed) as the node's."""
    link = 10 * GB
    frac = lambda bps: bps / link
    return {
        "host": "studio-mac", "at_unix_ms": 0, "interval_ms": 1000,
        "hot_above": 0.9,
        "cpu": {"fraction": cpu, "cores": 8, "lunalux_fraction": 0.12},
        "memory": {"used_bytes": 12 * 1073741824, "total_bytes": 16 * 1073741824, "fraction": 0.75},
        "gpus": [] if gpu is None else [{"name": "Apple M2", "fraction": gpu, "clock_mhz": None}],
        "nics": [
            {"name": "en5", "role": "media", "link_bps": link, "rx_bps": rx, "tx_bps": tx,
             "rx_fraction": frac(rx), "tx_fraction": frac(tx),
             "fraction": max(frac(rx), frac(tx)), "hot": max(frac(rx), frac(tx)) > 0.9},
            {"name": "en0", "role": "node", "link_bps": None, "rx_bps": 2_400_000,
             "tx_bps": 310_000, "rx_fraction": None, "tx_fraction": None,
             "fraction": None, "hot": False},
        ],
        "lunalux": {
            "interface": "en5", "rx_bps": 2_617_000_000, "tx_bps": 3 * GB,
            "other_rx_bps": max(0, rx - 2_617_000_000), "other_tx_bps": max(0, tx - 3 * GB),
            "sessions": [
                {"label": "studio-mac.Bars", "kind": "sender", "direction": "out",
                 "bps": 3 * GB, "estimated": False},
                {"label": "Slot 1", "kind": "receiver", "direction": "in",
                 "bps": 2_617_000_000, "estimated": True},
            ],
        },
        "processes": [
            {"pid": 501, "name": "lunalux-pattern", "cpu_percent": 84.2, "lunalux": True},
            {"pid": 777, "name": "obs", "cpu_percent": 212.5, "lunalux": False},
        ],
    }


def utilization_reported():
    """N-13: this machine's receivers reporting what they get — a viewer
    window with frames and some loss, an OBS source getting nothing — beside
    a Watch window, which is not on the node and is still estimated."""
    doc = utilization()
    report = lambda signal, fps, lost, age: {
        "listening_ms": 60_000, "bytes_per_s": 327_000_000 if signal else 0,
        "frames_per_s": fps, "packets_lost": lost, "frames_damaged": 0,
        "last_frame_age_ms": age, "signal": signal}
    doc["lunalux"]["sessions"] = [
        {"label": "studio-mac.Bars", "kind": "sender", "direction": "out",
         "bps": 3 * GB, "estimated": False},
        {"label": "studio-mac.viewer.Program", "kind": "receiver", "direction": "in",
         "bps": 2_616_000_000, "estimated": False, "report": report(True, 59.94, 3, 16)},
        {"label": "OBS Camera 4", "kind": "receiver", "direction": "in",
         "bps": 0, "estimated": False, "report": report(False, 0, 0, 4_200)},
        {"label": "Watch: SDI 1", "kind": "receiver", "direction": "in",
         "bps": 2_617_000_000, "estimated": True},
    ]
    doc["receive"] = {"bpf_devices_usable": 8, "bpf_devices_wanted": 8}
    return doc


# R-40: what /api/v1/status says on a Mac whose boot daemon predates
# provisioning (server.rs's bpf_json). R-46: no terminal command in it —
# the fix is the page's "Set up capture…" button.
BPF_WARNING = ("Only 4 BPF capture devices are usable on this machine. Receivers past that "
               "fall back to the socket path and lose packets.")
# LX-13: a Linux machine whose net.core.rmem_max would clamp every stream's
# receive buffer (server.rs's receive_json). The installer sets it.
RECEIVE_WARNING = ("Receive buffers are capped at 4 MB on this machine. "
                   "A busy wall has little room to ride out a stall. "
                   "Installing LunaLux again raises it to 16 MB.")
# R-46: set up, but this login cannot open the devices yet (capture_setup.rs).
BPF_NEEDS_LOGIN = ("Capture is set up, but this login does not have it yet. "
                   "Log out and back in, and the warning goes.")


def demo_on_base(advertised=None):
    """`/api/v1/demo` on a machine whose pool starts at the owner's
    per-machine convention, 239.21.155.1. `advertised` is where the row
    says it sends when that is not the pool's first group (UI-05); the
    list offers free groups of the pool (N-29)."""
    base = demo()
    base["groups"] = [{"address": f"239.21.155.{n + 1}:5004"} for n in range(3)]
    base["senders"][0]["destination"] = advertised or "239.21.155.1:5004"
    return base


def demo(default_shape="embed", live=False, request=None, not_sending=None,
         priority_warning=None, large_packets_unavailable=None, receivers=None,
         stopped=False, settings=None):
    """`/api/v1/demo`: one pattern row on a machine whose clock setting is PTP.
    `default_shape` is what the server says when a converter is configured
    (embed) or not (standard); `live` puts a stream on the row, started
    with `request` (the page's shape) and, with `not_sending`, running but
    putting nothing on the wire (N-15). `receivers` is who the node says is
    receiving it; `stopped` a row that was stopped, and `settings` what the
    row is set to (P-10)."""
    state = None
    if stopped:
        state = {"phase": "stopped", "finished": True, "message": "", "advice": None,
                 "pattern": "scrolling grid, 1280x720@60", "channel": "",
                 "destination": "239.21.10.1:5004", "sdp": None, "clock": None,
                 "watch": False, "stats": None, "log": [], "started_at": 1,
                 "request": settings, "not_sending": None, "priority_warning": None}
    if live:
        state = {"phase": "live", "finished": False, "message": "",
                 "advice": None, "pattern": "100% colour bars, 1920x1080@60",
                 "channel": "", "destination": "239.21.10.1:5004", "sdp": "v=0\n",
                 "clock": "PTP · grandmaster 00-11-22-FF-FE-33-44-55 · domain 127",
                 "watch": False, "stats": None, "log": [], "started_at": 1,
                 "request": request, "not_sending": not_sending,
                 "priority_warning": priority_warning, "receivers": receivers or []}
    return {"senders": [{"index": 0, "name": "Pattern 1", "label": "studio-mac · Pattern 1",
                         "destination": "239.21.10.1:5004",
                         "state": state, "settings": settings}],
            "groups": [{"address": "239.21.10.3:5004"}],
            "default_shape": default_shape, "clock_setting": "PTP",
            "large_packets_unavailable": large_packets_unavailable}


def ptp(state="locked", mechanism="software", steps=1, enabled=True, running=True, **more):
    """UI-08: `/api/v1/ptp` as the node service writes it (wire.rs's
    ptp_status_json). Off, it is PtpStatus::off: no follower, so no
    mechanism yet. On, a locked follower on domain 127 — software on a Mac,
    hardware on linux-box's card with what reconciling it costs."""
    if not running:
        return {"enabled": enabled, "running": False, "interface": "en8", "domain": 127,
                "mechanism": "unknown", "timestamp_note": None, "reconcile_ns": None,
                "reconcile_us": None, "state": "off", "locked": False, "hears_master": False,
                "offset_ns": None, "offset_us": None, "offset_now_ns": None,
                "offset_now_us": None, "freq_ppb": None, "freq_ppm": None,
                "path_delay_ns": None, "path_delay_us": None, "trend": [],
                "grandmaster": None, "steps": 0, "region": None, **more}
    hardware = mechanism == "hardware"
    reconcile = 180 if hardware else None
    return {"enabled": True, "running": True, "interface": "en8", "domain": 127,
            "mechanism": mechanism, "timestamp_note": None, "reconcile_ns": reconcile,
            "reconcile_us": reconcile / 1000 if reconcile else None,
            "state": state, "locked": state == "locked", "hears_master": True,
            "offset_ns": 500 if hardware else 31_000, "offset_us": 0.5 if hardware else 31.0,
            "offset_now_ns": -210.0 if hardware else 12_400.0,
            "offset_now_us": -0.21 if hardware else 12.4,
            "freq_ppb": -4_210.0, "freq_ppm": -4.21,
            "path_delay_ns": 2_800.0, "path_delay_us": 2.8,
            "trend": [{"ago_s": 30 - n, "offset_us": (n % 5) - 2.0} for n in range(30)],
            "grandmaster": {"identity": "00-11-22-FF-FE-33-44-55", "source_port": "1",
                            "domain": 127, "version": "2.0", "priority1": 128,
                            "priority2": 128, "clock_class": 6, "clock_accuracy": 33,
                            "offset_scaled_log_variance": 20061, "steps_removed": 1,
                            "time_source": 32, "traceable": True},
            "steps": steps, "region": "/tmp/lunalux-ptp", "note": None,
            # PTP-09: lock losses in the last hour, and the last one's cause.
            "lock_losses_last_hour": 0, "last_lock_loss": None, **more}


# LX-14: demo.rs's ORDINARY_PRIORITY_WARNING, as the server sends it.
ORDINARY_PRIORITY = ("Sending at ordinary priority.\n"
                     "This machine refused LunaLux real-time priority, so packets leave late "
                     "when it is busy.\nInstalling LunaLux again grants it.")


PICTURES = ["bars", "grid", "sync-test", "gradient", "latency", "solid", "image"]

# N-15: what a row restarted by Bench (N-11) was started with — the owner's
# 720p grid, not the page's 1080p bars.
GRID_720P = {"pattern": "grid", "pitch": 64, "scroll": 3, "width": 1280, "height": 720,
             "rate": 60, "moving": False, "destination": None,
             "channel": "", "watch": False, "payload_budget": None}


# UI-07: a row sending the Channel ID in stereo — the bench day's first
# step, before the operator asked for SDI embed.
IDENT_STEREO = {**GRID_720P, "tone": True, "channel_id": True, "shape": "standard",
                "antiphase": False}


# TOOL-05: LAT-02's own runs, raw in → PyroWave out, before and after its
# cuts — the budget lines exactly as OBS wrote them at the end of each
# transmission (lunalux-obs/docs/evidence/lat-02-20261001-*/obs.log). The
# "before" log also carries the mid-run budget its Save report printed,
# first, so the check proves the page takes the run's *last* budget.
LAT02_BEFORE = """\
Latency budget, in frames of 16.67 ms (LAT-02):
Latency 1 first packet → in OBS: 1.91 frames (1.33–2.03). Of it, the engine's reassembly: 0.99.
Latency 2 in OBS → on the canvas: 1.88 frames (1.77–2.48).
Latency 3 canvas → output: 1.70 frames (1.45–7.16).
Latency 4 output → sender: 0.09 frames (0.03–0.37).
Latency 5 sender's queue: 3.08 frames.
Latency 6 taken → slot: 1.00 frames. Of it, encode 0.45 and unpack 0.00.
Latency total on this machine: 9.66 frames, first packet in to first packet out.
info: [lunalux] transmission ended: frames from OBS 2474, submitted 2474, sent 2470
info: [lunalux] Latency budget, in frames of 16.67 ms (LAT-02):
info: [lunalux] Latency 1 first packet → in OBS: 1.91 frames (1.33–2.03). Of it, the engine's reassembly: 0.99.
info: [lunalux] Latency 2 in OBS → on the canvas: 1.88 frames (1.77–2.48).
info: [lunalux] Latency 3 canvas → output: 1.67 frames (1.38–7.16).
info: [lunalux] Latency 4 output → sender: 0.08 frames (0.03–0.37).
info: [lunalux] Latency 5 sender's queue: 3.28 frames.
info: [lunalux] Latency 6 taken → slot: 1.00 frames. Of it, encode 0.44 and unpack 0.00.
info: [lunalux] Latency total on this machine: 9.83 frames, first packet in to first packet out.
"""
LAT02_AFTER = """\
info: [lunalux] Latency budget, in frames of 16.67 ms (LAT-02):
info: [lunalux] Latency 1 first packet → in OBS: 1.88 frames (0.99–2.11). Of it, the engine's reassembly: 0.99.
info: [lunalux] Latency 2 in OBS → on the canvas: 0.00 frames (0.00–0.00).
info: [lunalux] Latency 3 canvas → output: 1.56 frames (1.35–7.80).
info: [lunalux] Latency 4 output → sender: 0.04 frames (0.03–0.31).
info: [lunalux] Latency 5 sender's queue: 0.02 frames.
info: [lunalux] Latency 6 taken → slot: 0.89 frames. Of it, encode 0.28 and unpack 0.00.
info: [lunalux] Latency total on this machine: 4.39 frames, first packet in to first packet out.
"""


def timing_log(id, text, kind="budget", tool=None, title=None):
    folder, _, name = id.rpartition("/")
    return {"id": id, "name": name, "folder": folder, "kind": kind, "bytes": len(text),
            "modified_ms": 1790900000000, "tool": tool, "title": title, "text": text}


def timing_run_log():
    """A wall's run log, three seconds of it: SDI 1 writes `stages`; SDI 2
    is an older log's tile with only its receiver ticks, so its receive
    time is worked out from the latency meter; a sender goes late."""
    lines = [{"kind": "header", "at": "2026-10-01T21:00:00.000Z", "uptime_ms": 0,
              "tool": "multiview"}]
    for second in range(1, 4):
        ms = second * 1000
        lines.append({"kind": "event", "at": "", "uptime_ms": ms, "event": "stages",
                      "subject": "SDI 1", "unit": "ms", "frame_ms": 16.667,
                      "order": "receive,upload,dispatch",
                      "receive": 16.0 + second, "upload": 0.6, "dispatch": 0.1})
        lines.append({"kind": "receiver_tick", "uptime_ms": ms, "name": "SDI 2",
                      "packets_lost": 100 * second,
                      "latency": {"samples": 60 * second, "mean_ns": 20_000_000},
                      "rate": {"drift_ppb": -20_000}})
        # The wall's GPU passes, which carry the record's own clock as a
        # field ending in _ms too: that is not a stage.
        lines.append({"kind": "event", "uptime_ms": ms, "event": "gpu_budget",
                      "total_ms": 3.0, "tiles_ms": 1.25, "compose_ms": 1.75})
        lines.append({"kind": "sender_tick", "uptime_ms": ms, "name": "Pattern 1",
                      "frames_sent": 60 * second,
                      "tx": {"packets_late": 120 * second},
                      "pacer": {"emit_ns_total": 60 * second * 300_000}})
    lines.append({"kind": "closed", "uptime_ms": 3500})
    return "\n".join(json.dumps(l) for l in lines) + "\n"


def timing_obs_run_log():
    """OBS's run log, as the plugin writes it (TOOL-08): its header names
    the tool `obs`; a `stages` record a second for the source (receive)
    and the output (stages 2-6 and, PyroWave out, encode inside slot).
    Opened at 21:00:00."""
    lines = [{"kind": "header", "at": "2026-10-01T21:00:00.000Z", "uptime_ms": 0,
              "tool": "obs"}]
    for second in range(1, 6):
        ms = second * 1000
        lines.append({"kind": "event", "at": "", "uptime_ms": ms, "event": "stages",
                      "subject": "Latency", "unit": "ms", "frame_ms": 16.667,
                      "order": "receive", "receive": 31.0 + second / 10})
        lines.append({"kind": "event", "at": "", "uptime_ms": ms + 40, "event": "stages",
                      "subject": "LunaLux Output", "unit": "ms", "frame_ms": 16.667,
                      "order": "canvas,output,handover,queue,slot,encode",
                      "canvas": 0.0, "output": 27.0, "handover": 0.7, "queue": 0.3,
                      "slot": 14.8, "encode": 4.6 + second / 10})
    lines.append({"kind": "closed", "uptime_ms": 5500})
    return "\n".join(json.dumps(l) for l in lines) + "\n"


def timing_wall_beside_obs():
    """The wall that watched it, opened three seconds after OBS: the
    pattern's raw tile, and OBS's PyroWave output on a compressed tile with
    its own receive (TOOL-08) and its decode inside it."""
    lines = [{"kind": "header", "at": "2026-10-01T21:00:03.000Z", "uptime_ms": 0,
              "tool": "multiview"}]
    for second in range(1, 6):
        ms = second * 1000
        lines.append({"kind": "event", "at": "", "uptime_ms": ms, "event": "stages",
                      "subject": "raw", "unit": "ms", "frame_ms": 16.667,
                      "order": "receive,upload,dispatch",
                      "receive": 16.5, "upload": 0.6, "dispatch": 0.1})
        lines.append({"kind": "event", "at": "", "uptime_ms": ms, "event": "stages",
                      "subject": "coded", "unit": "ms", "frame_ms": 16.667,
                      "order": "receive,decode_wait,decode,upload,dispatch",
                      "receive": 24.0 + second, "decode_wait": 0.1, "decode": 6.5,
                      "upload": 0.6, "dispatch": 0.1})
    lines.append({"kind": "closed", "uptime_ms": 5500})
    return "\n".join(json.dumps(l) for l in lines) + "\n"


TIMING_OBS_AND_WALL = {"root": "/Users/operator/Library/Application Support/LunaLux/results", "logs": [
    timing_log("logs/obs/obs-2026-10-01T21-00-00Z.jsonl", timing_obs_run_log(),
               kind="jsonl", tool="obs"),
    timing_log("logs/multiview/multiview-2026-10-01T21-00-03Z.jsonl", timing_wall_beside_obs(),
               kind="jsonl", tool="multiview"),
]}


TIMING_LAT02 = {"root": "/Users/operator/Library/Application Support/LunaLux/results", "logs": [
    timing_log("lat-02-20261001-174941-raw-pyrowave/obs.log", LAT02_BEFORE,
               title="LAT-02 — PyroWave in, raw out through OBS (20261001-174941)"),
    timing_log("lat-02-20261001-175403-raw-pyrowave/obs.log", LAT02_AFTER,
               title="LAT-02 — PyroWave in, raw out through OBS (20261001-175403) — after"),
    timing_log("logs/multiview/multiview-2026-10-01T21-00-00Z.jsonl", timing_run_log(),
               kind="jsonl", tool="multiview"),
]}


def events_two_machines():
    """TOOL-09: studio-mac stopped and restarted its pattern for a second;
    edit-mac's wall, receiving it, went black for that second; old-mac
    runs a LunaLux older than Events."""
    t = 1_760_000_000_000
    def e(seq, ms, what, stream, detail, cause=None):
        return {"seq": seq, "at_unix_ms": t + ms, "what": what, "stream": stream,
                "cause": cause, "detail": detail}
    machines = {"machines": [
        {"key": "lab", "label": "edit-mac (10.0.0.11)"},
        {"key": "old", "label": "old-mac (10.0.0.13)"},
    ]}
    events = {
        "here": {"machine": "studio-mac (10.0.0.10)", "events": [
            e(1, 0, "Sender stopped", "studio-mac · Pattern 1", "Stopped sending to 239.21.10.1:5004."),
            e(2, 1_000, "Sender started", "studio-mac · Pattern 1", "Sending to 239.21.10.1:5004."),
        ]},
        "lab": {"machine": "edit-mac (10.0.0.11)", "events": [
            e(7, -60_000, "Route made", "edit-mac · Wall 1 · SDI 1", "Now receiving studio-mac · Pattern 1."),
            e(8, 1_300, "Dropout", "edit-mac · Wall 1 · SDI 1", "Black for 1.0 s (about 60 frames).",
              "No frames arrived: its sender paused, or the network did not carry them."),
        ]},
    }
    return machines, events


EVENTS_MACHINES, EVENTS_LOGGED = events_two_machines()

# R-52: what the polls read while they run — enough that every refresh
# succeeds, so "healthy" is healthy and a failure is the one injected.
POLLING_FAKE = {
    "state": fixture(), "demo": demo(), "ptp": ptp(), "utilization": utilization(),
    "machines": machines_doc(),
    "routes": {"/api/status": this_machine_status(), "/api/settings": {"interfaces": []},
               "/api/ps": ps_lunalux_itself(), "/api/run": None, "/api/watch": {"channels": []}},
}

SCENARIOS = [
    # R-52: requests a second in every section, healthy and failing. Its own
    # Chrome (the `window`), with the virtual time it needs (`budget`).
    {"name": "polling-under-failure", "panel": "polling", "fake": POLLING_FAKE,
     # `recover`: a request left hanging gives up at 25 s, then the
     # longest backoff is 30 s.
     "modes": ["healthy", "404", "refused", "hang"], "seconds": 10, "recover": 60,
     "window": (1400, 1100), "budget": 900000,
     "silent": "the page never reported back — a poll asking again with no wait keeps it "
               "too busy to finish"},
    {"name": "events-a-dropout-and-its-cause", "panel": "events",
     "machines": EVENTS_MACHINES, "events": EVENTS_LOGGED},
    {"name": "sender-every-picture", "panel": "sender", "demo": demo(),
     "steps": [{"card": 0, "everyPicture": True}]},
    {"name": "sender-channel-id", "panel": "sender", "demo": demo(),
     "steps": [{"card": 0, "click": "demo-channel-id"}, {"card": 0, "start": True}]},
    {"name": "sender-shape-hint", "panel": "sender", "demo": demo("standard"),
     "steps": [{"card": 0, "click": "demo-tone"}]},
    {"name": "sender-shape-embed", "panel": "sender", "demo": demo("standard"),
     "steps": [{"card": 0, "click": "demo-tone"},
               {"card": 0, "select": {"field": "demo-shape", "value": "embed"}}]},
    {"name": "sender-tone-off", "panel": "sender", "demo": demo(),
     "steps": [{"card": 0, "click": "demo-channel-id"}, {"card": 0, "click": "demo-tone"}]},
    {"name": "sender-sync-and-back", "panel": "sender", "demo": demo(),
     "steps": [{"card": 0, "pattern": "sync-test"}, {"card": 0, "pattern": "grid"}]},
    {"name": "sender-live", "panel": "sender", "demo": demo(live=True), "steps": []},
    # P-10: the row's line comes from the node, and a stopped row is one
    # word and keeps what it is set to.
    {"name": "sender-status-from-the-node", "panel": "sender",
     "demo": demo(live=True, receivers=["SDI 1 on Converter_A"]), "steps": []},
    {"name": "sender-stopped-keeps-its-settings", "panel": "sender",
     "demo": demo(stopped=True, settings={
         "pattern": "grid", "pitch": 64, "scroll": 3, "width": 1280, "height": 720,
         "rate": 60, "moving": False, "destination": None,
         "channel": "", "watch": False, "large_packets": False, "tone": True,
         "channel_id": False, "shape": "embed", "antiphase": False}),
     "steps": []},
    {"name": "sender-restarted-apply-keeps-request", "panel": "sender",
     "demo": demo(live=True, request=GRID_720P),
     "steps": [{"card": 0, "type": {"field": "demo-rate", "value": "50"}},
               {"card": 0, "refresh": True}, {"card": 0, "start": True}]},
    # UI-07: Apply is offered exactly when the card differs from what the
    # row is sending — a change of shape alone is one.
    {"name": "sender-live-nothing-to-apply", "panel": "sender",
     "demo": demo(live=True, request=IDENT_STEREO), "steps": []},
    {"name": "sender-apply-on-shape-change", "panel": "sender",
     "demo": demo(live=True, request=IDENT_STEREO),
     "steps": [{"card": 0, "select": {"field": "demo-shape", "value": "embed"}},
               {"card": 0, "refresh": True}, {"card": 0, "start": True}]},
    {"name": "sender-apply-change-undone", "panel": "sender",
     "demo": demo(live=True, request=IDENT_STEREO),
     "steps": [{"card": 0, "select": {"field": "demo-shape", "value": "embed"}},
               {"card": 0, "select": {"field": "demo-shape", "value": "standard"}}]},
    {"name": "sender-not-sending", "panel": "sender",
     "demo": demo(live=True, request=GRID_720P,
                  not_sending="lunalux-pattern is running but nothing has left it for 2 s."),
     "steps": []},
    # LX-14: a pattern whose pacer the kernel refused real-time priority.
    {"name": "sender-ordinary-priority", "panel": "sender",
     "demo": demo(live=True, request=GRID_720P, priority_warning=ORDINARY_PRIORITY),
     "steps": []},
    {"name": "sender-destination-typed", "panel": "sender", "demo": demo_on_base(),
     "steps": [{"card": 0, "type": {"field": "demo-group", "value": "239.44.7.19:20000"}},
               {"card": 0, "refresh": True}, {"card": 0, "start": True}]},
    # N-29 (ADR 0037): linux-box's Pattern 1 group typed on a new row is
    # refused, naming linux-box, beside the box; Use it anyway sends it.
    {"name": "sender-group-in-use", "panel": "sender",
     "demo": {**demo(), "taken": {"group": "239.21.12.1:5021", "by": "linux-box · Pattern 1"}},
     "steps": [{"card": 0, "type": {"field": "demo-group", "value": "239.21.12.1:5021"}},
               {"card": 0, "start": True}, {"card": 0, "anyway": True}]},
    {"name": "sender-destination-follows-row", "panel": "sender",
     "demo": demo_on_base("239.21.155.77:5004"), "steps": []},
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
    {"name": "processes-lunalux-itself", "panel": "processes", "ps": ps_lunalux_itself()},
    {"name": "processes-and-a-stray", "panel": "processes", "ps": ps_with_a_stray()},
    # TOOL-05: LAT-02's before and after, ticked from the list; a run log;
    # and a machine with nothing logged yet.
    {"name": "timing-lat02-before-after", "panel": "timing", "timing": TIMING_LAT02,
     "tick": ["lat-02-20261001-174941-raw-pyrowave/obs.log",
              "lat-02-20261001-175403-raw-pyrowave/obs.log"]},
    {"name": "timing-run-log", "panel": "timing", "timing": TIMING_LAT02,
     "tick": ["logs/multiview/multiview-2026-10-01T21-00-00Z.jsonl"]},
    {"name": "timing-nothing-logged", "panel": "timing",
     "timing": {"root": "/results", "logs": []}},
    # TOOL-08: OBS's run log beside the wall's, by the clock.
    {"name": "timing-obs-beside-wall", "panel": "timing", "timing": TIMING_OBS_AND_WALL,
     "tick": ["logs/obs/obs-2026-10-01T21-00-00Z.jsonl",
              "logs/multiview/multiview-2026-10-01T21-00-03Z.jsonl"],
     "align": "clock"},
    {"name": "utilization-3in-3out", "panel": "utilization", "utilization": utilization()},
    {"name": "utilization-hot", "panel": "utilization",
     "utilization": utilization(rx=9_500_000_000, cpu=0.97, gpu=None)},
    {"name": "utilization-receivers-report", "panel": "utilization",
     "utilization": utilization_reported()},
    {"name": "utilization-measuring", "panel": "utilization",
     "utilization": {"status": 503, "body": {"error": "not measured yet — ask again in a second"}}},
    {"name": "source-stopped", "fixture": fixture_no_signal(), "steps": []},
    # UI-06: the chosen source re-judged on every poll.
    {"name": "source-changes-codec", "fixture": fixture_compressed(),
     "steps": [{"choose": "OBS Program"},
               {"change": {"source": "obs-video", "to": {"media_type": "video/raw"}}}]},
    # UI-06: which essences this page routes.
    {"name": "both-carries-audio", "fixture": fixture_with_audio(),
     "steps": [{"choose": SHORT_NAME}, {"press": {"row": "SDI 1", "button": "Patch"}}]},
    {"name": "video-only", "fixture": fixture_with_audio(),
     "steps": [{"essences": "video"}, {"choose": SHORT_NAME},
               {"press": {"row": "SDI 1", "button": "Patch"}}]},
    {"name": "audio-only", "fixture": fixture_with_audio(), "steps": [{"essences": "audio"}]},
    # UI-06: the layout, each in a window of its own size.
    {"name": "layout-1440", "panel": "layout", "window": [1440, 900],
     "fixture": fixture_tall(), "steps": [{"choose": "Pattern 3"}]},
    {"name": "layout-2560", "panel": "layout", "window": [2560, 1440],
     "fixture": fixture_tall(), "steps": [{"choose": "Pattern 3"}]},
    {"name": "too-few-bpf-devices", "fixture": fixture(), "steps": [],
     "status": {"bpf": {"usable": 4, "provisioned": 4, "warning": BPF_WARNING,
                        "fix": "set_up"}}},
    {"name": "capture-set-up-log-out", "fixture": fixture(), "steps": [],
     "status": {"bpf": {"usable": 0, "provisioned": 33, "warning": BPF_NEEDS_LOGIN,
                        "fix": "log_in_again"}}},
    {"name": "low-receive-buffer", "fixture": fixture(), "steps": [],
     "status": {"receive": {"buffer_ceiling_bytes": 4194304, "wanted_bytes": 8388608,
                            "warning": RECEIVE_WARNING}}},
    # V-06: Viewer is an application; this page opens it and links to it.
    {"name": "viewer-card", "panel": "viewer"},
    # N-12: a route its receiver can no longer decode reads broken, in red,
    # with the reason on hover — and can still be unpatched.
    {"name": "broken-route", "fixture": fixture_broken(), "steps": []},
    # MV-16: a receiver whose stream is smaller than its description says
    # no signal, in red, with why on the row and on hover.
    {"name": "raster-mismatch", "fixture": fixture_raster_mismatch(), "steps": []},
    # N-31: two senders on one group are said, frames or not.
    {"name": "two-senders", "fixture": fixture_two_senders(), "steps": []},
    # ADR 0036, UI-09: no "patch at" — no field, no words, nothing posted.
    {"name": "no-patch-at", "fixture": fixture(),
     "steps": [{"choose": SHORT_NAME}, {"press": {"row": "SDI 1", "button": "Patch"}}]},
    # UI-09: this machine — Sending on and Receiving on, as lists — and no
    # sentence about a device it does not drive.
    {"name": "this-machine", "panel": "this-machine", "status": this_machine_status()},
    {"name": "this-machine-idle", "panel": "this-machine",
     "status": this_machine_status(sending=[], receiving=[])},
    # UI-09: no section opens with prose; its help waits on the heading.
    {"name": "no-intro-prose", "panel": "prose"},
    # UI-09: the owner unrouting a wall — choosing a source, then an
    # Unpatch answered in three lines, moves nothing under the pointer.
    {"name": "buttons-stay-put", "fixture": fixture_unrouting(),
     "steps": [{"snap": "start"}, {"choose": SHORT_NAME}, {"snap": "chosen"},
               {"press": {"row": "SDI 3", "button": "Unpatch"}}, {"snap": "unpatched"}]},
    # N-12: every machine on the network, one row each, and the groups.
    {"name": "machines", "panel": "machines", "machines": machines_doc()},
    # R-51: another machine's bar never scrolls away, and Back is on top.
    {"name": "remote-bar", "panel": "remote-bar"},
    # UI-08: the PTP page — off, locked on each mechanism, after a step of
    # a running clock, and asked for but not running.
    {"name": "ptp-off", "panel": "ptp", "ptp": ptp(enabled=False, running=False)},
    {"name": "ptp-locked-software", "panel": "ptp", "ptp": ptp()},
    {"name": "ptp-locked-hardware", "panel": "ptp", "ptp": ptp(mechanism="hardware")},
    {"name": "ptp-after-a-step", "panel": "ptp", "ptp": ptp(steps=2)},
    # PTP-09: a clock that lost its lock three times this hour, and why.
    {"name": "ptp-lock-lost", "panel": "ptp",
     "ptp": ptp(lock_losses_last_hour=3,
                last_lock_loss={"ago_s": 250.0, "cause": "busy",
                                "why": "This machine was busy: a Sync waited 30.0 ms to be read."})},
    {"name": "ptp-not-running", "panel": "ptp",
     "ptp": ptp(running=False, note="The PTP network en8 is not on this machine.")},
    # N-23: a converter after a power cycle — every sender off, its heading
    # switch empty and clickable (N-21's Turn all on); one sender off among
    # others, its heading switch half; a device that refuses; and a
    # LunaLux row's switch, which only ever reflects its source.
    {"name": "all-senders-off", "fixture": fixture_senders(POWER_CYCLED), "steps": []},
    {"name": "turn-all-on", "fixture": fixture_senders(POWER_CYCLED),
     "steps": [{"pressDevice": True}]},
    {"name": "one-sender-off", "fixture": fixture_senders(ONE_OFF), "steps": []},
    {"name": "turn-one-on", "fixture": fixture_senders(ONE_OFF),
     "steps": [{"pressSource": "SDI 2"}]},
    {"name": "switch-refused", "fixture": fixture_senders(POWER_CYCLED, refusing=("SDI 2",)),
     "steps": [{"pressDevice": True}]},
    # N-27: a sender on with no signal in is amber, not off, and a device
    # with every sender on has a heading that shows on and says so.
    {"name": "on-no-signal-in", "fixture": fixture_senders(ALL_ON, no_input=("SDI 1/Audio",)),
     "steps": []},
    {"name": "all-on", "fixture": fixture_senders(ALL_ON), "steps": []},
    # N-20 (ADR 0035): large packets. A large-packet source is not offered
    # to a converter, with the reason; a tile that advertised 8960 takes it.
    {"name": "large-chosen", "fixture": fixture_large(), "steps": [{"choose": SHORT_NAME}]},
    # The same source, then switched to standard size by its row: the
    # converter's Patch comes back on the next poll.
    {"name": "large-then-standard", "fixture": fixture_large(),
     "steps": [{"choose": SHORT_NAME},
               {"change": {"source": "pattern", "to": {"max_udp": None,
                                                       "large_packets": False}}}]},
    # A route whose receiver reports nothing arriving says to check the switch.
    {"name": "large-nothing-arriving", "fixture": fixture_large(nothing_arriving=True),
     "steps": []},
    # The page reads `kind`: a wall and an OBS output on an engine whose
    # device is not "LunaLux"; a third-party device that is.
    {"name": "source-kinds", "fixture": fixture_kinds(), "steps": []},
    # N-28: a machine is said once, in its heading; away from it a thing
    # is named host first.
    {"name": "host-first", "fixture": fixture_host_first(), "steps": [{"choose": "Pattern 1"}]},
    # The row's checkbox: off by default, posted when ticked, greyed with the
    # reason on a machine at 1500, and a change on a sending row is Apply.
    {"name": "sender-large-packets", "panel": "sender", "demo": demo(),
     "steps": [{"click": "demo-large-packets"}, {"start": True}]},
    {"name": "sender-large-unavailable", "panel": "sender",
     "demo": demo(large_packets_unavailable="This machine's network card is set to 1500.\n"
                                            "Set it to 9000 in the system's network settings."),
     "steps": []},
    {"name": "sender-large-apply", "panel": "sender",
     "demo": demo(live=True, request={"pattern": "bars", "level": 100, "width": 1920,
                                      "height": 1080, "rate": 60, "large_packets": False}),
     "steps": [{"click": "demo-large-packets"}]},
    {"name": "sender-large-running", "panel": "sender",
     "demo": demo(live=True, request={"pattern": "bars", "level": 100, "width": 1920,
                                      "height": 1080, "rate": 60, "large_packets": True},
                  large_packets_unavailable="This machine's network card is set to 1500.\n"
                                            "Set it to 9000 in the system's network settings."),
     "steps": []},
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


def run_chrome(chrome, url, profile, extra, until, timeout=60, size=(1400, 1100),
               budget=60000):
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
               f"--window-size={size[0]},{size[1]}", f"--virtual-time-budget={budget}", *extra, url]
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
        except PermissionError:
            # A Chrome helper in the group this user may not signal (seen
            # with --screenshot on macOS, UI-09): Chrome itself still goes.
            try:
                process.kill()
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

    # V-06: one short line, a green Open Viewer that asks the engine, and a
    # link to Viewer's own page — and no viewer slots left anywhere.
    s = "viewer-card"
    if s in ran:
        r = results[s]
        if r["advice"] != "Viewer windows are made in LunaLux Viewer.":
            fail(s, f"the card says {r['advice']!r}")
        if r["open"]["label"] != "Open Viewer" or r["open"]["disabled"]:
            fail(s, f"Open Viewer is {r['open']}")
        if r["open"]["background"] != tokens["good"]:
            fail(s, f"Open Viewer is {r['open']['background']}, not --good {tokens['good']}")
        if r["opened"] != 1:
            fail(s, f"Open Viewer asked the engine {r['opened']} times, not once")
        if r["link"]["label"] != "Viewer settings" or r["link"]["href"] != "http://127.0.0.1:7900/":
            fail(s, f"the Viewer settings link is {r['link']}")
        if r["slotsOnPage"]:
            fail(s, f"{r['slotsOnPage']} viewer-slot controls are still on the page")

    # N-12 (MV-07): broken, in red, with the reason; Unpatch still offered.
    s = "broken-route"
    if s in ran:
        row = results[s]["rows"].get("SDI 3")
        if not row or "broken · patched to" not in row["text"]:
            fail(s, f"SDI 3 does not read broken: {row and row['text']!r}")
        elif row["stateColour"] != tokens["bad"]:
            fail(s, f"SDI 3's state is {row['stateColour']}, not --bad {tokens['bad']}")
        red(s, "SDI 3", offers(s, "SDI 3", "Unpatch"))
        if "receiving" in results[s]["rows"].get("SDI 3", {}).get("text", "").split("·")[0]:
            fail(s, "SDI 3 still says receiving")

    # MV-16: no signal in red, the reason on the row and on hover, and
    # still unpatchable.
    s = "raster-mismatch"
    if s in ran:
        row = results[s]["rows"].get("SDI 3") or {}
        text = row.get("text", "")
        if "no signal · patched to" not in text:
            fail(s, f"SDI 3 does not read no signal: {text!r}")
        if RASTER_REASON not in text:
            fail(s, f"SDI 3 does not say why: {text!r}")
        if row.get("stateTitle") != RASTER_REASON:
            fail(s, f"SDI 3's hover is {row.get('stateTitle')!r}, not the reason")
        if row.get("stateColour") != tokens["bad"]:
            fail(s, f"SDI 3's state is {row.get('stateColour')}, not --bad {tokens['bad']}")
        red(s, "SDI 3", offers(s, "SDI 3", "Unpatch"))

    s = "two-senders"
    if s in ran:
        row = results[s]["rows"].get("SDI 3") or {}
        text = row.get("text", "")
        if "two senders · patched to" not in text:
            fail(s, f"SDI 3 does not read two senders: {text!r}")
        if TWO_SENDERS_REASON not in text:
            fail(s, f"SDI 3 does not name both: {text!r}")
        if row.get("stateColour") != tokens["bad"]:
            fail(s, f"SDI 3's state is {row.get('stateColour')}, not --bad {tokens['bad']}")

    # ADR 0036, UI-09: "patch at" is gone — no field, no words, and a
    # patch carries no time.
    s = "no-patch-at"
    if s in ran:
        if results[s]["patchAt"]:
            fail(s, "the Connections panel still has a Patch at field or says \"patch at\"")
        sent = results[s]["lastPatch"] or {}
        if not sent:
            fail(s, "nothing was patched, so the check proves nothing")
        if "at_unix_ms" in sent:
            fail(s, f"the patch still carries a time: {sent}")

    # UI-09: "a field for Sending on: and then a list of multicast groups,
    # as well as receiving on … but a sentence is weird".
    for s in ("this-machine", "this-machine-idle"):
        if s not in ran:
            continue
        r = results[s]
        if r["title"] != "This machine":
            fail(s, f"the status bar is titled {r['title']!r}")
        if r["labels"] != ["Sending on", "Receiving on"] or not r["beside"]:
            fail(s, f"the fields are {r['labels']} (label beside its list: {r['beside']})")
        if r["headline"] or r["advice"]:
            fail(s, f"a machine with no device still says {r['headline']!r} / {r['advice']!r}")
        if r["channels"]:
            fail(s, "Device channels is shown on a machine that drives no device")
        if "device" in r["where"]:
            fail(s, f"the header names a device that is not set: {r['where']!r}")
    s = "this-machine"
    if s in ran:
        r = results[s]
        if r["sending"] != [{"group": "239.21.155.1:5004", "name": "Pattern 1"}]:
            fail(s, f"Sending on lists {r['sending']}")
        if r["receiving"] != [{"group": "239.21.99.1:5004", "name": "Viewer · Program"}]:
            fail(s, f"Receiving on lists {r['receiving']}")
    s = "this-machine-idle"
    if s in ran and (results[s]["sendingText"] != "—" or results[s]["receivingText"] != "—"):
        fail(s, f"nothing on air reads {results[s]['sendingText']!r} / {results[s]['receivingText']!r}, "
                "not a dash")

    # UI-09: no section opens with prose. Each heading's explanation is an
    # ⓘ, hidden until asked; the first thing under a heading is never a
    # sentence; and the page's words are the operator's.
    s = "no-intro-prose"
    if s in ran:
        r = results[s]
        expect_help = {
            "machines": ["Machines", "Groups in use", "Site token"],
            "nmos": ["Connections"],
            "viewer": ["Viewer", "Watch a device channel", "Point a receiver at a stream"],
            "sender": ["Test Pattern Sender"],
            "ptp": ["Find grandmasters"],
            "timing": ["Timing"],
            "system": ["Configuration", "Every LunaLux process running on this machine"],
        }
        for page, titles in expect_help.items():
            sections = {x["title"]: x for x in r["pages"].get(page, []) if "title" in x}
            for title in titles:
                x = sections.get(title)
                if not x:
                    fail(s, f"{page}: no section called {title!r} (have {list(sections)})")
                elif not x["help"]:
                    fail(s, f"{page} · {title}: no ⓘ help on the heading")
                elif not (x["hiddenTip"] and x["askedTip"]):
                    fail(s, f"{page} · {title}: the help is not hidden until asked "
                            f"(hidden {x['hiddenTip']}, shown when asked {x['askedTip']})")
        for page, sections in r["pages"].items():
            for x in sections:
                if "badWords" in x:
                    fail(s, f"{page}: the page says {x['badWords']}")
                    continue
                first = x.get("first")
                if first and first["tag"] == "P" and not first["live"] and first["words"] >= 8:
                    fail(s, f"{page} · {x['title']} opens with prose: {first['text']!r}")
        if "System" not in r["nav"] or "Settings" in r["nav"]:
            fail(s, f"the left list is {r['nav']}, not System for processes and configuration")
        if r["statusTitle"] != "This machine":
            fail(s, f"the status bar is titled {r['statusTitle']!r}, not 'This machine'")

    # UI-09: the owner unrouting a wall. Choosing a source and unpatching a
    # row move nothing that was under the pointer.
    s = "buttons-stay-put"
    if s in ran:
        snaps = results[s].get("snaps", {})
        start, chosen, unpatched = snaps.get("start"), snaps.get("chosen"), snaps.get("unpatched")
        if not (start and chosen and unpatched):
            fail(s, f"the steps did not all run: {list(snaps)}")
        else:
            def near(a, b):
                return all(abs(a[k] - b[k]) < 0.5 for k in ("left", "top", "width"))
            for before, after, what in ((start, chosen, "choosing a source"),
                                        (chosen, unpatched, "unpatching SDI 3")):
                if abs(before["bar"]["height"] - after["bar"]["height"]) > 0.5:
                    fail(s, f"{what} changed the bar's height "
                            f"({before['bar']['height']:.0f} → {after['bar']['height']:.0f}px)")
                if abs(before["bay"]["top"] - after["bay"]["top"]) > 0.5:
                    fail(s, f"{what} moved the lists ({before['bay']['top']:.0f} → "
                            f"{after['bay']['top']:.0f}px)")
                for name, row in before["rows"].items():
                    other = after["rows"].get(name)
                    if not other:
                        fail(s, f"{what}: {name} left the list")
                        continue
                    if abs(row["row"]["top"] - other["row"]["top"]) > 0.5 or \
                            abs(row["row"]["height"] - other["row"]["height"]) > 0.5:
                        fail(s, f"{what} moved {name} ({row['row']['top']:.0f}/{row['row']['height']:.0f} → "
                                f"{other['row']['top']:.0f}/{other['row']['height']:.0f}px)")
                    for label, box in row["buttons"].items():
                        if label in other["buttons"] and not near(box, other["buttons"][label]):
                            to = other["buttons"][label]
                            fail(s, f"{what} moved {name}'s {label} "
                                    f"({box['left']:.0f},{box['top']:.0f} → {to['left']:.0f},{to['top']:.0f}px)")
            # The audio row under SDI 3 still offers Unpatch exactly where it was.
            a = chosen["rows"].get("SDI 3/Audio", {}).get("buttons", {}).get("Unpatch")
            b = unpatched["rows"].get("SDI 3/Audio", {}).get("buttons", {}).get("Unpatch")
            if not (a and b and near(a, b)):
                fail(s, f"SDI 3/Audio's Unpatch is not where it was: {a} → {b}")

    # R-51: "the yellow bar gets scrolled off the top of the screen and is
    # useless." Scrolled to the bottom, it is still at the top, says the
    # machine and its address, and Back is a button on top of everything.
    s = "remote-bar"
    if s in ran:
        r = results[s]
        if r["scrolled"] < 1000:
            fail(s, f"the page scrolled only {r['scrolled']}px; the check proves nothing")
        if abs(r["top"]) > 0.5:
            fail(s, f"scrolled to the bottom, the bar is at {r['top']}px, not the top")
        if r["text"] != "Back linux-box · 10.0.0.12":
            fail(s, f"the bar reads {r['text']!r}")
        if r["backTag"] != "BUTTON" or not r["onTop"]:
            fail(s, f"Back is not a button on top: {r}")
        if not r["overCover"]:
            fail(s, "the not-answering cover hides Back")
        if r["navTop"] < r["height"] - 0.5:
            fail(s, f"the left list slides under the bar ({r['navTop']}px < {r['height']}px)")

    # N-12: the Machines page.
    s = "machines"
    if s in ran:
        r = results[s]
        if r["order"] != ["n-prawn", "n-lab", "n-brain"]:
            fail(s, f"rows are {r['order']}, not this machine first then by name")
        lab, brain, me = r["rows"].get("n-lab"), r["rows"].get("n-brain"), r["rows"].get("n-prawn")
        if me and (me["open"] or "this machine" not in me["cells"][0]):
            fail(s, f"this machine's row is {me}")
        # N-28: "it needs a host name and an IP … lunalux is an application
        # not a machine".
        for row, host, ip in ((me, "studio-mac", "10.0.0.10"), (lab, "edit-mac", "10.0.0.11")):
            if row and (host not in row["cells"][0] or ip not in row["cells"][0]
                        or "LunaLux" in row["cells"][0]):
                fail(s, f"a machine's row is not its host name and address: {row['cells'][0]!r}")
        if lab:
            if lab["open"] != "/machines/n-lab/":
                fail(s, f"edit-mac opens {lab['open']}")
            if lab["apps"] != ["/machines/n-lab/apps/7820/"]:
                fail(s, f"edit-mac's wall links to {lab['apps']}")
            if not any(h["text"].startswith("CPU 95%") and h["color"] == tokens["bad"]
                       for h in lab["hot"]):
                fail(s, f"edit-mac's CPU at 95% is not red: {lab['hot']}")
            if not lab["broken"] or lab["broken"][0]["color"] != tokens["bad"] \
                    or "video/raw" not in lab["broken"][0]["title"]:
                fail(s, f"edit-mac's broken tile is {lab['broken']}")
            if "Locked" not in lab["cells"][3]:
                fail(s, f"edit-mac's PTP reads {lab['cells'][3]!r}")
        if not brain or not brain["problem"] or "different site token" not in brain["problem"]["text"]:
            fail(s, f"linux-box's refusal is not said: {brain}")
        elif brain["open"]:
            fail(s, "linux-box is not answering, and still offers Open")
        shared = [g for g in r["groups"] if g["shared"]]
        if len(shared) != 2 or any(g["color"] != tokens["bad"] for g in shared):
            fail(s, f"the shared group is not two red rows: {r['groups']}")
        if not any("not LunaLux" in g["text"] for g in r["groups"]):
            fail(s, "the converter's group is not marked as not LunaLux")
        if r["token"] != "studio-b-7f3a":
            fail(s, f"the token field shows {r['token']!r}")
        # R-51: "Open button is a hyper link. it should be a button"; the
        # wall's name was a link "split across 2 lines".
        if lab:
            if lab["openTag"] != "BUTTON":
                fail(s, f"edit-mac's Open is a {lab['openTag']}, not a button")
            for b in lab["appButtons"]:
                if b["tag"] != "BUTTON" or b["whiteSpace"] != "nowrap" or b["lines"] != 1 \
                        or b["height"] > b["lineHeight"] * 1.5:
                    fail(s, f"edit-mac's app {b['text']!r} is not a one-line button: {b}")
            if not lab["appButtons"]:
                fail(s, "edit-mac's wall has no button")
        # N-25: New token makes one lowercase adjective-animal word you can
        # say: ten presses, ten words of at least eight letters, a-z only.
        made = r.get("newTokens") or []
        if len(made) != 10 or len(set(made)) < 9:
            fail(s, f"ten presses of New token made {made}")
        bad = [t for t in made if not (t.isascii() and t.isalpha() and t.islower() and len(t) >= 8)]
        if bad:
            fail(s, f"New token made {bad}, not one lowercase word of 8+ letters")
        if "One lowercase word" not in r.get("tokenAdvice", ""):
            fail(s, f"the token advice reads {r.get('tokenAdvice')!r}")
        # N-20 (ADR 0035 decision 6): each machine's MTU; a large-packet
        # sender is marked in Groups in use.
        if me and "9000" not in me["cells"][2]:
            fail(s, f"studio-mac's MTU cell reads {me['cells'][2]!r}")
        if lab and "1500" not in lab["cells"][2]:
            fail(s, f"edit-mac's MTU cell reads {lab['cells'][2]!r}")
        large = [g for g in r["groups"] if "large packets" in g["text"]]
        if len(large) != 1 or "Pattern 2" not in large[0]["text"]:
            fail(s, f"the large-packet sender is not marked once: {r['groups']}")
        # LX-16: where the receive work runs, in the Load cell; red when
        # it is on every CPU.
        if me and ("receive CPUs 0-1,8-9" not in me["cells"][4]
                   or any("receive" in h["text"] for h in me["hot"])):
            fail(s, f"studio-mac's Load cell reads {me['cells'][4]!r}, hot {me['hot']}")
        if lab and not any(h["text"] == "receive work on every CPU" and h["color"] == tokens["bad"]
                           for h in lab["hot"]):
            fail(s, f"edit-mac's unpinned receive work is not red: {lab['hot']}")
        # LX-17: the ring beside the CPUs, red when short.
        if me and ("receive CPUs 0-1,8-9 · rings 512" not in me["cells"][4]
                   or not any(h["text"] == "rings 512" and h["color"] == tokens["bad"]
                              for h in me["hot"])):
            fail(s, f"studio-mac's short ring is not red beside its CPUs: "
                    f"{me['cells'][4]!r}, hot {me['hot']}")
        # N-18: which build each attached app is — red when stale.
        tag = lambda row, text: next((t for t in (row or {}).get("tags", [])
                                      if t["text"] == text), None)
        if me:
            plugin = tag(me, "v0.3.1-12-gplugin")
            if not plugin or plugin["color"] == tokens["bad"]:
                fail(s, f"studio-mac's current OBS plugin build is {plugin}, not plain")
            unknown = tag(me, "build unknown")
            if not unknown or unknown["color"] != tokens["bad"]:
                fail(s, f"an OBS too old to say its build is {unknown}, not red")
            if tag(me, "v0.4.0-12-gabc"):
                fail(s, "a wall on this engine's own build repeats the Version column")
        if lab:
            plugin = tag(lab, "v0.3.1-9-gold")
            if not plugin or plugin["color"] != tokens["bad"] \
                    or "v0.4.0-3-gstale" not in plugin["title"]:
                fail(s, f"edit-mac's stale OBS plugin is {plugin}, not red with its library")
            wall = tag(lab, "v0.4.0-3-gstale")
            if not wall or wall["color"] != tokens["bad"]:
                fail(s, f"edit-mac's stale wall is {wall}, not red")

    # UI-08: the PTP page reads at a glance.
    ptp_rows = ["Offset from master", "Worst in 5s", "Frequency correction", "Path delay",
                "Clock steps", "Lock lost, last hour"]
    # N-21: signed with a true minus, never an ASCII hyphen.
    figure = re.compile(r"^(?:[+\u2212\u00b1]?\d+(?:\.\d+)? (?:\u00b5s|ppm)|\d+|not yet)$")
    for s in [n for n in ran if results[n].get("panel") == "ptp"]:
        r = results[s]
        on = s != "ptp-off"
        live = s.startswith("ptp-locked") or s in ("ptp-after-a-step", "ptp-lock-lost")
        # Warnings only for things that are wrong: nothing amber or red on
        # an off or a locked clock, except the count of a running clock
        # being stepped, and of a clock that has lost its lock (PTP-09).
        allowed_amber = (["(one while running)"] if s == "ptp-after-a-step"
                         else ["3"] if s == "ptp-lock-lost" else [])
        if [t for t in r["amber"] if t not in allowed_amber]:
            fail(s, f"amber on the panel: {r['amber']}")
        if s != "ptp-not-running" and r["red"]:
            fail(s, f"red on the panel: {r['red']}")
        # Before PTP is on: one dim line under the switch, and no badge.
        if not on:
            if r["word"]["text"] != "Off":
                fail(s, f"the clock reads {r['word']['text']!r}")
            b = r["before"]
            if not b or b["text"] != "Shows hardware or software timestamps once on.":
                fail(s, f"the pre-enable line is {b}")
            elif b["color"] != tokens["dim"] or not b["underSwitch"]:
                fail(s, f"the pre-enable line is not a dim line under the switch: {b}")
            if r["mechanism"]:
                fail(s, f"PTP off still explains timestamping: {r['mechanism']!r}")
        elif r["before"]:
            fail(s, f"PTP is on and the pre-enable line is still shown: {r['before']}")
        if not live:
            if r["stamps"]:
                fail(s, f"no follower, and a timestamp badge says {r['stamps']['text']!r}")
            if r["facts"] is not None:
                fail(s, "no follower, and the live figures are shown")
            continue
        # The badge: beside the lock word, with the accuracy.
        hardware = s == "ptp-locked-hardware"
        want = "Hardware \u2014 sub-microsecond" if hardware else "Software \u2014 tens of \u00b5s"
        st = r["stamps"]
        if not st or st["text"] != want:
            fail(s, f"the timestamp badge is {st and st['text']!r}, not {want!r}")
        elif not st["besideWord"]:
            fail(s, "the timestamp badge is not beside the lock word")
        elif hardware and st["color"] != tokens["good"]:
            fail(s, f"hardware is {st['color']}, not --good {tokens['good']}")
        elif not hardware and st["color"] in (tokens["warn"], tokens["bad"], tokens["good"]):
            fail(s, f"software is coloured {st['color']}: it is not wrong, and not the better one")
        # Every figure a labelled row, label left and value right.
        rows = r["facts"] or []
        labels_shown = [row["label"] for row in rows]
        want_rows = ptp_rows + (["Card to host clock"] if hardware else [])
        if labels_shown != want_rows:
            fail(s, f"the rows are {labels_shown}, not {want_rows}")
        for row in rows:
            if not (row["leftOfValue"] and row["sameLine"] and row["oneLine"]):
                fail(s, f"{row['label']} is not a label-left, value-right row: {row}")
            value = row["value"]
            if row["label"] == "Clock steps" and s == "ptp-after-a-step":
                if value != "2 (one while running)":
                    fail(s, f"Clock steps reads {value!r}, not '2 (one while running)'")
                if row["amber"] != ["(one while running)"]:
                    fail(s, f"the running step is not amber: {row['amber']}")
            elif row["label"] == "Lock lost, last hour" and s == "ptp-lock-lost":
                if value != "3" or row["amber"] != ["3"]:
                    fail(s, f"three lock losses read {value!r}, amber {row['amber']}")
            elif not figure.match(value):
                fail(s, f"{row['label']} holds {value!r}, not a figure")
        # PTP-09: the last reason, under the readout, only when there is one.
        want_why = ("Last lost 4 minutes ago. This machine was busy: a Sync waited "
                    "30.0 ms to be read.") if s == "ptp-lock-lost" else None
        if r.get("lossWhy") != want_why:
            fail(s, f"the last lock loss reads {r.get('lossWhy')!r}, not {want_why!r}")
        if hardware and "Hardware timestamps" not in r["mechanism"]:
            fail(s, f"the hardware explanation is missing: {r['mechanism']!r}")
        if not hardware and "Software timestamps" not in r["mechanism"]:
            fail(s, f"the software explanation is missing: {r['mechanism']!r}")
    s = "ptp-not-running"
    if s in ran and (results[s]["word"]["text"] != "Not running"
                     or results[s]["word"]["color"] != tokens["bad"]):
        fail(s, f"a clock asked for and not running reads {results[s]['word']}")

    # UI-04: tone is a checkbox on every pattern.
    s = "sender-every-picture"
    if s in ran:
        pictures = results[s]["pictures"]
        missing = [p for p in PICTURES if p not in pictures]
        if missing:
            fail(s, f"not in the pattern list: {missing}")
        for picture, c in pictures.items():
            if not c["block"] or c["blocks"] != 1:
                fail(s, f"{picture} does not show exactly one audio block ({c['blocks']})")
            if picture == "sync-test":
                if not (c["tone"]["checked"] and c["tone"]["disabled"]):
                    fail(s, f"the sync test's Tone is not ticked and locked: {c['tone']}")
                if not c["ident"]["disabled"] or c["ident"]["checked"]:
                    fail(s, "Channel ID is offered under the sync test's beeps")
                if not c["options"]:
                    fail(s, "the sync test hides the shape of its beeps")
            else:
                if c["tone"]["disabled"] or c["ident"]["disabled"]:
                    fail(s, f"{picture}'s audio checkboxes are disabled")
                if c["tone"]["checked"]:
                    fail(s, f"{picture} starts with tone on; tone defaults off")
                if c["options"]:
                    fail(s, f"{picture}'s audio options are open with tone off")
        if "solid" in pictures and not pictures["solid"]["picker"]:
            fail(s, "Solid has no colour picker")

    s = "sender-channel-id"
    if s in ran:
        c = results[s]["cards"][0]
        if not c["tone"]["checked"]:
            fail(s, "ticking Channel ID did not tick Tone")
        if not c["options"]:
            fail(s, "Channel ID is on and the shape is folded away")
        if c["advanced"]:
            fail(s, "antiphase is offered beside Channel ID, where it means nothing")
        if "number" not in c["note"]:
            fail(s, f"Channel ID does not say the number shows on the picture: {c['note']!r}")
        if c["shape"] != "embed":
            fail(s, f"a machine with a converter starts tone in {c['shape']!r}, not embed")
        posted = results[s]["started"] or {}
        for field, want in (("tone", True), ("channel_id", True), ("shape", "embed")):
            if posted.get(field) != want:
                fail(s, f"Start posted {field}={posted.get(field)!r}, not {want!r}")

    s = "sender-shape-hint"
    if s in ran:
        c = results[s]["cards"][0]
        if c["shape"] != "standard":
            fail(s, f"with no converter, tone starts in {c['shape']!r}, not standard")
        if "most software" not in c["hint"]:
            fail(s, f"the standard shape's hint says {c['hint']!r}")
        if not c["advanced"]:
            fail(s, "antiphase (advanced) is not offered for a plain tone")
    s = "sender-shape-embed"
    if s in ran:
        c = results[s]["cards"][0]
        if "converter" not in c["hint"] or "silence" not in c["hint"]:
            fail(s, f"the embed shape's hint says {c['hint']!r}")
    s = "sender-tone-off"
    if s in ran:
        c = results[s]["cards"][0]
        if c["tone"]["checked"] or c["ident"]["checked"]:
            fail(s, "unticking Tone left Channel ID (or Tone) ticked")
        if c["options"]:
            fail(s, "tone is off and its options are still open")
    s = "sender-sync-and-back"
    if s in ran:
        c = results[s]["cards"][0]
        if c["tone"]["checked"] or c["tone"]["disabled"]:
            fail(s, f"leaving the sync test left Tone forced: {c['tone']}")
    s = "sender-live"
    if s in ran:
        c = results[s]["cards"][0]
        if c["start"] != "Apply":
            fail(s, f"a sending row offers {c['start']!r}, not Apply")
        if "PTP · grandmaster" not in c["where"]:
            fail(s, f"a sending row does not say its clock: {c['where']!r}")
    s = "sender-live"
    if s in ran and results[s]["cards"][0]["message"]["text"] != "Sending":
        fail(s, f"a row nobody receives says {results[s]['cards'][0]['message']['text']!r}")
    s = "sender-status-from-the-node"
    if s in ran:
        text = results[s]["cards"][0]["message"]["text"]
        if text != "Sending to SDI 1 on Converter_A":
            fail(s, f"a row patched over NMOS says {text!r}")
    s = "sender-stopped-keeps-its-settings"
    if s in ran:
        c = results[s]["cards"][0]
        if c["message"]["text"] != "Stopped":
            fail(s, f"a stopped row says {c['message']['text']!r}, not one word")
        if c["pattern"] != "grid" or not c["tone"]["checked"] or c["shape"] != "embed":
            fail(s, f"a stopped row shows {c['pattern']!r} (tone {c['tone']}, "
                    f"{c['shape']!r}), not the grid with SDI-embed tone it is set to")
        if c["start"] != "Start":
            fail(s, f"a stopped row offers {c['start']!r}")
    s = "sender-live-nothing-to-apply"
    if s in ran:
        c = results[s]["cards"][0]
        if c["start"] != "Apply" or not c["startDisabled"]:
            fail(s, f"a row sending what the card says offers {c['start']!r} "
                    f"(disabled={c['startDisabled']}), not a disabled Apply")
        if c["shape"] != "standard" or not c["ident"]["checked"]:
            fail(s, f"the card does not show the running stereo Channel ID: {c['shape']!r}")
    s = "sender-apply-on-shape-change"
    if s in ran:
        c = results[s]["cards"][0]
        if c["start"] != "Apply" or c["startDisabled"]:
            fail(s, f"a shape change does not offer Apply ({c['start']!r}, "
                    f"disabled={c['startDisabled']})")
        posted = results[s]["started"] or {}
        for field, want in (("shape", "embed"), ("channel_id", True), ("tone", True),
                            ("width", 1280), ("pattern", "grid")):
            if posted.get(field) != want:
                fail(s, f"Apply posted {field}={posted.get(field)!r}, not {want!r}")
    s = "sender-apply-change-undone"
    if s in ran:
        c = results[s]["cards"][0]
        if not c["startDisabled"]:
            fail(s, "a change taken back still offers Apply")
    # N-15: Apply on a row this page did not start changes only what the
    # operator changed — the bench day sent 1080p bars instead of the grid.
    s = "sender-restarted-apply-keeps-request"
    if s in ran:
        posted = results[s]["started"] or {}
        kept = {k: posted.get(k) for k in ("pattern", "width", "height", "pitch", "scroll")}
        if kept != {"pattern": "grid", "width": 1280, "height": 720, "pitch": 64, "scroll": 3}:
            fail(s, f"Apply posted {kept}, not the running row's 720p grid")
        if posted.get("rate") != 50:
            fail(s, f"the operator's own change was lost: rate={posted.get('rate')!r}")
    s = "sender-not-sending"
    if s in ran:
        c = results[s]["cards"][0]
        if not c["message"]["text"].startswith("Not sending"):
            fail(s, f"a row with nothing leaving it says {c['message']['text']!r}")
        if c["message"]["color"] != tokens["bad"]:
            fail(s, f"'not sending' is {c['message']['color']}, not red")
        if not c["where"].startswith("Not sending on"):
            fail(s, f"the row's line says {c['where']!r}")
    # LX-14: one amber line, the server's words, under the headline.
    s = "sender-ordinary-priority"
    if s in ran:
        p = results[s]["cards"][0]["priority"]
        if not p["shown"] or not p["text"].startswith("Sending at ordinary priority."):
            fail(s, f"the row does not say its pacer runs at ordinary priority: {p}")
        if p["color"] != tokens["warn"]:
            fail(s, f"the priority line is {p['color']}, not amber {tokens['warn']}")
    s = "sender-live"
    if s in ran and results[s]["cards"][0]["priority"]["shown"]:
        fail(s, "a row with real-time priority shows the priority line")
    # UI-05: the multicast group is mine to choose.
    s = "sender-destination-typed"
    if s in ran:
        d = results[s]["cards"][0]["destination"]
        if d["type"] != "text":
            fail(s, f"the destination is a {d['type']!r}, not a box anything can be typed in")
        if d["offers"][:2] != ["239.21.155.1:5004", "239.21.155.2:5004"]:
            fail(s, f"the list does not offer the pool's free groups: {d['offers']}")
        if d["value"] != "239.44.7.19:20000":
            fail(s, f"a refresh replaced what was typed with {d['value']!r}")
        posted = results[s]["started"] or {}
        if posted.get("destination") != "239.44.7.19:20000":
            fail(s, f"Start posted destination={posted.get('destination')!r}")
    s = "sender-group-in-use"
    if s in ran:
        before = results[s]["pictures"].get("refusedBefore") or {}
        refused = before.get("refused") or {}
        if not refused.get("shown") or "linux-box · Pattern 1" not in refused.get("text", ""):
            fail(s, f"the refusal does not name who has the group: {refused}")
        if not before.get("anyway"):
            fail(s, "no Use it anyway beside the refusal")
        posted = results[s]["started"] or {}
        if posted.get("use_anyway") is not True or posted.get("destination") != "239.21.12.1:5021":
            fail(s, f"Use it anyway posted {posted}")
        after = results[s]["cards"][0]
        if after["refused"]["shown"] or after["anyway"]:
            fail(s, "the refusal stays after the group was used anyway")
    s = "sender-destination-follows-row"
    if s in ran:
        d = results[s]["cards"][0]["destination"]
        if d["value"] != "239.21.155.77:5004":
            fail(s, f"an idle row shows {d['value']!r}, not the group it advertises")
    if "sender-shape-hint" in ran and "clock: PTP" not in results["sender-shape-hint"]["cards"][0]["where"]:
        fail("sender-shape-hint", "an idle row does not say which clock it will declare")

    # R-40: too few BPF devices is one amber line, on this Mac's row, and
    # only when /api/v1/status says so.
    s = "too-few-bpf-devices"
    if s in ran:
        warnings = results[s].get("warnings", [])
        if [w["text"] for w in warnings] != [BPF_WARNING]:
            fail(s, f"expected the one BPF line, got {[w['text'] for w in warnings]}")
        elif not warnings[0]["self"]:
            fail(s, "the BPF line is not on this Mac's destinations row")
        elif warnings[0]["color"] != tokens["warn"]:
            fail(s, f"the BPF line is {warnings[0]['color']}, not --warn {tokens['warn']}")
        # R-46: the operator's fix is a button, never a terminal command.
        elif [(b["label"], b["disabled"]) for b in warnings[0].get("setup", [])] != [
                ("Set up capture\u2026", False)]:
            fail(s, f"expected one enabled 'Set up capture…' button, got {warnings[0].get('setup')}")
    # R-46: set up but not yet in this login's groups — say so, and offer
    # no button (the password again would change nothing).
    s = "capture-set-up-log-out"
    if s in ran:
        warnings = results[s].get("warnings", [])
        if [w["text"] for w in warnings] != [BPF_NEEDS_LOGIN]:
            fail(s, f"expected the log-out line, got {[w['text'] for w in warnings]}")
        elif warnings[0].get("setup"):
            fail(s, "a 'Set up capture…' button where only logging out helps")
    # LX-13: a low receive-buffer ceiling is one amber line on this
    # machine's destinations row, with nothing to click: installing sets it.
    s = "low-receive-buffer"
    if s in ran:
        warnings = results[s].get("warnings", [])
        if [w["text"] for w in warnings] != [RECEIVE_WARNING]:
            fail(s, f"expected the one receive-buffer line, got {[w['text'] for w in warnings]}")
        elif not warnings[0]["self"]:
            fail(s, "the receive-buffer line is not on this machine's destinations row")
        elif warnings[0]["color"] != tokens["warn"]:
            fail(s, f"the receive-buffer line is {warnings[0]['color']}, not --warn")
        elif warnings[0].get("setup"):
            fail(s, "a 'Set up capture…' button on a line that has no setup to run")
    for name in ("too-few-bpf-devices", "capture-set-up-log-out", "low-receive-buffer"):
        if name in ran and any("sudo" in w["text"] for w in results[name].get("warnings", [])):
            fail(name, "a capture warning tells the operator to run a terminal command")
    if "nothing-chosen" in ran and results["nothing-chosen"].get("warnings"):
        fail("nothing-chosen", "a BPF line with nothing in /api/v1/status to say")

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

    # TOOL-05: LAT-02's runs, before and after, read where the frames went
    # by stage: the six stages it named, each run's last budget, the cut
    # stages (2 and 5) falling to nothing, and a chart that saves as PNG.
    s = "timing-lat02-before-after"
    if s in ran:
        r = results[s]
        table = r.get("table") or []
        if not table:
            fail(s, "no budget table was drawn")
        else:
            head = table[0]
            # TOOL-09: by what each run says it was — what they share in the
            # title once, each row by what differs — not by its file name.
            if head[1:] != ["1 Oct 17:49", "after · 1 Oct 17:54"]:
                fail(s, f"the runs are labelled {head[1:]!r}, not by what tells them apart")
            want = {"1 first packet → in OBS": ["1.91", "1.88"],
                    "2 in OBS → on the canvas": ["1.88", "0.00"],
                    "3 canvas → output": ["1.67", "1.56"],
                    "4 output → sender": ["0.08", "0.04"],
                    "5 sender's queue": ["3.28", "0.02"],
                    "6 taken → slot": ["1.00", "0.89"],
                    "Total": ["9.83", "4.39"]}
            got = {row[0]: row[1:] for row in table[1:]}
            for stage, values in want.items():
                if got.get(stage) != values:
                    fail(s, f"{stage!r} reads {got.get(stage)!r}, not {values!r} "
                            "(the mid-run 3.08 is not the run's budget)")
        if r["charts"] != ["timing-budget"]:
            fail(s, f"charts drawn: {r['charts']!r}, not the one budget chart")
        budget = {d["chart"]: d for d in r["drawn"]}.get("budget") or {}
        if budget.get("title") != ("How long each frame waited through OBS, by stage — "
                                   "PyroWave in, raw out through OBS"):
            fail(s, f"the budget's title is {budget.get('title')!r}: not the question it answers")
        if budget.get("axis") != "frames of delay per stage (1 frame = 16.67 ms)":
            fail(s, f"the budget's axis reads {budget.get('axis')!r}")
        if "One bar per run" not in (budget.get("how") or ""):
            fail(s, "the budget has no 'how to read this'")
        for canvas in r["canvases"]:
            if not canvas["png"].startswith("data:image/png;base64"):
                fail(s, f"{canvas['id']} does not export as PNG: {canvas['png']!r}")
            if canvas["colours"] < 8:
                fail(s, f"{canvas['id']} drew {canvas['colours']} colours: is it blank?")
        if r["saves"] != ["Save PNG"]:
            fail(s, f"the chart's export button reads {r['saves']!r}")
        if r["empty"]:
            fail(s, "'Nothing loaded yet' still shows with two runs loaded")

    # A run log: SDI 1's `stages` as written, SDI 2's receive worked out
    # from the latency meter, late packets and loss per second, drift in
    # ppm, on four charts that share one time axis.
    s = "timing-run-log"
    if s in ran:
        r = results[s]
        series = {(x["chart"], x["name"]): x for x in r["series"]}
        def last(chart, name):
            return series.get((chart, name), {}).get("last")
        if last("stage", "SDI 1 · receive") != 19.0:
            fail(s, f"SDI 1's receive stage ends at {last('stage', 'SDI 1 · receive')!r}, not 19 ms")
        if last("stage", "SDI 1 · upload") != 0.6:
            fail(s, "SDI 1's upload stage is not drawn from its stages record")
        if last("stage", "SDI 2 · receive") != 20.0:
            fail(s, f"SDI 2's receive time from its latency meter is "
                    f"{last('stage', 'SDI 2 · receive')!r}, not 20 ms")
        if last("late", "Pattern 1") != 120.0:
            fail(s, f"late packets read {last('late', 'Pattern 1')!r}/s, not 120/s")
        if last("lost", "SDI 2") != 100.0:
            fail(s, f"packets lost read {last('lost', 'SDI 2')!r}/s, not 100/s")
        if last("drift", "SDI 2") != -20.0:
            fail(s, f"drift reads {last('drift', 'SDI 2')!r} ppm, not -20")
        if last("stage", "GPU · tiles") != 1.25 or last("stage", "GPU · compose") != 1.75:
            fail(s, "the wall's GPU passes are not drawn as stages")
        clocks = [x["name"] for x in r["series"] if "uptime" in x["name"] or "total" in x["name"]]
        if clocks:
            fail(s, f"a record's clock or total is drawn as a stage: {clocks!r}")
        if abs((last("stage", "Pattern 1 · send") or 0) - 0.3) > 1e-9:
            fail(s, f"the sender's time per frame is {last('stage', 'Pattern 1 · send')!r} ms, not 0.3")
        want = ["timing-stage", "timing-late", "timing-lost", "timing-drift"]
        if r["charts"] != want:
            fail(s, f"charts drawn: {r['charts']!r}, not {want!r}")
        # TOOL-09: each chart a question, its axes in words, its stages in
        # words, and how to read it on hover.
        drawn = {d["chart"]: d for d in r["drawn"]}
        for key, title, axis in [
                ("stage", "How long each frame spent in each stage", "milliseconds per frame"),
                ("late", "How many packets left late, each second", "late packets per second"),
                ("lost", "How many packets were lost, each second", "lost packets per second"),
                ("drift", "How far each stream's clock runs from this machine's",
                 "parts per million (ppm)")]:
            d = drawn.get(key, {})
            if d.get("title") != title or d.get("axis") != axis or not d.get("how"):
                fail(s, f"the {key} chart reads {d.get('title')!r} / {d.get('axis')!r}")
            if d.get("time") != "seconds from each log's start":
                fail(s, f"the {key} chart's time axis reads {d.get('time')!r}")
        legend = [l["name"] for l in drawn.get("stage", {}).get("lines", [])]
        for words in ["SDI 1: first packet → whole frame", "SDI 1: copy to the GPU",
                      "GPU: drawing the tiles", "Pattern 1: sending"]:
            if words not in legend:
                fail(s, f"no {words!r} in the stage legend: {legend!r}")
        widths = {c["width"] for c in r["canvases"]}
        if len(widths) != 1:
            fail(s, f"the line charts are different widths ({widths}): their time axes do not line up")
        for canvas in r["canvases"]:
            if canvas["colours"] < 6:
                fail(s, f"{canvas['id']} drew {canvas['colours']} colours: is it blank?")

    # TOOL-08: OBS's stages and the wall's on one chart and one time axis.
    # By the clock, the wall's lines start three seconds after OBS's, as
    # its log did; OBS's every stage is drawn, the compressed tile's
    # receive is there beside the raw one's, and each line says its log.
    s = "timing-obs-beside-wall"
    if s in ran:
        r = results[s]
        series = {(x["chart"], x["name"]): x for x in r["series"]}
        for name, value in [("Latency · receive", 31.5), ("LunaLux Output · canvas", 0.0),
                            ("LunaLux Output · output", 27.0),
                            ("LunaLux Output · handover", 0.7),
                            ("LunaLux Output · queue", 0.3), ("LunaLux Output · slot", 14.8),
                            ("LunaLux Output · encode", 5.1), ("coded · receive", 29.0),
                            ("raw · receive", 16.5), ("coded · decode", 6.5)]:
            got = series.get(("stage", name), {}).get("last")
            if got is None or abs(got - value) > 1e-9:
                fail(s, f"{name} ends at {got!r}, not {value}")
        if r["charts"] != ["timing-stage"]:
            fail(s, f"charts drawn: {r['charts']!r}, not one stage chart for both logs")
        drawn = {d["chart"]: d for d in r["drawn"]}
        stage = drawn.get("stage")
        if not stage:
            fail(s, "no stage chart was drawn")
        else:
            lines = {l["name"]: l for l in stage["lines"]}
            obs = [l for n, l in lines.items() if n.startswith("OBS · ")]
            wall = [l for n, l in lines.items() if n.startswith("Wall · ")]
            if "Wall · coded: decoding" not in lines or "OBS · LunaLux Output: in the sender's queue" not in lines:
                fail(s, f"the legend does not say its stages in words: {sorted(lines)!r}")
            if stage.get("time") != "seconds, by the clock, from the first log's start":
                fail(s, f"by the clock, the time axis reads {stage.get('time')!r}")
            if len(obs) != 7 or len(wall) != 8:
                fail(s, f"{len(obs)} OBS and {len(wall)} wall lines on the chart, not 7 and 8: "
                        f"{sorted(lines)!r}")
            if obs and wall:
                obs_from = min(l["from"] for l in obs)
                wall_from = min(l["from"] for l in wall)
                if abs((wall_from - obs_from) - 3.0) > 1e-6:
                    fail(s, f"by the clock the wall starts {wall_from - obs_from:.3f} s after OBS, "
                            f"not 3 s: they are not on one time axis")
                if stage["t0"] > obs_from or stage["t1"] < max(l["to"] for l in wall):
                    fail(s, f"the axis {stage['t0']}–{stage['t1']} s does not hold both logs")
        for canvas in r["canvases"]:
            if canvas["colours"] < 6:
                fail(s, f"{canvas['id']} drew {canvas['colours']} colours: is it blank?")

    # TOOL-09: every machine's events on one table, newest first, each by
    # its host; the dropout red, with its length and cause; each filter
    # leaves what it says; an older engine is named, not an error.
    s = "events-a-dropout-and-its-cause"
    if s in ran:
        r = results[s]
        if r["head"] != ["Time", "Machine", "What", "Stream", "Cause"]:
            fail(s, f"the columns are {r['head']!r}")
        whats = [row["cells"][2].split(" ")[0] for row in r["all"]["rows"]]
        if whats != ["Dropout", "Sender", "Sender", "Route"]:
            fail(s, f"not newest first across machines: {whats!r}")
        rows = r["all"]["rows"]
        if rows:
            dropout = rows[0]["cells"]
            if dropout[1] != "edit-mac (10.0.0.11)" or dropout[3] != "edit-mac · Wall 1 · SDI 1":
                fail(s, f"the dropout is not edit-mac's wall: {dropout!r}")
            if "Black for 1.0 s (about 60 frames)." not in dropout[2]:
                fail(s, f"the dropout does not say how long: {dropout[2]!r}")
            if not dropout[4].startswith("No frames arrived"):
                fail(s, f"the dropout's cause reads {dropout[4]!r}")
            if rows[0]["whatColour"] != tokens["bad"]:
                fail(s, f"a dropout is {rows[0]['whatColour']}, not red")
            if rows[1]["whatColour"] == tokens["bad"] or rows[1]["tone"]:
                fail(s, "a sender starting is coloured as a problem")
        if [row["cells"][2].split(" ")[0] for row in r["problems"]["rows"]] != ["Dropout"]:
            fail(s, f"Problems shows {r['problems']['rows']!r}")
        if len(r["routes"]["rows"]) != 3:
            fail(s, f"Routes and senders shows {len(r['routes']['rows'])} lines, not 3")
        if {row["cells"][1] for row in r["lab"]["rows"]} != {"edit-mac (10.0.0.11)"}:
            fail(s, "the machine filter lets other machines through")
        if len(r["wall"]["rows"]) != 2:
            fail(s, f"the stream filter 'wall 1' shows {len(r['wall']['rows'])} lines, not 2")
        if r["none"]["rows"] or r["none"]["empty"] != "Nothing matches.":
            fail(s, f"a filter matching nothing reads {r['none']['empty']!r}")
        if not any(m.startswith("old-mac") and "older LunaLux" in m for m in r["machines"]):
            fail(s, f"an engine with no events is not named as such: {r['machines']!r}")
        if "how long" not in r["hover"]:
            fail(s, f"the heading's hover does not say what a dropout is: {r['hover']!r}")

    s = "timing-nothing-logged"
    if s in ran:
        r = results[s]
        if r["rows"]:
            fail(s, f"logs listed on a machine with none: {r['rows']!r}")
        if "Turn logging on in System" not in r["root"]:
            fail(s, f"nothing says how to get a log: {r['root']!r}")
        if not r["empty"]:
            fail(s, "'Nothing loaded yet' is not shown")

    # TOOL-06: 3 in + 3 out on 10 Gb/s is 30 % each way, drawn in the
    # accent colour, with the link named; Wi-Fi has no speed and says so.
    s = "utilization-3in-3out"
    if s in ran:
        r = results[s]
        en5 = r["nics"].get("en5")
        if not en5:
            fail(s, "en5 has no row")
        else:
            if "10 Gb/s" not in en5["link"]:
                fail(s, f"en5's link reads {en5['link']!r}, not 10 Gb/s")
            for way in ("in", "out"):
                cell = en5[way]
                if "3.00 Gb/s" not in cell["text"] or "30%" not in cell["text"]:
                    fail(s, f"en5 {way} reads {cell['text']!r}, not 3.00 Gb/s at 30%")
                if cell["hot"] or cell["bar"] == tokens["bad"]:
                    fail(s, f"en5 {way} is red at 30%")
                if cell["bar"] != tokens["accent"]:
                    fail(s, f"en5 {way}'s bar is {cell['bar']}, not --accent")
            if list(r["nics"])[0] != "en5":
                fail(s, "the media interface is not the top row")
        en0 = r["nics"].get("en0", {})
        if "unknown" not in en0.get("link", ""):
            fail(s, f"en0 has no link speed and reads {en0.get('link')!r}, not unknown")
        if "%" in en0.get("in", {}).get("text", "%"):
            fail(s, "en0 shows a percentage of a link speed nobody knows")
        if r["indicator"] is not None:
            fail(s, f"the header chip is up at 30%: {r['indicator']!r}")
        sender = next((t for t in r["sessions"] if "Bars" in t), "")
        receiver = next((t for t in r["sessions"] if "Slot 1" in t), "")
        if "3.00 Gb/s" not in sender or "≈" in sender:
            fail(s, f"the sender row is not a measured 3.00 Gb/s: {sender!r}")
        if "≈ 2.62 Gb/s" not in receiver:
            fail(s, f"the receiver row is not marked ≈: {receiver!r}")
        if not r["estimated"]:
            fail(s, "the note explaining ≈ is not shown")
        if "Something else" not in r["other"] or "383 Mb/s in" not in r["other"]:
            fail(s, f"the traffic LunaLux does not account for is not named: {r['other']!r}")
        if not r["facts"] or "37%" not in r["facts"]["cpu"]["text"]:
            fail(s, f"CPU does not read 37%: {r['facts']}")
        elif "18%" not in r["facts"]["gpu"]["text"] or "MHz" in r["facts"]["gpu"]["text"]:
            fail(s, f"a Mac GPU reads {r['facts']['gpu']['text']!r}, not 18% with no clock")
        if not any("obs" in t for t in r["processes"]):
            fail(s, "the busiest non-LunaLux process (OBS) is not named")

    # Past the line: that direction, the interface name and the CPU go
    # red, the quiet direction does not, and the chip names both.
    s = "utilization-hot"
    if s in ran:
        r = results[s]
        en5 = r["nics"].get("en5", {})
        if not en5.get("in", {}).get("hot") or en5["in"]["color"] != tokens["bad"] \
                or en5["in"]["bar"] != tokens["bad"]:
            fail(s, f"en5 in at 95% is not red: {en5.get('in')}")
        if en5.get("out", {}).get("hot") or en5.get("out", {}).get("bar") == tokens["bad"]:
            fail(s, "en5 out at 30% went red with the other direction")
        if en5.get("nameColor") != tokens["bad"]:
            fail(s, "en5's name is not red while it is past the line")
        if not r["facts"] or r["facts"]["cpu"]["color"] != tokens["bad"]:
            fail(s, "CPU at 97% is not red")
        elif "unknown" not in r["facts"]["gpu"]["text"]:
            fail(s, f"a machine with no GPU counters reads {r['facts']['gpu']['text']!r}")
        chip = r["indicator"] or ""
        if "CPU 97%" not in chip or "en5 in 95%" not in chip:
            fail(s, f"the header chip does not name what is past the line: {chip!r}")

    # N-13: a receiver that reports is measured (no ≈) and says what it is
    # getting in one cell; one getting nothing says no signal in red; only
    # the Watch row is still estimated, and the note says so.
    s = "utilization-receivers-report"
    if s in ran:
        r = results[s]
        state = {row["label"]: row for row in r["sessionStates"]}
        viewer = next((t for t in r["sessions"] if "Program" in t), "")
        if "≈" in viewer or "2.62 Gb/s" not in viewer:
            fail(s, f"the reporting viewer is not a measured rate: {viewer!r}")
        program = state.get("studio-mac.viewer.Program", {})
        if program.get("text") != "60 fps · 3 lost":
            fail(s, f"the viewer's state reads {program.get('text')!r}, not '60 fps · 3 lost'")
        if program.get("color") == tokens["bad"]:
            fail(s, "a receiver getting frames is red")
        obs = state.get("OBS Camera 4", {})
        if obs.get("text") != "no signal" or obs.get("color") != tokens["bad"]:
            fail(s, f"the OBS source getting nothing is not a red 'no signal': {obs}")
        watch = next((t for t in r["sessions"] if "Watch" in t), "")
        if "≈" not in watch:
            fail(s, f"the Watch row lost its ≈: {watch!r}")
        if not r["estimated"]:
            fail(s, "the ≈ note is gone while a Watch row is still estimated")

    # N-19: LunaLux's own two processes are said once to be LunaLux, and
    # neither row is red.
    s = "processes-lunalux-itself"
    if s in ran:
        r = results[s]
        said = r["itself"] or ""
        if "LunaLux itself is two of these" not in said \
                or "lunalux-bench-ap" not in said or "lunalux-settings" not in said:
            fail(s, f"the panel does not say LunaLux is these two: {said!r}")
        if r["chip"] is not None:
            fail(s, f"the header chip counts LunaLux itself as running: {r['chip']!r}")
        if len(r["rows"]) != 2:
            fail(s, f"expected the two rows, got {len(r['rows'])}")
        for row in r["rows"]:
            if row["color"] == tokens["bad"]:
                fail(s, f"a row of LunaLux itself is red: {row['text']!r}")

    s = "processes-and-a-stray"
    if s in ran:
        r = results[s]
        if r["chip"] != "1 process running":
            fail(s, f"the chip should count the one stray: {r['chip']!r}")
        if r["rows"][-1]["color"] != tokens["bad"]:
            fail(s, "the unwatched pattern is not red")

    s = "utilization-measuring"
    if s in ran:
        r = results[s]
        if not r["waiting"] or "not measured yet" not in r["waiting"]:
            fail(s, f"before a measurement the page does not say so: {r['waiting']!r}")
        if r["facts"] is not None:
            fail(s, "figures are drawn before anything was measured")
        if r["indicator"] is not None:
            fail(s, "the header chip is up with nothing measured")

    for name in ran:
        if results[name].get("panel") == "utilization" and results[name]["overflows"]:
            fail(name, "the network table is wider than its panel")
    # N-23: what a source row's switch says and does, by name, and the
    # device heading's own switch beside it.
    def source_row(scenario, name):
        row = results[scenario].get("sourceRows", {}).get(name)
        if row is None:
            fail(scenario, f"source {name} is not on the page")
        return row or {"switch": None, "sub": "", "heightEm": 0}

    def switch_of(scenario, name):
        sw = source_row(scenario, name).get("switch")
        if sw is None:
            fail(scenario, f"{name} has no switch")
            return {"on": False, "noInput": False, "mixed": False, "disabled": True, "title": ""}
        return sw

    def expect_switch(scenario, name, *, on=False, no_input=False, clickable,
                       colour=None, title_has=None):
        sw = switch_of(scenario, name)
        if sw["on"] != on or sw["noInput"] != no_input:
            fail(scenario, f"{name}'s switch is {sw}, expected on={on} no_input={no_input}")
        if sw["disabled"] == clickable:
            fail(scenario, f"{name}'s switch disabled={sw['disabled']}, "
                            f"expected clickable={clickable}")
        if colour and sw["background"] != tokens[colour]:
            fail(scenario, f"{name}'s switch is {sw['background']}, not --{colour}")
        if title_has and title_has not in sw["title"]:
            fail(scenario, f"{name}'s switch hover is {sw['title']!r}, missing {title_has!r}")

    def device_switch(scenario):
        lines = results[scenario].get("deviceLines", [])
        if len(lines) != 1:
            fail(scenario, f"the device line is {lines}, not shown once")
            return None
        return lines[0]["switch"]

    def expect_device_switch(scenario, *, on=False, mixed=False, clickable, title_has=None):
        sw = device_switch(scenario)
        if sw is None:
            return
        if sw["on"] != on or sw["mixed"] != mixed:
            fail(scenario, f"the device switch is {sw}, expected on={on} mixed={mixed}")
        if sw["disabled"] == clickable:
            fail(scenario, f"the device switch disabled={sw['disabled']}, "
                            f"expected clickable={clickable}")
        if title_has and title_has not in sw["title"]:
            fail(scenario, f"the device switch hover is {sw['title']!r}, missing {title_has!r}")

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
        # N-23: sending/off left the row for the switch's hover — this
        # machine's own pattern is a LunaLux sender (on, not clickable),
        # and so is Mac B's Programme (off, not clickable).
        expect_switch(s, SHORT_NAME, on=True, clickable=False,
                      title_has="Sending.\nStop it in Test Pattern Sender.")
        expect_switch(s, "Programme", on=False, clickable=False,
                      title_has="Off.\nStart it in Test Pattern Sender.")

    s = "all-senders-off"
    if s in ran:
        expect_device_switch(s, on=False, mixed=False, clickable=True, title_has=ALL_OFF_LINE)
        for name in ("SDI 1", "SDI 1/Audio", "SDI 2"):
            expect_switch(s, name, on=False, clickable=True,
                          title_has=f"Off. Turn on {name}. Its address stays as it is.")
        # A source that cannot say whether it is on is not offered a switch
        # it could click — this machine's pattern is untouched by this
        # fixture, so it still cannot say.
        expect_switch(s, SHORT_NAME, on=False, clickable=False,
                      title_has="does not say whether it is on")

    s = "turn-all-on"
    if s in ran:
        sent = results[s].get("lastSwitch") or {}
        if sent != {"path": "/api/v1/connections/switch-all", "node": "unit-a",
                    "device": "bmd-a"}:
            fail(s, f"Turn all on sent {sent}")
        r = results[s]["result"]
        if not r or not r["ok"] or r["text"] != "Turned on 3 senders on Converter A.":
            fail(s, f"the result is {r}")
        expect_device_switch(s, on=True, mixed=False, clickable=False, title_has="All on.")
        for name in ("SDI 1", "SDI 1/Audio", "SDI 2"):
            expect_switch(s, name, on=True, clickable=True, colour="good")

    # N-27: on with no signal in is amber and says so; it is on, so the
    # heading shows all on — green, like a row — and counts it.
    s = "on-no-signal-in"
    if s in ran:
        expect_switch(s, "SDI 1/Audio", on=False, no_input=True, clickable=True, colour="warn",
                      title_has="On, no signal in. Turn off SDI 1/Audio.")
        for name in ("SDI 1", "SDI 2"):
            expect_switch(s, name, on=True, clickable=True, colour="good")
        expect_device_switch(s, on=True, mixed=False, clickable=False,
                              title_has="All on.\n1 with no signal in.")
        sw = device_switch(s)
        if sw and sw["background"] != tokens["good"]:
            fail(s, f"the all-on heading is {sw['background']}, not --good {tokens['good']}")
    s = "all-on"
    if s in ran:
        expect_device_switch(s, on=True, mixed=False, clickable=False, title_has="All on.")
        sw = device_switch(s)
        if sw and sw["title"] != "All on.":
            fail(s, f"the all-on heading's hover is {sw['title']!r}, not 'All on.'")
        if sw and sw["background"] != tokens["good"]:
            fail(s, f"the all-on heading is {sw['background']}, not --good {tokens['good']}")

    s = "one-sender-off"
    if s in ran:
        expect_device_switch(s, on=False, mixed=True, clickable=False,
                              title_has="2 of 3 senders on Converter A are on.")
        expect_switch(s, "SDI 1", on=True, clickable=False, colour="good",
                      title_has="Received by SDI 3 on Mac B")
        received = source_row(s, "SDI 1")
        if not received["sub"].startswith("received by SDI 3 on Mac B"):
            fail(s, f"SDI 1 does not say who is receiving it: {received['sub']!r}")
        expect_switch(s, "SDI 2", on=False, clickable=True, colour=None)
        expect_switch(s, "SDI 3", on=True, clickable=True, colour="good")
        # N-23: the switch sits beside the card without pushing any row
        # past two lines, even with the longest "received by" sub-text.
        for name in ("SDI 1", "SDI 2", "SDI 3"):
            height = source_row(s, name).get("heightEm", 0)
            if height > 3.2:
                fail(s, f"{name}'s row is {height:.1f} em tall with its switch — "
                        "more than two lines")

    s = "turn-one-on"
    if s in ran:
        sent = results[s].get("lastSwitch") or {}
        if sent != {"path": "/api/v1/connections/switch", "node": "unit-a",
                    "sender": "bmd-s1", "on": True}:
            fail(s, f"Turn on sent {sent}")
        expect_switch(s, "SDI 2", on=True, clickable=True, colour="good")
        r = results[s]["result"]
        if not r or not r["ok"]:
            fail(s, f"the result is {r}")

    s = "switch-refused"
    if s in ran:
        r = results[s]["result"]
        if not r or not r["bad"] or "Turned on 2 of 3" not in r["text"] \
                or 'The device said: "Sender is locked"' not in r["text"]:
            fail(s, f"a refusal does not say why, in red: {r}")
        expect_switch(s, "SDI 2", on=False, clickable=True)
        expect_switch(s, "SDI 1", on=True, clickable=True, colour="good")

    # UI-06: the chosen source is judged by what it sends now.
    s = "source-changes-codec"
    if s in ran:
        offers(s, "SDI 1", "Patch", enabled=True)
        offers(s, "MultiviewTopLeft", "Patch", enabled=True)

    # UI-06: Both carries the sound; Video routes pictures only; Audio
    # shows audio only.
    s = "both-carries-audio"
    if s in ran:
        sent = results[s].get("lastPatch") or {}
        if sent.get("follow_audio") is not True:
            fail(s, f"a patch on Both did not ask for the audio to follow: {sent}")
        if "SDI 1/Audio" not in results[s].get("destinationsShown", []):
            fail(s, "Both hides the audio inputs")
    s = "video-only"
    if s in ran:
        sent = results[s].get("lastPatch") or {}
        if sent.get("follow_audio") is not False:
            fail(s, f"a pictures-only patch still asks for the audio to follow: {sent}")
        shown = results[s].get("destinationsShown", []) + results[s].get("sourcesShown", [])
        if any("Audio" in name or "audio" in name for name in shown):
            fail(s, f"Video shows audio rows: {shown}")
    s = "audio-only"
    if s in ran:
        shown = results[s].get("destinationsShown", [])
        if shown != ["SDI 1/Audio"]:
            fail(s, f"Audio shows {shown}, not only the audio input")
        if results[s].get("sourcesShown") != ["Pattern Sender audio"]:
            fail(s, f"Audio shows sources {results[s].get('sourcesShown')}")

    # UI-06: the layout at the owner's width and a big display's.
    for s in ("layout-1440", "layout-2560"):
        if s not in ran:
            continue
        r = results[s]
        if len(r["columns"]) != 2:
            fail(s, f"{len(r['columns'])} lists, not two")
            continue
        left, right = r["columns"]
        if abs(left["top"] - right["top"]) > 1 or right["left"] <= left["left"] + left["width"] - 1:
            fail(s, f"the two lists are not side by side: {left} {right}")
        if abs(left["width"] - right["width"]) > 2:
            fail(s, f"the lists are not half each: {left['width']:.0f} and {right['width']:.0f}px")
        if r["main"]["width"] < r["window"]["width"] - 260:
            fail(s, f"the page is {r['main']['width']:.0f}px in a {r['window']['width']}px window")
        if r["bar"] is None or r["bar"]["top"] + r["bar"]["height"] > left["top"] + 1:
            fail(s, f"the bar is not above both lists: {r['bar']}")
        if r["bar"] and abs(r["bar"]["top"]) > 1:
            fail(s, f"scrolled down, the bar is at {r['bar']['top']:.0f}px, not pinned to the top")
        if left["top"] + left["height"] > r["window"]["height"] + 1:
            fail(s, "the lists run past the bottom of the window")
        if r["wrapped"]:
            fail(s, f"row titles wrap: {r['wrapped'][:3]}")
        if r["cut"]:
            fail(s, f"row names are cut short: {r['cut'][:3]}")
        if r["tallestRowInLines"] > 3.2:
            # Two lines at the page's line height is ~2.7 em.
            fail(s, f"a row is {r['tallestRowInLines']:.1f} em tall — more than two lines")
        sc = r["scrolled"]
        if not (sc["sourcesOverflow"] and sc["destinationsOverflow"]):
            fail(s, f"the fleet did not overflow both lists, so scrolling is untested: {sc}")
        if sc["destinations"] <= 0 or sc["sources"] <= 0:
            fail(s, f"a list does not scroll: {sc}")
        if sc["sourcesAfter"] or sc["pageAfter"] or sc["destinationsAfter"] != sc["destinations"]:
            fail(s, f"scrolling one list moved something else: {sc}")
        # UI-09: "it's impossible for the user to know that those sections
        # scroll". Each list is a well of its own colour; while rows are cut
        # off below, a shaded "more" edge sits at its foot; scrolled to the
        # end, the edge goes and the heading carries a shadow instead.
        aff = r.get("affordance") or {}
        if not all(aff.get("well") or [False]):
            fail(s, f"a list is the panel's own colour, not a well: {aff.get('well')}")
        for side, shade in zip(("sources", "destinations"), aff.get("shadeAtStart") or [None, None]):
            if not shade or not shade["shown"] or not shade["atFoot"]:
                fail(s, f"the {side} list has rows cut off and no shaded edge at its foot: {shade}")
        end = aff.get("shadeAtEnd")
        if not end or end["shown"]:
            fail(s, f"scrolled to its end, the destinations list still shows more below: {end}")
        if not aff.get("headingShadowAtEnd") or aff["headingShadowAtEnd"] == "none":
            fail(s, "scrolled down, nothing says rows have gone above")

    # N-20 (ADR 0035 decision 5): a large-packet source is never offered to
    # a receiver that has not said it takes one — the converter's Patch is
    # disabled with the reason, as PyroWave's is — and a tile that
    # advertised 8960 still patches.
    s = "large-chosen"
    if s in ran:
        for row in ("SDI 1",):
            refused = offers(s, row, "Patch", enabled=False)
            if refused and not refused["disabled"]:
                fail(s, f"{row} takes 1460 and is still offered large packets")
            if refused and "sends large packets" not in refused.get("title", ""):
                fail(s, f"{row}'s disabled Patch does not say why (title: {refused.get('title')!r})")
            if refused and "standard-size packets only" not in refused.get("title", ""):
                fail(s, f"{row}'s reason does not say what it takes: {refused.get('title')!r}")
            if refused and refused["background"] == tokens["good"]:
                fail(s, f"{row}'s refused Patch is still green")
        for row in ("SDI 2", "SDI 3", "SDI 4"):
            for button in buttons(s, row):
                if button["label"] == "Patch" and not button["disabled"]:
                    fail(s, f"{row} offers a live Patch for large packets")
        green(s, "Tile 1", offers(s, "Tile 1", "Patch"))
        sub = results[s].get("sourceRows", {}).get(SHORT_NAME, {}).get("sub", "")
        if "large packets" not in sub:
            fail(s, f"the large-packet source's row does not say so: {sub!r}")

    s = "large-then-standard"
    if s in ran:
        green(s, "SDI 1", offers(s, "SDI 1", "Patch"))

    # ADR 0035 decision 7: nothing arriving from a large-packet sender says
    # to check the switch, on the row, in red.
    s = "large-nothing-arriving"
    if s in ran:
        row = results[s]["rows"].get("Tile 1", {})
        if "no signal" not in row.get("text", "") or JUMBO_SENTENCE not in row.get("text", ""):
            fail(s, f"Tile 1 does not say to check the switch: {row.get('text')!r}")
        if row.get("stateColour") != tokens["bad"]:
            fail(s, f"Tile 1's no signal is {row.get('stateColour')}, not --bad")
        if row.get("stateTitle") != JUMBO_SENTENCE:
            fail(s, f"Tile 1's hover is {row.get('stateTitle')!r}")

    # N-20: the switch follows `kind`, not a device's name.
    # N-28: "all these things show up in nmos as Lunalux first … the more
    # specific name … end up getting truncated."
    s = "host-first"
    if s in ran:
        r = results[s]
        if "studio-mac · Pattern 1" in r["sourceRows"] or "Pattern 1" not in r["sourceRows"]:
            fail(s, f"under studio-mac its pattern is not just Pattern 1: {list(r['sourceRows'])}")
        if "Viewer · Program" not in r["rows"]:
            fail(s, f"under edit-mac its window is not Viewer · Program: {list(r['rows'])}")
        if not (r.get("chip") or "").startswith("Patching from: studio-mac · Pattern 1"):
            fail(s, f"the chip does not name the source host first: {r.get('chip')!r}")
        patch = offers(s, "Viewer · Program", "Patch")
        if patch and not patch["title"].startswith(
                "Patch studio-mac · Pattern 1 to edit-mac · Viewer · Program"):
            fail(s, f"the Patch hover is not host first: {patch['title']!r}")
        sdi = results[s]["rows"].get("SDI 1")
        if sdi and "studio-mac · Pattern 1" not in sdi["text"] and "chosen source" not in sdi["text"]:
            fail(s, f"SDI 1 does not say what it carries host first: {sdi['text']!r}")

    s = "source-kinds"
    if s in ran:
        expect_switch(s, "multiview.PGM raw", on=False, clickable=False,
                      title_has="Turn on the wall's output on its page.")
        expect_switch(s, "Camera 4", on=True, clickable=False,
                      title_has="Stop the output in OBS.")
        expect_switch(s, "Out 1", on=False, clickable=True,
                      title_has="Off. Turn on Out 1.")

    # N-20: the row's checkbox.
    s = "sender-large-packets"
    if s in ran:
        c = results[s]["cards"][0]
        if not c["large"]:
            fail(s, "the row has no large-packets checkbox")
        else:
            if c["large"]["disabled"]:
                fail(s, "the checkbox is greyed on a machine with a jumbo MTU")
            if "Only LunaLux receivers on a jumbo network can take them." not in c["large"]["hint"]:
                fail(s, f"the help line is {c['large']['hint']!r}")
        posted = results[s]["started"] or {}
        if posted.get("large_packets") is not True:
            fail(s, f"Start posted large_packets={posted.get('large_packets')!r}")
        if "payload_budget" in posted:
            fail(s, "Start still posts a free-number payload budget")
    s = "sender-large-unavailable"
    if s in ran:
        large = results[s]["cards"][0]["large"] or {}
        if not large.get("disabled") or large.get("checked"):
            fail(s, f"the checkbox on a machine at 1500 is {large}")
        if not large.get("hint", "").startswith("This machine's network card is set to 1500."):
            fail(s, f"the greyed checkbox does not say why: {large.get('hint')!r}")
        if "Set it to 9000" not in large.get("title", ""):
            fail(s, f"the hover does not say why: {large.get('title')!r}")
    s = "sender-large-apply"
    if s in ran:
        c = results[s]["cards"][0]
        if c["start"] != "Apply" or c["startDisabled"]:
            fail(s, f"ticking large packets on a sending row offers {c['start']!r} "
                    f"(disabled={c['startDisabled']}), not Apply")
    s = "sender-large-running"
    if s in ran:
        large = results[s]["cards"][0]["large"] or {}
        if not large.get("checked") or large.get("disabled"):
            fail(s, f"a row sending large packets on a 1500 machine cannot untick them: {large}")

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

    # R-52: the page asks gently, and less when its answers fail. A failure
    # is at most five requests a second in any section; no one thing is
    # asked more than once a second, failing or not; and once the answers
    # are good again, every poll is back inside the longest backoff.
    s = "polling-under-failure"
    if s in ran:
        shape = results[s]
        seconds = shape["seconds"]
        if not shape["pollers"]:
            fail(s, "the page registered no polls — its start-up stopped before the end")
        healthy = next(seen for seen in shape["modes"] if seen["mode"] == "healthy")
        for seen in shape["modes"]:
            mode = seen["mode"]
            for section, asked in seen["sections"].items():
                total = sum(asked.values()) / seconds
                if mode != "healthy" and total > 5:
                    fail(s, f"{mode}: {total:.1f} requests a second on {section} (at most 5)")
                for path, count in asked.items():
                    if count > seconds * 1.2:
                        fail(s, f"{mode}: {path} asked {count} times in {seconds} s on {section} "
                                f"(no poll faster than once a second)")
            if mode == "healthy":
                continue
            wanted = {p for p in healthy["sections"][seen["last"]]
                      if p.startswith("/api/")}
            missing = sorted(wanted - set(seen["recovered"]))
            if missing:
                fail(s, f"after {mode}, answers came back and {', '.join(missing)} was not asked "
                        f"again within the backoff")
    return problems


def summarise(results):
    for name, result in results.items():
        if "error" in result:
            continue
        if result.get("panel") == "layout":
            cols = " | ".join(f"{c['width']:.0f}x{c['height']:.0f}" for c in result["columns"])
            print(f"  {name:<24} window {result['window']['width']}x{result['window']['height']}"
                  f" · columns {cols} · {result['lines']} rows · tallest "
                  f"{result['tallestRowInLines']:.1f} em · wrapped {len(result['wrapped'])}")
            continue
        if result.get("panel") == "sender":
            c = result["cards"][0] if result["cards"] else {}
            print(f"  {name:<24} tone {c.get('tone')} · ident {c.get('ident')} · "
                  f"shape {c.get('shape')} · {c.get('start')}")
            continue
        if result.get("panel") == "viewer":
            print(f"  {name:<24} {result['open']['label']} ({result['open']['background']}) · "
                  f"{result['link']['label']} → {result['link']['href']} · "
                  f"asked {result['opened']}")
            continue
        if result.get("panel") == "timing":
            print(f"  {name:<24} {len(result['rows'])} listed · charts "
                  f"{', '.join(c.replace('timing-', '') for c in result['charts']) or 'none'} · "
                  f"{len(result['series'])} series")
            continue
        if result.get("panel") == "utilization":
            nics = " · ".join(
                f"{nic} in {shape['in']['text'].strip()} / out {shape['out']['text'].strip()}"
                for nic, shape in result["nics"].items())
            print(f"  {name:<24} {result['waiting'] or nics}   chip {result['indicator']!r}")
            continue
        if result.get("panel") == "ptp":
            rows = " · ".join(f"{row['label']}: {row['value']}" for row in result["facts"] or [])
            print(f"  {name:<24} {result['word']['text']} · "
                  f"{(result['stamps'] or {}).get('text', 'no badge')} · "
                  f"{rows or (result['before'] or {}).get('text', '')}")
            continue
        if result.get("panel") == "polling":
            print(f"  {name:<24} requests a second, {result['seconds']} s in each section:")
            sections = list(result["modes"][0]["sections"])
            print(f"  {'':<24} {'':<8}" + "".join(f"{x[:7]:>8}" for x in sections))
            for seen in result["modes"]:
                rates = [sum(seen["sections"][x].values()) / result["seconds"] for x in sections]
                print(f"  {'':<24} {seen['mode']:<8}" + "".join(f"{r:>8.1f}" for r in rates))
            continue
        if result.get("panel") == "processes":
            print(f"  {name:<24} {len(result['rows'])} rows · {result['itself']!r}")
            continue
        if result.get("panel") == "events":
            first = (result["all"]["rows"] or [{"cells": ["", "", "nothing"]}])[0]["cells"]
            print(f"  {name:<24} {len(result['all']['rows'])} lines · newest: {first[2]} · "
                  f"problems {len(result['problems']['rows'])}")
            continue
        if result.get("panel") == "this-machine":
            print(f"  {name:<24} sending on {result['sendingText']!r} · receiving on "
                  f"{result['receivingText']!r}")
            continue
        if result.get("panel") == "prose":
            helps = sum(1 for sections in result["pages"].values() for x in sections if x.get("help"))
            print(f"  {name:<24} {len(result['pages'])} pages · {helps} headings with help · "
                  f"left list: {', '.join(result['nav'])}")
            continue
        if result.get("panel") == "remote-bar":
            print(f"  {name:<24} scrolled {result['scrolled']:.0f}px · bar at {result['top']:.0f}px "
                  f"· {result['text']!r} · Back on top: {result['onTop']}, over the cover: "
                  f"{result['overCover']}")
            continue
        if result.get("panel") == "machines":
            rows = " · ".join(
                f"{key}: {(shape['problem'] or {}).get('text', '').splitlines()[0] if shape['problem'] else shape['cells'][1]}"
                for key, shape in result["rows"].items())
            print(f"  {name:<24} {rows} · {len(result['groups'])} groups")
            print(f"  {'':<24} New token x10: {' '.join(result.get('newTokens') or [])}")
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

        # UI-06: a layout scenario is measured in a window of its own size,
        # one Chrome each.
        for scenario in SCENARIOS:
            if not scenario.get("window"):
                continue
            name = scenario["name"]
            dom = run_chrome(chrome, f"{url}#only={name}", os.path.join(work, f"profile-{name}"),
                             ["--dump-dom"], until=lambda out: b"</html>" in out,
                             size=scenario["window"], budget=scenario.get("budget", 60000))
            found = re.search(rb'data-results="([^"]+)"', dom)
            results[name] = (json.loads(base64.b64decode(found.group(1)).decode("utf-8")).get(name)
                             if found else None) or {"error": scenario.get(
                                 "silent", "the page never reported back")}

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
                           [f"--screenshot={shot}"], until=written,
                           size=scenario.get("window") or (1400, 1100))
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
