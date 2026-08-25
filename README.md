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
| `crates/lunalux-nmos` | NMOS IS-04/IS-05: the controller-side client today, the node half at M6. |
| `crates/lunalux-pcap` | Classic pcap reading + fixture-replay `PacketSource`s. Dev/tool concern, not engine-core — apps must not need it. |
| `tools/lunalux-bench` | LunaLux Bench: the local web app that runs the hardware bench. |
| `tools/lunalux-probe` | CLI analyzer: pcap/live → stats, PNG frame dumps. |
| `tools/lunalux-pattern` | Test pattern / static image sender. |
| `tools/lunalux-timelab` | Rerunnable measurements of macOS clock, timer and socket-timestamp behaviour. |
| `tools/lunalux-viewer-dev` | Dev viewer: one or more streams in a window, pgroups → RGB on the GPU. |

Plus one directory that belongs to no crate:

| Directory | What it is |
|-----------|-----------|
| `shaders/` | The shared WGSL library (ADR 0004): GPU pixel-format conversion, written once and reused by every consumer, validated against the CPU reference in `st2110-core`. |

## Receiving several streams: one process, not several

On macOS every process that receives packets opens its own BPF capture
tap (ADR 0012), and a tap costs the kernel work on **every packet the
interface carries**, not only the ones that tap asked for. Two taps is
therefore not twice one stream's cost — it is twice the cost of *all*
the traffic on the wire.

So the rule for every tool here, and for anything built on
`lunalux-stream`:

- **Within a process, receive many streams with `Engine::add_receivers`.**
  One RX thread, one tap, N flows demuxed in userspace by `FlowId`. Each
  session still has its own frame pool, delivery queue and counters.
  `Engine::add_receiver` is for a single stream, or for one that must be
  isolated down to the RX thread.
- **Across processes there is no sharing, and nothing in this repo can
  add it.** Three `viewer-dev` processes are three taps; so are a
  `viewer-dev` and a `probe live` side by side. Watching three streams
  means one `viewer-dev` with three `--sdp` flags, and Bench's Watch
  button opens one window for however many channels are being watched
  (M4-14).

Measured on the bench at three 1080p60 flows: one tap and three taps are
indistinguishable today (0.10% and 0.09% loss) now that M4-10 batches BPF
reads — but three *processes* damaged 85% of frames where one process
damaged 0.9%. Consolidating is what matters; see
`fixtures/validation/m4-14-multiview/`.

Whether a shared receive daemon should lift the cross-process limit for
genuinely separate applications is open, and would need an ADR.

## Building

Stable Rust (via [rustup](https://rustup.rs)). Then:

```sh
cargo build            # everything
cargo test             # everything
cargo test -p st2110-core   # one crate
```

The GPU tests (`tools/lunalux-viewer-dev`) need a wgpu adapter — Metal on
macOS, Vulkan or DX12 elsewhere. Where there is none they skip with a
message saying the shader was **not** validated in that run, rather than
passing quietly.

## Project docs

Architecture, decisions, goals, interfaces, and roadmap live in the sibling
[`lunalux-meta`](../lunalux-meta/) repo. Start at its README. Contributors
(human or agent): read `CLAUDE.md` here before touching code.

## Status

M0 (skeleton). The crates are real but mostly empty; see
`../lunalux-meta/roadmap/milestones.md` for what lands when.
