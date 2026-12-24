# How LunaLux fits together

## The words

| Word | Means |
|---|---|
| **Engine** | The one LunaLux process on each machine (`lunalux`). On screen it is just "LunaLux". It holds the clock, the NMOS node and every node on the machine |
| **LunaLux Settings** | The page the engine serves. One page for this machine and every other engine on the network |
| **Node** | One thing that sends or receives: a pattern row, a Viewer window, a wall and its tiles, an OBS source or output |
| **Apps** | LunaLux Viewer, Multiview and Sender. Opening one asks the engine for a node, and shows it |
| **Codec plugin** | A library the engine loads to compress and decompress ST 2110-22. PyroWave is the first |
| **The library** | This repository's Rust crates, which the engine, the apps and the OBS plugin are built from |

## One machine

```
                 any NMOS controller            other LunaLux machines
                        │ IS-04 / IS-05                 │ /api/v1 + site token
                        ▼                               ▼
 ┌──────────────────── engine (lunalux) ──────────────────────────────┐
 │  NMOS node        Settings page + /api/v1        PTP follower       │
 │  (IS-04, IS-05)   (127.0.0.1:7810, network door)  (shared clock)    │
 │        ▲                                               │            │
 │        │ node service (loopback only)                  │ time       │
 └────────┼───────────────────────────────────────────────┼────────────┘
          │ registers                                     ▼
   ┌──────┴──────┬──────────────┬───────────────┬──────────────────┐
   │ pattern rows│ Viewer       │ Multiview     │ OBS plugin       │
   │ (senders)   │ (windows)    │ (walls, tiles,│ (source, output) │
   │             │              │  re-sends)    │  via the C ABI   │
   └──────┬──────┴──────┬───────┴───────┬───────┴────────┬─────────┘
          │             │               │                │
          ▼             ▼               ▼                ▼
       lunalux-stream: sessions, frames in and out, N at a time
          │                     │                          │
          ▼                     ▼                          ▼
       lunalux-net:          codec host ──► codec plugin (PyroWave)
       paced send,           (2110-22)        Metal on Mac, Vulkan on Linux
       batched receive
          │
          ▼
       media network: multicast ST 2110-20 / -22 / -30
```

- **The engine owns the nodes.** It creates them, names them, keeps them in the settings, and brings every one back when it restarts.
- **Apps are requests.** Opening LunaLux Viewer asks the engine for a window. Closing it takes the window off NMOS but keeps its name and its route for next time.
- **One NMOS node per machine.** Apps and the OBS plugin register their senders and receivers with it, over a loopback-only service. A controller sees one tidy node per machine.
- **One clock per machine.** The engine's PTP follower publishes its time in shared memory. Every process on the machine reads the same clock.

## Many machines

Every engine finds the others by DNS-SD, or through an NMOS registry when there is one.
Settings on any machine lists them all, and can open any machine's pages through its own engine.
The browser only ever talks to its own engine. That engine forwards, with the site token, to the other's network door.

Routing for a whole site is moving into its own app, LunaLux NMOS Router.
It will route any IS-04/IS-05 device, not only LunaLux.
Until then, each engine's Connections page does it.

## The media path

**Sending.** A producer fills a frame; the engine packs it and paces it onto the wire.
A pattern, a wall's re-send and the OBS output are all producers on the same API.
Pacing follows ST 2110-21 against the machine's clock, which is PTP when it is locked.
Packets are standard size (UDP datagrams of at most 1,460 bytes) by default.
Large packets (8,000-byte payloads) are a per-sender option, for LunaLux receivers on a jumbo network.

**Receiving.** On a Mac, the engine reads packets through a BPF tap, above a kernel limit the ordinary socket path hits.
On Linux, it uses one reader thread per flow, on CPUs kept free of the network card's interrupts.
One process can receive many streams through one tap; this is why a wall is one process, not one per tile.

**Pictures.** Received frames are unpacked on the GPU (Metal on a Mac, Vulkan on Linux) and composed into one surface per window.
A tile with no usable signal goes black at once and says NO SIGNAL. It never freezes on its last picture.

**Compression.** The engine contains no codec.
It implements ST 2110-22's framing and signalling, which are open, and loads codecs as plugins through a small C ABI.
PyroWave rides a private SDP mapping (`video/pyrowave`), so it is LunaLux-to-LunaLux only, like large packets.
A controller never offers a compressed or large-packet stream to a receiver that has not said it can take it.

## Design rules

These are recorded as decisions by the maintainers. In short:

- Manual paths are permanent. A typed address or a pasted SDP is as first-class as NMOS.
- Names lead with the machine's host name: `studio-mac · Pattern 1`.
- A multicast group belongs to a sender, chosen when the sender is made, and checked against the whole network.
- Standard-size packets by default. Anything only LunaLux can receive is opt-in and refused where it cannot work.
- A machine's limits are envelopes to measure and publish, never counts to enforce.
- The hot paths (send, receive, reassembly) do no locking and no allocation per packet.

## The crates

| Crate | What it is |
|---|---|
| `st2110-core` | Packet and pixel math: RTP, 2110-20 packing, pixel groups. No I/O |
| `lunalux-sdp` | SDP parsing and writing, with ST 2110 and IPMX attributes |
| `lunalux-timebase` | The clock abstraction: what time it is, and how good that answer is |
| `lunalux-ptp` | A follower-only PTP (IEEE 1588, ST 2059-2) client |
| `lunalux-ptp-clock` | The shared-memory clock every LunaLux process reads |
| `lunalux-net` | Multicast send and receive at ST 2110 rates: pacing, batching, BPF on macOS |
| `lunalux-stream` | Sessions: streams into frames and back, N at a time |
| `lunalux-surface` | GPU-shareable images: IOSurface on macOS, dma-buf on Linux |
| `lunalux-view` | The window: GPU unpacking, composition, wall layouts |
| `lunalux-codec-host` | Loads codec plugins through the C ABI |
| `lunalux-codec-null` | A codec that copies bytes; the ABI's conformance fixture |
| `lunalux-nmos` | The NMOS controller side: IS-04 discovery, IS-05 patching, DNS-SD |
| `lunalux-nmos-node` | LunaLux's own IS-04 Node API and IS-05 Connection API |
| `lunalux-nmos-registry` | An IS-04 registry, for a site that has none |
| `lunalux-node-service` | The loopback service apps use to put resources on this machine's node |
| `lunalux-config` | The settings file: interface, groups, registry, where results go |
| `lunalux-ffi` | The C ABI the OBS plugin uses |
| `lunalux-log` | A run's diagnostics as one JSON Lines file |
| `lunalux-pcap` | pcap reading and replay, for tools and tests |
| `lunalux-ports` | Free local ports for tests, without racing the kernel |

| Tool | What it is |
|---|---|
| `tools/lunalux-bench` | The engine (`lunalux`) and the Settings page |
| `tools/lunalux-multiview` | LunaLux Multiview: walls |
| `tools/lunalux-viewer-dev` | The Viewer's window process |
| `tools/lunalux-pattern` | Test patterns, images and tones, as a command |
| `tools/lunalux-probe` | Analyse a stream, live or from a pcap; dump frames to PNG |
| `tools/lunalux-ptpwatch` | How well the PTP follower locks to the house clock |
| `tools/lunalux-timelab` | Measurements of the operating system's clocks and timers |

`shaders/` holds the WGSL pixel-format conversions every window shares, checked against `st2110-core`.
