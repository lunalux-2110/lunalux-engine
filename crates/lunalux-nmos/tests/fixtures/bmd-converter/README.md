# Recorded NMOS responses — Blackmagic converter

Captured 2026-08-19 from the bench device with plain `curl`, exactly as
`scripts/bench-check.sh` talks to it. They exist so the IS-04/IS-05 client
is testable in CI with no hardware attached (M2-08 Stage A).

- Device: Blackmagic Design converter, `Server: BlackmagicDesign`, NMOS at
  `http://10.0.0.2:8090` — IS-04 node API v1.3, IS-05 connection API v1.1.
- Bench state at capture time: SDI 1 transmitting 1080p60 colour bars from
  the test-pattern generator; SDI 2 and SDI 3 present but `master_enable`
  false.

| File | Endpoint |
|---|---|
| `senders.json` | `GET /x-nmos/node/v1.3/senders` |
| `active-sdi{1,2,3}.json` | `GET /x-nmos/connection/v1.1/single/senders/<id>/active` |
| `staged-sdi1.json` | `GET /x-nmos/connection/v1.1/single/senders/<id>/staged` |
| `transportfile-sdi{1,2,3}.sdp` | `GET /x-nmos/connection/v1.1/single/senders/<id>/transportfile` |
| `error-unknown-sender.json` | body of the 404 for a sender id the device does not have |

JSON bodies are pretty-printed and key-sorted so a diff is readable; the
SDP files are byte-for-byte what the device returned.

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
