#!/usr/bin/env python3
"""N-29 on the real network, from prawnstar, in under 45 s.

This branch's Bench runs beside the installed one as a second engine
called "N-29 check" (page 7890, node 7891, PTP off, no registry hosted),
reading the same network. It drives the brief's acceptance over the real
API — what the owner will then do by hand on the installed build:

1. Groups in use: red where two machines share a group (this engine's
   rows start on prawnstar's own default groups, the bench day 3 case).
2. A third pattern row is offered a free group.
3. The-brain's Pattern 1 group typed on it is refused, naming the-brain.
4. A converter's group, asked through the node service door the OBS
   output uses, names the converter.

Writes evidence.json beside itself, and removes its scratch folder.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ENGINE = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
BENCH = os.path.join(ENGINE, "target", "debug", "lunalux-bench")
REAL = os.path.expanduser("~/Library/Application Support/LunaLux/config.toml")
PAGE, NODE = 7890, 7891
THE_BRAIN_PATTERN_1 = sys.argv[1] if len(sys.argv) > 1 else "239.21.12.1:5021"


def setting(text, table, key, value):
    """Sets `key = value` in `[table]`, adding it when absent."""
    block = re.search(rf"(?ms)^\[{table}\]\n(.*?)(?=^\[|\Z)", text)
    line = f"{key} = {value}\n"
    if not block:
        return text + f"\n[{table}]\n{line}"
    body = block.group(1)
    if re.search(rf"(?m)^{key}\s*=", body):
        body = re.sub(rf"(?m)^{key}\s*=.*\n", line, body)
    else:
        body = line + body
    return text[: block.start(1)] + body + text[block.end(1):]


def call(method, path, body=None, port=PAGE):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", data=data, method=method,
        headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=5) as reply:
            return json.loads(reply.read() or b"null")
    except urllib.error.HTTPError as error:
        return json.loads(error.read() or b"null")


def main():
    started = time.time()
    scratch = tempfile.mkdtemp(prefix="n29-")
    config = open(REAL).read()
    config = setting(config, "node", "label", '"N-29 check"')
    config = setting(config, "ptp", "enabled", "false")
    config = setting(config, "registry", "serve", "false")
    config = setting(config, "sender", "rows", '"Pattern 1, Pattern 2"')
    config = setting(config, "bench", "site_token", '""')
    config = setting(config, "streams", "directory", json.dumps(os.path.join(scratch, "streams")))
    path = os.path.join(scratch, "config.toml")
    open(path, "w").write(config)

    evidence = {"the_brain_pattern_1": THE_BRAIN_PATTERN_1}
    bench = subprocess.Popen(
        [BENCH, "--config", path, "--port", str(PAGE), "--node-port", str(NODE),
         "--results", os.path.join(scratch, "results")],
        stdout=open(os.path.join(scratch, "bench.log"), "w"), stderr=subprocess.STDOUT)
    try:
        # 0. Seconds after starting, before discovery has found anyone: the
        # check must say it has not looked, never "free".
        while time.time() - started < 10:
            time.sleep(0.5)
            try:
                evidence["too_early"] = call(
                    "POST", "/node-service/v1/group-check",
                    {"group": THE_BRAIN_PATTERN_1, "for": "N-29 check · Pattern 3"})
                evidence["too_early_at_s"] = round(time.time() - started, 1)
                break
            except OSError:
                continue

        # 1. The network, once discovery has read the-brain.
        groups = []
        while time.time() - started < 35:
            time.sleep(1)
            try:
                groups = call("GET", "/api/v1/machines").get("groups", [])
            except OSError:
                continue
            if any(g["group"] == THE_BRAIN_PATTERN_1 for g in groups):
                break
        evidence["groups_in_use"] = groups
        evidence["red"] = sorted({g["group"].split(":")[0] for g in groups if g["shared"]})

        # 2. A third row, added the way Settings adds one.
        evidence["save"] = call("POST", "/api/settings/save",
                                {"sender": {"rows": "Pattern 1, Pattern 2, Pattern 3"}})
        demo = call("GET", "/api/demo")
        evidence["rows"] = [(s["name"], s["destination"]) for s in demo["senders"]]
        evidence["offered"] = [g["address"] for g in demo["groups"]]

        # 3. The-brain's Pattern 1 group, asked the way Start asks it — through
        # the check alone. Nothing is ever started: a check that wrongly said
        # "free" must not put a stream on the-brain's group (the first run of
        # this script did, for two seconds, before the check knew to wait).
        evidence["typed"] = call("POST", "/node-service/v1/group-check",
                                 {"group": THE_BRAIN_PATTERN_1, "for": "N-29 check · Pattern 3"})
        connections = call("GET", "/api/connections")
        evidence["discovery"] = {"supported": connections.get("supported"),
                                 "running": connections.get("running"),
                                 "message": connections.get("message"),
                                 "nodes": [n.get("label") for n in connections.get("nodes", [])]}

        # 4. A converter's group, through the OBS output's door.
        converter = next((g["group"] for g in groups if not g["lunalux"]), None)
        if converter:
            evidence["converter_check"] = call(
                "POST", "/node-service/v1/group-check",
                {"group": converter, "for": "prawnstar — OBS"})
        evidence["seconds"] = round(time.time() - started, 1)
    finally:
        bench.terminate()
        try:
            bench.wait(timeout=10)
        except subprocess.TimeoutExpired:
            bench.kill()
        evidence["bench_log"] = open(os.path.join(scratch, "bench.log")).read().splitlines()[-40:]
        shutil.rmtree(scratch, ignore_errors=True)

    out = os.path.join(HERE, "evidence.json")
    json.dump(evidence, open(out, "w"), indent=2, ensure_ascii=False)
    print(json.dumps({k: v for k, v in evidence.items()
                      if k not in ("groups_in_use", "bench_log")}, indent=2, ensure_ascii=False))
    print("red groups:", evidence["red"])
    print("evidence:", out)


if __name__ == "__main__":
    main()
