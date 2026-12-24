# M4-05 — NMOS receiver patching: the M4 milestone demo

Session 2026-08-20, branch `task/M4-05-nmos-receiver-patch`. Task brief:
`../../../../lunalux-meta/workflow/task-briefs/archive/M4-05-nmos-receiver-patch.md`.

## Bench

Blackmagic 2110 IP Converter 3x3G at `10.0.0.2:8090` (the same bidirectional
box M2-08/M2-HW-01 used), direct Cat6a to `en5` (`10.0.0.100`) on this Mac.
Reachable and answering NMOS throughout this session.

## What was demonstrated

Both runs below drove the box through the code this brief adds — nothing
here was patched by hand with curl:

```
lunalux-pattern bars --size 1920x1080 --rate 60 --dest 239.20.20.1:6000 \
    --iface en5 --duration 20 --sdp-out pattern.sdp

lunalux-bench --results <dir> --port 7811 &

curl -X POST http://127.0.0.1:7811/api/receiver \
    -d '{"channel":"SDI 1","sdp_path":"pattern.sdp","on":true}'
```

`lunalux-bench`'s new `/api/receiver` route (`app.rs::patch_receiver`) calls
straight into `lunalux_nmos::NmosClient::patch_receiver`, which is the
brief's deliverable. The box's `receiver-active-post-patch.json` — fetched
from `GET /x-nmos/connection/v1.1/single/receivers/<SDI 1 receiver
id>/active` right after the patch — is the third-party interop evidence the
milestone is for: `master_enable: true`, and `transport_params` the box
resolved *itself* from the SDP this session's code sent it —
`multicast_ip: "239.20.20.1"`, `destination_port: 6000` — matching
`pattern.sdp`'s `m=video 6000` / `c=IN IP4 239.20.20.1`. That is the box's
own account of our stream, not this session's.

Disconnecting through the same route (`{"on": false}`) afterwards read back
`master_enable: false` — the paired-activation disable path also works
through the code, not just in the recorded-fixture tests.

## Gap against the acceptance criterion

The brief's acceptance is "the box outputs our picture on SDI to a
monitor." **That physical half was not confirmed this session** — there is
no monitor on this bench seat and no way for this session to look at one.
What was confirmed is everything upstream of the SDI output: the box's own
IS-05 `active` document shows it enabled and resolved to our exact
multicast group, port, and SDP — on this hardware (M2-08, M2-HW-01) that
state is what drives the SDI output, but a person standing at the box with
a monitor still needs to look and say so. Flagging this rather than
treating the API-level evidence as if it were the picture check the brief
actually asked for.

## Discovery during this session: `transport_params` does not work here

The first implementation computed `transport_params` (`multicast_ip`,
`destination_port`, `interface_ip`, `source_ip`) directly from the parsed
SDP and PATCHed that. The box refused every combination tried —
`interface_ip: "auto"` and the box's own address, `source_ip: null`,
`"auto"`, and `"0.0.0.0"` — the last with `setRxPeerSDP Failed: SDP
parsing`, not a validation error naming a bad field. Sending the SDP itself
as `transport_file: {type: "application/sdp", data: <sdp>}` and leaving
`transport_params` out entirely is what the box accepts; it resolves its
own transport params from the SDP, which is what
`receiver-active-post-patch.json` shows. `client.rs`'s `patch_receiver` doc
comment carries this; `crates/lunalux-nmos/tests/fixtures/bmd-converter/`
has the idle-state fixtures plus one patched-state fixture
(`receiver-active-sdi1-patched.json`) captured from this same session for
the recorded-response tests.

## Files

| file | what it is |
|---|---|
| `pattern.sdp` | what `lunalux-pattern --sdp-out` wrote — the transport file `patch_receiver` sent the box |
| `pattern-sender.log` | `lunalux-pattern`'s JSON stats lines while it sent |
| `receivers-pre-patch.json` | `GET .../receivers` before patching — the nine receivers this box advertises (three channels × video/audio/ancillary), proving the receiver half existed to be listed and patched |
| `receiver-active-post-patch.json` | `GET .../receivers/<SDI 1>/active` right after the patch — the interop evidence |

Bench occupied for two short runs (~20 s of active traffic each, well under
the 45 s cap), plus the curl probing above that found the working PATCH
shape — no sustained soak, nothing beyond what verifying this brief's
acceptance needed.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-20-m4-05/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-20-m4-05/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-20-m4-05/`.*
