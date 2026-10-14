"""Route one of this machine's sources to a receiver, through the engine.

    python3 scripts/route-in-connections.py <source label> <receiver id> [engine url]

UI-04. A pattern started from a script now advertises itself on this
machine's node (`lunalux-pattern --label ...`), so a script no longer
builds its own IS-05 PATCH: it asks the engine's Connections API to make
the route, exactly as the operator's Patch button does. That is the same
PATCH, the same audio-follows-video (NMOS-FIX-01: the converter's audio
receiver is patched with the audio carved out), and the same confirmation
read back from the receiver's own `active` document.

<source label> is what the pattern was started with (`--label`); this
machine's name goes in front of it on the node, so it is matched as
`<machine>.<label>` on this machine's own node. <receiver id> is the IS-04
id of the receiver, which is how the bench scripts already name the
converter's inputs.

Exit 0 when the engine made the route, 1 when it refused (its reason is
printed), 2 when the engine or either end could not be found in time.
"""
import json
import sys
import time
import urllib.error
import urllib.request

if len(sys.argv) < 3:
    raise SystemExit(__doc__)
LABEL = sys.argv[1]
RECEIVER = sys.argv[2]
ENGINE = (sys.argv[3] if len(sys.argv) > 3 else "http://127.0.0.1:7810").rstrip("/")
PATIENCE_S = 30


def call(path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(f"{ENGINE}{path}", data=data,
                                     method="POST" if data else "GET",
                                     headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=10) as reply:
        return json.loads(reply.read() or b"{}")


def find(routing):
    """(from_node, sender id) and (to_node, receiver name), or None each."""
    source = target = None
    for node in routing.get("nodes", []):
        for device in node.get("devices", []):
            if node.get("is_self"):
                for s in device.get("sources", []):
                    if s.get("name", "").endswith("." + LABEL) or s.get("name") == LABEL:
                        source = (node["key"], s["id"], s["name"])
            for d in device.get("destinations", []):
                if d.get("id") == RECEIVER:
                    target = (node["key"], d["name"], node.get("label", node["key"]))
    return source, target


deadline = time.time() + PATIENCE_S
source = target = None
while time.time() < deadline:
    try:
        source, target = find(call("/api/v1/connections"))
    except (urllib.error.URLError, OSError) as e:
        print(f"the engine is not answering at {ENGINE} ({e})")
        sys.exit(2)
    if source and target:
        break
    time.sleep(1)
if not source:
    print(f"no source called *.{LABEL} on this machine's node after {PATIENCE_S}s")
    sys.exit(2)
if not target:
    print(f"no receiver {RECEIVER} in Connections after {PATIENCE_S}s")
    sys.exit(2)

print(f"routing {source[2]} -> {target[1]} on {target[2]} (from Connections)")
answer = call("/api/v1/connections/patch", {"from_node": source[0], "sender": source[1],
                                        "to_node": target[0], "receiver": RECEIVER})
if answer.get("error"):
    print(f"   refused: {answer['error']}")
    sys.exit(1)
print(f"   {answer.get('message', 'patched')}")
sys.exit(0)
