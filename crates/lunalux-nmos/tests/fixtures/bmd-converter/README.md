# Recorded NMOS responses — Blackmagic converter

Captured 2026-08-19 (senders) and 2026-08-20 (receivers, M4-05) from the
bench device with plain `curl`, exactly as `scripts/bench-check.sh` talks
to it. They exist so the IS-04/IS-05 client is testable in CI with no
hardware attached (M2-08 Stage A; extended to the receiver half in M4-05).

- Device: Blackmagic Design converter, `Server: BlackmagicDesign`, NMOS at
  `http://10.0.0.2:8090` — IS-04 node API v1.3, IS-05 connection API v1.1.
  It is bidirectional: every SDI channel is both a sender (`Transmit`, SDI
  in → network) and a receiver (`Receive`, network → SDI out) — nine of
  each, video/audio/ancillary per channel, same as the sender list.
- Bench state at sender-capture time: SDI 1 transmitting 1080p60 colour
  bars from the test-pattern generator; SDI 2 and SDI 3 present but
  `master_enable` false.
- Bench state at receiver-capture time: no receiver had ever been patched
  onto anything — `master_enable` false, `multicast_ip` null, `staged`'s
  `destination_port`/`interface_ip` still `"auto"`.

| File | Endpoint |
|---|---|
| `senders.json` | `GET /x-nmos/node/v1.3/senders` |
| `active-sdi{1,2,3}.json` | `GET /x-nmos/connection/v1.1/single/senders/<id>/active` |
| `staged-sdi1.json` | `GET /x-nmos/connection/v1.1/single/senders/<id>/staged` |
| `transportfile-sdi{1,2,3}.sdp` | `GET /x-nmos/connection/v1.1/single/senders/<id>/transportfile` |
| `error-unknown-sender.json` | body of the 404 for a sender or receiver id the device does not have — same generic body either way |
| `receivers.json` | `GET /x-nmos/node/v1.3/receivers` |
| `receiver-active-sdi{1,2}.json` | `GET /x-nmos/connection/v1.1/single/receivers/<id>/active`, idle |
| `receiver-staged-sdi{1,2}.json` | `GET /x-nmos/connection/v1.1/single/receivers/<id>/staged`, idle |

JSON bodies are pretty-printed and key-sorted so a diff is readable; the
SDP files are byte-for-byte what the device returned.

A receiver's transport params use different key names than a sender's for
the same idea: `multicast_ip` where a sender's document says
`destination_ip`. `client.rs`'s `first_receiver_destination` exists because
of that difference — see its doc comment.

Two device behaviours worth keeping in a fixture, because they are the
kind of thing that breaks a client written against the spec alone:

1. **`staged` reports `"auto"` where `active` reports numbers.**
   `staged-sdi1.json` has `"source_port": "auto"`, while `active-sdi1.json`
   has `"source_port": 5004`. A transport-params reader that assumes the
   port is always a JSON number fails on the staged endpoint only.
2. **The nine senders are three channels × video/audio/ancillary**, and the
   only thing distinguishing them is the `description` string: video
   senders are the ones *without* a `/` (`"SDI 1"` vs `"SDI 1/Audio"`).
   That filter is what the bench scripts use and what the client ports.
