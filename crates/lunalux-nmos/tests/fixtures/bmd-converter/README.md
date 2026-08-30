# Recorded NMOS responses — Blackmagic converter

Captured 2026-08-19 (senders), 2026-08-20 (receivers, M4-05) and
2026-08-30 (devices, M6-05) from the bench device with plain `curl`,
exactly as `scripts/bench-check.sh` talks to it. They exist so the IS-04/IS-05 client is testable in CI with no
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
| `transportfile-sdi{1,2,3}.sdp` | the sender's transport file — captured 2026-08-19 from `GET /x-nmos/connection/v1.1/single/senders/<id>/transportfile`, and served in the tests at the `manifest_href` the same capture's `senders.json` publishes (see §3 below) |
| `error-unknown-sender.json` | body of the 404 for a sender or receiver id the device does not have — same generic body either way |
| `receivers.json` | `GET /x-nmos/node/v1.3/receivers` |
| `receiver-active-sdi{1,2}.json` | `GET /x-nmos/connection/v1.1/single/receivers/<id>/active`, idle |
| `receiver-staged-sdi{1,2}.json` | `GET /x-nmos/connection/v1.1/single/receivers/<id>/staged`, idle |
| `devices.json` | `GET /x-nmos/node/v1.3/devices` |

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
3. **The transport file has two addresses on this box, and only one of
   them is IS-04's answer.** Each sender publishes a
   `manifest_href` of `http://10.0.0.2:8090/x-manifest/senders/<id>/manifest`,
   and the box *also* serves the same document at the IS-05
   `…/transportfile` location this client used to build for itself. Having
   both is why the guess went unnoticed for four milestones (M6-02's
   SESSION-NOTES found it; M6-05 fixed it), and it is why
   `recorded_device.rs` records the **published** address only: a client
   that goes back to guessing must fail the fixture rather than pass by
   luck.

   What was verified, and when: the `manifest_href` values are from the
   2026-08-19 `senders.json` capture. On 2026-08-30 both locations were
   asked for all three senders and answered *identically* — 404 with
   `"Sender is not configured with a Transport File."`, because the bench's
   SDI inputs had no signal that day, so the box had no transport file to
   serve at either. The recorded SDP bodies are the 2026-08-19 ones from
   the IS-05 location. A byte-for-byte comparison of the two locations
   while a sender is live has **not** been made.

## `devices.json` — where IS-05 actually is (M6-05)

Three devices, one per SDI channel, each listing the same three controls:
`manifest-base/v1.0`, `sr-ctrl/v1.0` and `sr-ctrl/v1.1`. That list is the
device's own statement of where its Connection API is and which versions it
serves, and since M6-05 the client reads it instead of assuming
`/x-nmos/connection/v1.1` (M6-03's SESSION-NOTES, note 4). The answer for
this box is the same URL the client used to assume — which is the point:
the fixture proves it is now *read*, and the hardware path is unchanged.

`../lunalux-node/devices.json` is the contrasting capture, taken the same
day from LunaLux's own node: one device with `"controls": []`, because
IS-05 on our side arrives with M6-04. It is what pins the refusal.
