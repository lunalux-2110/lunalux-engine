# M6-03 acceptance: nothing typed, everything found

2026-08-30, on the owner's Mac (MacBook Air, macOS 26.6, branch
`task/M6-03-discovery`). The M6-03 brief expected an offline session —
`dns-sd -R` fakes standing in for the converter, the hardware check
deferred to a bench day. **The converter turned out to be on the network
and answering**, so this is the real acceptance rather than the stand-in,
with a `dns-sd -R` fake used as well for the plug/unplug half.

The bench was started on its own ports (7820/7821) beside the copy already
running on this machine, with a settings file that had never been written:
no device address, no node label, nothing about any of the machines below.

```
$ lunalux-bench --config <fresh file> --port 7820 --node-port 7821
LunaLux Bench
  settings  …/config.toml (new — check them on the page)
  device    not set yet — name one in Settings
  interface en0
  results   fixtures/validation
  nmos node port 7821 — advertised as "LunaLux (192.168.1.145)"

  open http://127.0.0.1:7820
```

## 1. What `/api/status` showed, with nothing configured

```
supported=True message=None
- 'LunaLux (192.168.1.145)' at prawnstar.local:7821  api=v1.3 of ['v1.3']
    ifaces=3 self=True  reachable=True senders=0 receivers=0 counters=True
- 'bmd_nmos_10-0-0-2:8090'  at IP-Video-Converter-3x3G.local:8090
    api=v1.3 of ['v1.0','v1.1','v1.2','v1.3']
    ifaces=1 self=False reachable=True senders=9 receivers=9 counters=True
    :: 9 outputs, 9 inputs
```

Four criteria in one listing:

- **The converter, with no address configured** — name, host, port and the
  four API versions it offers, read from its advertisement.
- **The existing client, pointed at a discovered node, lists its 9 senders
  and 9 receivers.** Unchanged client (M2-08), unchanged hardware; only
  where the address came from is new.
- **A second node beside it** — this machine's own, advertised by the same
  build, marked `self` so it does not read as a stranger.
- **`ifaces=3` on one line, not three lines.** This Mac sees its own node
  on three interfaces; it is listed once. The converter is on one.

The version spoken is `v1.3` for both, picked as the highest each node's
`api_ver` and this client have in common — not the constant M2-08 compiled
in.

## 2. Plugging one in

```
$ dns-sd -R "fake converter" _nmos-node._tcp local 8099 \
      txtvers=1 api_proto=http api_auth=false api_ver=v1.2,v1.3 \
      ver_slf=0 ver_snd=3
```

Six seconds later, a third row:

```
- 'fake converter' at prawnstar.local:8099 api=v1.3 of ['v1.2','v1.3']
    ifaces=3 self=False reachable=False senders=None receivers=None
    counters=True
    :: cannot reach the video device at prawnstar.local:8099 — Check that
       the device is powered on and its network cable is plugged in, then
       check that prawnstar.local:8099 is the right address for it.
```

Found, resolved, version picked from its TXT record — and honest about the
fact that nothing answers on that port, because a `dns-sd -R` advertises a
service without serving one. An announcement is not a device.

## 3. Unplugging it

`kill` on the `dns-sd -R`, six seconds later:

```
- 'LunaLux (192.168.1.145)' …
- 'bmd_nmos_10-0-0-2:8090' …
```

Gone, and the other two untouched.

## What this did not cover

- **IS-05 through a discovered node.** Patching is unchanged and still
  driven from the configured device address; pointing the connection API
  at a discovered node is M6-05's business.
- **A second *machine*.** The second and third nodes here are on this Mac.
  Two Macs (or the second converter, on order) is the same code path — one
  instance name, one entry — but it has not been run.
- **A node advertising `api_proto=https`.** Refused with a sentence rather
  than attempted (`NmosError::UnsupportedApiProtocol`), tested in
  `crates/lunalux-nmos/src/discovery.rs`, never seen on real hardware.

Total time on the network: about 20 seconds, inside the project's 45-second
cap.
