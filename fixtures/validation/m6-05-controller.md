# M6-05 acceptance: patch anything to anything, type nothing

2026-08-30, on the owner's Mac (branch `task/M6-05-controller`). The brief
expected the panel to be built and tested offline with the converter's own
acceptance waiting for a bench day. **The converter was on the network and
answering**, so the cross-node run below is the real one against hardware.
One acceptance criterion could not be met and is recorded as deferred at
the end — it needs an SDI source plugged into the box, which is the
owner's to do.

The bench ran on its own ports (7910/7911) beside the copy already running
on this machine, from a settings file that had never been written — and
deliberately **with no device address at all**, since the whole claim is
that the controller works from discovery rather than from the one device
named in Settings.

```
$ lunalux-bench --config <fresh file> --iface en5 --port 7910 --node-port 7911
```

`/api/status` with that settings file:

```
device configured: False | endpoint: ':8090'
headline: No device control address is set — sending, receiving, and loopback all still work.
  found: LunaLux (10.0.0.100)      prawnstar.local:7911
  found: bmd_nmos_10-0-0-2:8090    IP-Video-Converter-3x3G.local:8090
```

## 1. The panel, built from what was found

`/api/connections`, with a Demo sender running on this Mac. Nothing in
this list was configured anywhere; both nodes came from mDNS, both names
are what each node answers to `/self`, and every format was read from the
sender's own transport file at the address the sender published.

```
NODE 'LunaLux (10.0.0.100)' | routable: False
   OUT 'LunaLux Demo — 100% colour bars, 1920x1080@60'
       also: 'LunaLux Bench pattern sender on 239.21.10.1:5004' | 1920x1080p60
NODE '2110 IP Video Converter 3x3G' | routable: True
   OUT 'SDI 1'  OUT 'SDI 1/Ancillary'  OUT 'SDI 1/Audio'
   IN  'SDI 1'  IN  'SDI 1/Ancillary'  IN  'SDI 1/Audio'
   OUT 'SDI 2'  OUT 'SDI 2/Ancillary'  OUT 'SDI 2/Audio'
   IN  'SDI 2'  IN  'SDI 2/Ancillary'  IN  'SDI 2/Audio'
   OUT 'SDI 3'  OUT 'SDI 3/Ancillary'  OUT 'SDI 3/Audio'
   IN  'SDI 3'  IN  'SDI 3/Ancillary'  IN  'SDI 3/Audio'
```

Three things in that listing are the brief's requirements, met:

- **Our own node is in the list**, with its sender offered as a source
  like anybody else's, and `routable: False` — it publishes no connection
  API until M6-04 and the panel says so instead of offering a button that
  cannot work. It is not hidden for having an empty receiver list.
- **The converter's senders have no format.** Nothing is plugged into its
  SDI inputs today, so it serves no transport file for any of them; the
  panel shows each with the reason rather than an empty row.
- **Reading order.** The box answers its devices as SDI 3, SDI 1, SDI 2
  and its senders in no order at all.

## 2. Cross-node patch — the case the sprint exists for

Our Demo sender on this Mac onto the converter's SDI 1 receiver. The
request carries four ids the panel read out of the list above; no address
appears in it, and none was typed at any point.

```
POST /api/connections/patch
{"from_node":"LunaLux (10.0.0.100)",
 "sender":"683cab08-b2dd-42ed-b355-7b4a05f147ca",
 "to_node":"bmd_nmos_10-0-0-2:8090",
 "receiver":"15ca603c-a351-5d90-86c0-8d965fe6110b"}

{"ok": true,
 "message": "Patched LunaLux Demo — 100% colour bars, 1920x1080@60 on
             LunaLux (10.0.0.100) to SDI 1 on 2110 IP Video Converter 3x3G.
             It is receiving 239.21.10.1:5004."}
```

That sentence's last clause is read back from the receiver's own `active`
document, not assumed. The panel then showed the route, attributed across
the two nodes:

```
'SDI 1' on '2110 IP Video Converter 3x3G'
    <- 'LunaLux Demo — 100% colour bars, 1920x1080@60 on LunaLux (10.0.0.100)'
    | 239.21.10.1:5004
```

And unpatched, confirmed the same way:

```
POST /api/connections/unpatch
{"ok": true, "message": "Unpatched SDI 1 on 2110 IP Video Converter 3x3G."}
```

**This exercises both client fixes at once, and could not have worked
before either.** Our node serves no IS-05, so its sender's transport file
is reachable only through the `manifest_href` IS-04 publishes — fix 1. The
PATCH went to the address the converter's *device* published in its
`controls` list rather than to one the client built — fix 2. The node also
spells its own address `10.0.0.100` while mDNS resolved it as
`prawnstar.local`, which is why following a published URL connects rather
than comparing spellings.

## 3. The bench was left as it was found

Checked before starting and again after: all three senders and all three
video receivers `master_enable=false`, no receiver pointed at anything.
The copy of Bench the owner already had running on 7810/7811 was not
touched.

Total time with a sender on the network, across both attempts: under a
minute in short bursts, inside the 45-second cap for any single run.

## Deferred: converter-to-converter, and why

> *"On the bench: discover the converter, patch one of its receivers to one
> of its senders, see the route in the panel, unpatch."*

**Not run — it cannot be, in the bench's current state.** All three of the
converter's senders answer

```
404 {"error": "Sender is not configured with a Transport File."}
```

at both their `manifest_href` and their IS-05 `transportfile` location,
with `master_enable` either false or true. That is this box's way of
saying its SDI inputs have no signal: it only describes a stream once it
has one to send (the same behaviour `tests/fixtures/bmd-converter/README.md`
records). With no transport file there is nothing to hand a receiver, and
the panel correctly refuses to offer those senders as sources.

**What it needs: a video source plugged into one of the converter's SDI
inputs.** Then the run is three clicks and needs no code change — the path
is the one section 2 exercised, with a different node at the sending end.
Recorded here rather than held open, per the brief.
