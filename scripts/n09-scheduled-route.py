#!/usr/bin/env python3
"""N-09: a controller's *scheduled* route, at an absolute time a few seconds out.

Bench's Connections page routes immediately; a real controller can ask for
an activation at a moment of its choosing. This is that controller. It
routes one sender to one or more receivers on a node, all due at the same
TAI moment, and then stays off the node until well after it.

    python3 scripts/n09-scheduled-route.py --node http://10.0.0.10:7811 \\
        --sender "LunaLux pattern" --receiver Program --receiver "Camera 4"

Labels match case-insensitively on a substring. Run with no --receiver to
list what the node has. `--in` sets how far out the activation is
(default 5 s).

The node's `active` cannot tell you whether this worked: N-09's bug was a
node saying "routed" while the host never acted. It is printed as a
sanity check. The verdict is the picture, in the Bench slot and the OBS
source, arriving at the moment the script names.
"""
import argparse
import json
import sys
import time
import urllib.error
import urllib.request

# TAI runs ahead of UTC by this many seconds (no leap second since 2017).
TAI_MINUS_UTC = 37


def call(method, url, body=None):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(
        url, data=data, method=method, headers={"Content-Type": "application/json"}
    )
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            text = response.read().decode()
            return response.status, text
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode()


def get_json(url):
    status, text = call("GET", url)
    if status != 200:
        sys.exit(f"GET {url} -> {status}: {text[:300]}")
    return json.loads(text)


def find(resources, want, kind):
    matches = [r for r in resources if want.lower() in r.get("label", "").lower()]
    if len(matches) != 1:
        labels = ", ".join(repr(r.get("label")) for r in resources) or "none"
        how = "no" if not matches else "more than one"
        sys.exit(f"{how} {kind} matches {want!r}. The node has: {labels}")
    return matches[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--node", default="http://127.0.0.1:7811")
    parser.add_argument("--sender", help="the sender to route from (default: the only one)")
    parser.add_argument("--receiver", action="append", default=[])
    parser.add_argument("--in", dest="seconds", type=float, default=5.0)
    args = parser.parse_args()

    node = args.node.rstrip("/")
    is04 = f"{node}/x-nmos/node/v1.3"
    is05 = f"{node}/x-nmos/connection/v1.1/single/receivers"
    senders = get_json(f"{is04}/senders")
    receivers = get_json(f"{is04}/receivers")

    if not args.receiver:
        print("senders:  ", ", ".join(repr(s.get("label")) for s in senders) or "none")
        print("receivers:", ", ".join(repr(r.get("label")) for r in receivers) or "none")
        return 0

    if args.sender:
        sender = find(senders, args.sender, "sender")
    elif len(senders) == 1:
        sender = senders[0]
    else:
        sender = find(senders, "", "sender")
    status, sdp = call("GET", sender["manifest_href"])
    if status != 200:
        sys.exit(f"the sender's transport file -> {status}: {sdp[:300]}")
    targets = [find(receivers, want, "receiver") for want in args.receiver]

    now = time.time()
    due_utc = now + args.seconds
    seconds = int(due_utc) + TAI_MINUS_UTC
    nanos = int((due_utc % 1) * 1e9)
    at = f"{seconds}:{nanos}"
    due_clock = time.strftime("%H:%M:%S", time.localtime(due_utc))
    print(f"routing {sender['label']!r}, due at {due_clock} (TAI {at})")

    for receiver in targets:
        status, text = call(
            "PATCH",
            f"{is05}/{receiver['id']}/staged",
            {
                "sender_id": sender["id"],
                "master_enable": True,
                "transport_file": {"type": "application/sdp", "data": sdp},
                "activation": {"mode": "activate_scheduled_absolute", "requested_time": at},
            },
        )
        print(f"  {receiver['label']!r}: PATCH -> {status}")
        if status != 202:
            print(f"    expected 202 (accepted, not yet done): {text[:300]}")
            return 1

    # Say nothing to the node until well after the moment. Any request to
    # it carries out what is due and hands it to the host properly, so a
    # controller polling through the moment would hide exactly what this
    # is here to check: whoever inside the host reads first.
    quiet = due_utc + 3 - time.time()
    print(f"  staying off the node for {quiet:.1f} s…")
    time.sleep(max(quiet, 0))
    pending = {}
    for receiver in targets:
        _, text = call("GET", f"{is05}/{receiver['id']}/active")
        try:
            on = json.loads(text).get("master_enable")
        except ValueError:
            on = False
        if on:
            print(f"  {receiver['label']!r}: active")
        else:
            pending[receiver["id"]] = receiver["label"]

    for label in pending.values():
        print(f"  {label!r}: NOT active 3 s after the scheduled moment")
    if pending:
        return 1
    print("The node says every one is routed. That is not the verdict:")
    print("did each picture arrive at the moment above, with nobody asking again?")
    return 0


if __name__ == "__main__":
    sys.exit(main())
