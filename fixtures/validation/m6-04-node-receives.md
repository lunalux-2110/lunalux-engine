# M6-04 acceptance: this machine as a destination

2026-08-30, on the owner's Mac, branch `task/M6-04-node-receives`. The
brief expected a fully offline session, and it was one — **the bench
network was not available**: `en5`, the adapter the converter is on, no
longer exists on this machine (it has been unplugged since the M6-05
session), so `10.0.0.2` does not answer. What that blocks is recorded at
the end.

Two Bench instances were run side by side, both from this branch's release
build:

| Instance | Settings | Page | Node |
|---|---|---|---|
| loopback | `interface = "lo0"` | 7920 | 7921 |
| "real" | `interface = "en5"` | 7910 | 7911 |

The second is in quotes because `en5` is gone, so it too resolved to
`localhost` — which turns out to make the loopback demonstration below
stronger rather than weaker.

## 1. A stream routed here opens a window

A Demo sender on the loopback instance, 1280x720@25 colour bars to
`239.21.10.1:5004` on `lo0`, registered as one of this node's senders. Its
transport file was read from the `manifest_href` the node publishes, and
PATCHed onto **Viewer 1** — byte for byte the document
`lunalux-nmos`'s `patch_receiver` sends real hardware:

```
PATCH /x-nmos/connection/v1.1/single/receivers/ad4eb7db…/staged
{"sender_id": null, "master_enable": true,
 "transport_file": {"type": "application/sdp", "data": "…"},
 "activation": {"mode": "activate_immediate"}}

200
master_enable: True | mode: activate_immediate | at: 1788101825:934278000
resolved to: 239.21.10.1 5004 via 127.0.0.1
```

The node worked its own transport parameters out of the SDP, as IS-05 says
a receiver may, and resolved `interface_ip` from `auto`.

**A viewer window opened**, through the same launcher path R-19 fixed:

```
$ pgrep -fl lunalux-viewer
19255 /Applications/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev
        --sdp …/stream-Viewer-1.sdp --iface lo0 --snapshot …/snapshot.png

$ curl …/api/watch
{"channel": "Viewer 1", "phase": "live",
 "message": "viewer-dev: rendering on Apple M2 (IntegratedGpu, metal backend…)"}
```

IS-04 said the same thing to anyone reading only the Node API —
`subscription: {active: true, sender_id: null}` — and Bench's own page
carried the sentence `Viewer 1 is showing 239.21.10.1:5004.`

Unpatching (`master_enable: false`, immediate) closed the window and put
the receiver back:

```
master_enable now: False
$ pgrep -fl lunalux-viewer      → nothing
subscription: {'active': False, 'sender_id': None}
```

## 2. Closing the window by hand deactivates the receiver — it does not delete it

ADR 0018 in as many words: *"Closing the window sets the receiver inactive
rather than deleting it — the receiver is a standing destination, not the
window."* Routed again, then the viewer process was killed, standing in for
an operator closing the window:

```
receiver active: True
--- closing the window by hand ---
receiver active now: False
still a resource? 4 receivers
note: Viewer 1's window was closed, so nothing is being received there now.
```

The receiver keeps its id and its place in the list, so a controller can
route to it again without anything reappearing on the network.

## 3. A loopback-addressed node is not announced, and says why

The architect's ruling on M6-05's finding. Neither instance advertises,
because neither has a network address to advertise. The browse is not
simply broken — a control instance registered with `dns-sd -R` appears in
the very same browse, seconds later:

```
$ dns-sd -R "control-node" _nmos-node._tcp local 8099 api_ver=v1.3 …

$ curl …/api/status  (the browsing instance)
  found: 'control-node' prawnstar.local:8099

LunaLux nodes visible on the network: none — both instances are
loopback-addressed
```

And Settings says why, as a note rather than an error:

```
problem [network.interface] blocking=False:
  This machine is set up for loopback, so it is not announcing itself to
  the network. Other machines cannot route video here until a real network
  interface is chosen above. Everything on this machine still works.
```

The node itself is unaffected: it served both conformance suites, and
section 1 above, on `127.0.0.1` throughout.

## 4. Conformance

`2026-08-30-m6-04-is05/` — IS-05-01 with **no failures**, IS-04-01 re-run
with receivers present and down to the two causes M6-02 recorded.

## Deferred: everything that needs the bench network

- **"A controller lists this machine as a destination"** — the *routing*
  half is section 1; the *listing* half needs discovery, and a
  loopback-addressed node deliberately does not advertise. With a network
  interface configured this is the same path M6-05 exercised in the
  opposite direction. **Nothing about it is untested code**: the automated
  `tools/lunalux-bench/tests/node_api.rs` drives our own client against our
  own node end to end, including reading the device's `controls`, patching
  Viewer 2 and reading `active` back.
- **"Round trip in one panel: the converter's sender → our receiver"** —
  needs `10.0.0.2`, which needs the adapter plugged back in. It also needed
  a source plugged into one of the converter's SDI inputs, which was
  already M6-05's deferred item for the same reason: with no signal the box
  serves no transport file for any sender, so there is nothing to route
  *from*.

Both are one bench session with the adapter reconnected and an SDI source
attached, and neither implies a code change.
