# LunaLux Engine

The core of [LunaLux 2110](https://lunalux-2110.com): an open, cross-platform
suite for sending, receiving, and monitoring SMPTE ST 2110 video over IP —
developed ARM-Mac-first, licensed MIT OR Apache-2.0.

One Cargo workspace, layered bottom-up:

| Crate | What it is |
|-------|-----------|
| `crates/st2110-core` | Pure packet/pixel math: RTP, 2110-20 packetize/depacketize, pgroups. No I/O. |
| `crates/lunalux-sdp` | SDP parse/generate with 2110/IPMX attributes. |
| `crates/lunalux-timebase` | The clock abstraction (system / software PTP / ptp4l) + RTP time mapping. |
| `crates/lunalux-net` | Multicast UDP receive/send, pacing, platform fast paths. |
| `crates/lunalux-stream` | Sessions: streams in ⇄ frames out, multi-stream engine. |
| `crates/lunalux-nmos` | NMOS IS-04/IS-05 node (control plane). |
| `tools/lunalux-probe` | CLI analyzer: pcap/live → stats, PNG frame dumps. |
| `tools/lunalux-pattern` | Test pattern / static image sender. |

## Building

Stable Rust (via [rustup](https://rustup.rs)). Then:

```sh
cargo build            # everything
cargo test             # everything
cargo test -p st2110-core   # one crate
```

## Project docs

Architecture, decisions, goals, interfaces, and roadmap live in the sibling
[`lunalux-meta`](../lunalux-meta/) repo. Start at its README. Contributors
(human or agent): read `CLAUDE.md` here before touching code.

## Status

M0 (skeleton). The crates are real but mostly empty; see
`../lunalux-meta/roadmap/milestones.md` for what lands when.
