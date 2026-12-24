# OBS integration reconnaissance — the licence, the seam, and which half to build

*Machine names: see `docs/bench.md`.*

Task: **O-01** · Date: **2026-09-12** · Status: **findings, no plugin
code**

The sibling of `research/ptp-recon.md`, and written to the same standard:
everything below was either read in a primary source and cited, or
measured on this machine by a throwaway spike that does not ship. It
answers O-01's four questions and proposes a shape for the O series. It
**does not** pre-empt an ADR, and it changes no contract.

## Setup

| | |
|---|---|
| Host | `prawnstar`, Mac14,2 (Apple M2, 8 logical), macOS 26.6 |
| Engine | `lunalux-engine` @ `task/O-01-obs-recon`, off `main` |
| Spikes | two throwaway crates in the session scratchpad — a conversion bench and a `cdylib` + C driver. **Neither is committed and neither is in the workspace**; both are reproduced in full below |
| Primary sources | OBS forum IP policy, `libobs` headers and sources at `master`, FSF/ASF licence statements — all linked inline |

The spike's release build used the workspace's own `st2110-core`,
`lunalux-stream`, `lunalux-net`, `lunalux-sdp` and `lunalux-timebase`
crates by path, unmodified. **Nothing in the workspace was touched by this
session.** One disclosure: the working tree this branch was cut from
already carried M5-01a's uncommitted audio work, including the
genericization of `queue.rs` over the carried frame type. That change is a
type parameter and a default, with no change to eviction or wakeup
semantics, so the numbers below are unaffected — but they were taken
against that tree, not against `main`'s `b8f8dbc` exactly.

---

## The short version

1. **GPL: the plugin must be GPL; the engine stays permissive; ADR 0003
   was right.** The one thing ADR 0003 does not say, and must: the plugin
   consumes our crates under the **MIT** arm of `MIT OR Apache-2.0`,
   because **Apache-2.0 is not GPLv2-compatible**. This is a one-line
   note, and getting it wrong would be a licence defect shipped in a
   binary.
2. **FFI: yes, demonstrated.** A plain C program opened a real sender
   through a hand-written C ABI, filled pooled frames in place, and sent
   **60 frames / 259 202 packets / 316 MB at 1080p60 with 0 late packets
   and 0 missed boundaries**. A second C program ran sender *and*
   receiver over a multicast loopback and got its frames back with **0
   incomplete**. The `acquire()`/`submit()` seam crosses cleanly and its
   two failure modes map exactly onto what an OBS callback needs.
3. **Neither direction needs a colour-space conversion.** Every OBS mixer
   format except one is YCbCr, and so is our wire format. The work is a
   *repack* — bit depth and chroma siting — and it costs **1.0 % of one
   core at 1080p60** and **4.9 % at 2160p60**. No GPU, no readback, no
   `wgpu` device inside OBS.
4. **Build the source (2110 → OBS) first.** It is roughly **a week**
   against roughly **three to four** for the output, it needs no audio
   and no M5-01, and its entire configuration is an SDP string we already
   parse. It also derisks signing, packaging and the OBS version matrix
   with the smaller of the two.

Nothing found here argues against doing the plugin. The GPL question,
which had veto power, resolves cleanly and cheaply.

---

## 1. The GPL question

### What OBS actually requires

OBS Studio's `COPYING` is the **GNU GPL version 2**, and its source files
carry "or later" grants (e.g. `libobs/media-io/video-io.h`). The
project's own policy statement is unambiguous, and it is the citation to
use rather than folklore — from the
[Forum Resource and IP Policy](https://obsproject.com/forum/threads/forum-resource-and-ip-policy.178569/):

> "Any proper plugin that links with OBS Studio is subject to the GPL
> v2.0+ that we license OBS Studio under. This means that a plugin must
> have the source code available in compliance with the license."
>
> "A resource that is an OBS Studio plugin must, by definition, be
> compliant with the GPL license OBS uses."
>
> "A public repository that is kept up to date is the simplest way to
> achieve this, and is the preferred method."

The [official plugin template](https://github.com/obsproject/obs-plugintemplate)
ships **GPLv2** as its `LICENSE`, which is the project telling plugin
authors what it expects by supplying the default.

So: **the plugin is GPL. There is no version of this where it is not**,
short of not linking libobs at all.

### Does "out-of-process" change anything? No — and it costs a copy

The out-of-process idea (a helper daemon, a socket, and a thin plugin)
does not remove the GPL obligation, it only moves it. *Something* still
has to be an `obs-module` linked against libobs, and that something is
still a plugin under the policy above. All the arrangement buys is that
the code on the far side of the socket is unambiguously not a derivative
work — which we do not need, because the code on the far side is
permissive by our own choice and is GPL-compatible either way.

What it would cost is concrete: a full frame across an IPC boundary in
each direction (5.18 MB at 1080p, 24.9 MB at 2160p, 60 times a second),
plus a second process to install, supervise, permission and explain.
**Recommendation: link in-process. The out-of-process design solves a
problem we do not have.**

### The arrangement, and the one detail ADR 0003 is missing

ADR 0003 already decided the shape — permissive engine, GPLv2
`lunalux-obs` in its own repo, copyleft boundary as a repo boundary — and
nothing found here disturbs it. Two things should be written down beside
it:

**(a) The plugin takes the MIT arm, explicitly.** The engine is
`MIT OR Apache-2.0`. That is a choice offered to the consumer, and the
consumer here must choose MIT, because **Apache-2.0 is not compatible
with GPLv2**. The ASF says so itself, on
[Apache License v2.0 and GPL Compatibility](https://www.apache.org/licenses/GPL-compatibility.html):

> "Despite our best efforts, the FSF has never considered the Apache
> License to be compatible with GPL version 2, citing the patent
> termination and indemnification provisions as restrictions not present
> in the older GPL license."

and, for GPLv3:

> "the FSF considers the Apache License, Version 2.0 to be a free
> software license, compatible with version 3 of the GPL. … Apache 2
> software can therefore be included in GPLv3 projects".

MIT (Expat) is GPL-compatible with every GPL version, so the MIT arm
makes this a non-issue in one line. Belt and braces: **license the plugin
GPLv2-or-later and record in its README/NOTICE that the LunaLux crates
are taken under MIT.** Under "or later" even the Apache arm would work
(via GPLv3), but there is no reason to lean on that.

**(b) The whole linked closure is clean, checked rather than assumed.**
`cargo tree -p lunalux-stream --edges normal` on this branch:

| crate | licence |
|---|---|
| `st2110-core`, `lunalux-sdp`, `lunalux-net`, `lunalux-timebase`, `lunalux-stream` | MIT OR Apache-2.0 |
| `libc` 0.2.189 | MIT OR Apache-2.0 |
| `socket2` 0.6.5 | MIT OR Apache-2.0 |
| `thiserror` 2.0.20 (+ `thiserror-impl`) | MIT OR Apache-2.0 |
| `proc-macro2`, `quote`, `syn`, `unicode-ident` | MIT OR Apache-2.0 (`unicode-ident` also `Unicode-3.0`; build-time proc-macro only, not linked into the artifact) |

Seven third-party crates, no copyleft, every one of them offering an MIT
arm. ADR 0003's dependency policy is doing its job, and the sender/receiver
closure is small enough that this table can simply be re-run at plugin
release time.

### What the GPL does and does not cost us

- **Cost: the plugin's source must be public.** It already would be.
  Zero.
- **Cost: a vendor cannot put the *plugin* in a proprietary product.**
  They can put the *engine* in one. That is exactly the line ADR 0003
  drew on purpose, and it is the line the manifesto's "be what NDI was"
  goal wants.
- **Not a cost: the GPL does not reach back into `lunalux-engine`.**
  Distributing a GPL work that links an MIT work imposes nothing on the
  MIT work. The direction of travel is one-way, and the repo boundary
  keeps it visibly so.
- **One thing to not do**: do not bundle OBS Studio itself with the
  plugin's installer.

**Verdict: GPL does not veto the plugin. It costs us a repo boundary we
already planned, a licence header, and one sentence about the MIT arm.**

---

## 2. Can the engine be consumed from a C `obs-module`?

**Yes. This was not reasoned about, it was run.**

### What the spike did

A `cdylib` exposing a hand-written C ABI over `Engine`/`Sender`/
`FrameReceiver`, and two C programs against it, compiled with `cc -O2`
and knowing nothing about Rust:

```
$ ./obs_shim lo0
C shim: sender up, frame_bytes = 5184000 (expected 5184000)
C shim: first SDP line across FFI: v=0
C shim: 1.25s — submitted 60, backpressure 0, evicted 0
C shim: engine reports frames_sent=60 packets_sent=259202 bytes=316224136 late=0 missed_boundaries=0
C shim: NV12->wire in C = 0.220 ms/frame
C shim: torn down cleanly
```

```
$ ./obs_loop lo0
output-plugin side: sender up on lo0, 5184000 bytes/frame
source-plugin side: receiver from the sender's own SDP -> rc=0
sent 45 frames, received 36 (0 incomplete, 8 skipped by newest-wins)
NV12 -> wire   (output side): 0.302 ms/frame
wire -> I210   (source side): 0.654 ms/frame
both handles freed, engine shut down cleanly
```

The second run is the whole story in one process: C fills pooled frames,
the Rust sender packetizes and paces them onto a real socket, the Rust
receiver reassembles them, and C reads them back out and converts them
into the format OBS wants. 44 of 45 frames accounted for (36 delivered +
8 collapsed by newest-wins; one was in flight at teardown), **zero
incomplete**. Both handle types freed, engine shut down clean, no leak of
pool buffers.

### The C ABI surface, as sketched

Small, and smaller than expected — because two existing design choices do
most of the work. `ReceiverConfig::from_stream_description` means the
receiver's *entire* configuration is an SDP string, which is exactly what
an OBS properties panel holds. And `Sender::acquire`/`submit` is already
a producer-agnostic seam (app-family invariant 2), so nothing had to be
added to the engine to make a C producer work.

```c
/* ---- lifecycle ---- */
LlEngine *lunalux_engine_new(void);
void      lunalux_engine_free(LlEngine *);

/* ---- OBS -> 2110 (output plugin) ---- */
typedef struct {                      /* flat, repr(C); what cbindgen emits */
    const char *dest_ip; uint16_t dest_port; const char *iface;
    uint32_t width, height, fps_num, fps_den;
    uint8_t payload_type; uint32_t ttl; bool multicast_loop;
} LlSenderConfig;

int    lunalux_sender_open(LlEngine *, const LlSenderConfig *, LlSender **);
size_t lunalux_sender_frame_bytes(const LlSender *);
char  *lunalux_sender_sdp(const LlSender *);      /* + lunalux_string_free  */
int    lunalux_sender_stats(const LlSender *, LlSenderStats *);
void   lunalux_sender_free(LlSender *);

/* the seam itself */
typedef struct { uint8_t *data; size_t len; void *token; } LlFrame;
int  lunalux_sender_acquire(LlSender *, LlFrame *);   /* !=0 => backpressure */
int  lunalux_sender_submit (LlSender *, LlFrame *);   /* consumes the token  */
void lunalux_frame_release (LlFrame *);               /* bailed out mid-fill */

/* ---- 2110 -> OBS (source plugin) ---- */
typedef struct {
    const uint8_t *data; size_t len;
    uint32_t width, height, rtp_time;
    int incomplete; uint32_t missing_packets; uint64_t index;
    void *token;
} LlVideoFrame;

int  lunalux_receiver_open_sdp(LlEngine *, const char *sdp,
                               const char *iface, LlReceiver **);
int  lunalux_receiver_try_recv       (LlReceiver *, LlVideoFrame *);
int  lunalux_receiver_try_recv_latest(LlReceiver *, LlVideoFrame *, size_t *skipped);
void lunalux_video_frame_release(LlVideoFrame *);
void lunalux_receiver_free(LlReceiver *);
```

That is the whole thing. About 20 entry points and four `repr(C)` structs
for both plugins.

### Why it crosses cleanly — the three properties that matter

**(a) Ownership has an obvious C shape.** `FrameBuf` is `PoolBuf`, whose
`Drop` returns the buffer to the pool. That cannot be handed to C by
value, so `acquire` parks it behind a `Box::into_raw` **token** and gives
C a `(data, len)` window into it; `submit` takes the token back and
consumes it, `release` drops it. C never sees a Rust layout, and the pool
cannot leak unless C loses a token — which is the same contract as
`malloc`/`free` and is the one thing the plugin's review must check.

**(b) Both failure modes are already the ones OBS needs.** `acquire()`
returning `None` is *backpressure, not loss* — an OBS raw-video callback
that gets it simply drops that frame and returns, which is correct and
costs nothing. `submit()` **never blocks and never fails**; it is
newest-wins, and reports `EvictedOldest` when the producer outruns the
media clock. That property is load-bearing: OBS's raw video callback runs
on the video thread, and a plugin that blocks there stalls OBS's whole
pipeline. We cannot block there, by construction.

**(c) Panics stop at the boundary.** Every entry point in the spike is
wrapped in `catch_unwind`; unwinding into C is undefined behaviour. This
is mechanical but must be in the brief, because it is the kind of thing
that is easy to leave off the twentieth function.

### Three things that do *not* cross cleanly yet — for the architect

None is a blocker; all three want a decision before O-02 writes code.

1. **`Engine` needs interior locking for a plugin.** `add_sender` /
   `add_receiver` / `stop_session` take `&mut self`, and OBS will call
   from at least the UI thread and the video thread. The spike serialised
   by construction (one C thread). A real plugin needs a `Mutex<Engine>`
   inside the handle — **and that belongs on the FFI side, not in
   `lunalux-stream`**, so the engine's single-threaded-control-plane
   contract is not changed to suit one consumer.
2. **Errors collapse to an `int`, and they must not.** The spike returns
   `LL_ERR_CONFIG` for everything from a bad geometry to a missing
   interface. OBS should log *why* a sender would not start — that is the
   whole operator experience when someone types the wrong NIC name. The
   ABI wants a `lunalux_last_error()` returning a thread-local string,
   which is the standard C shape and costs one `RefCell<String>`.
3. **There is no way to repeat a frame without copying it.** `submit`
   consumes the buffer, so filling a grid slot with the previous picture
   (see §4) means the plugin keeps its own converted copy and `memcpy`s
   it into a fresh `acquire()` — 5.18 MB at 1080p, ~0.05 ms, cheap but
   silly. A `lunalux_sender_resubmit_last()` would remove it. Worth
   considering; not worth blocking on.

A fourth, smaller note: `acquire` costs one `Box` allocation per frame
for the token (120/s for a sender-plus-source plugin — noise). A
fixed-size slot table indexed by a `u32` token removes it if anyone ever
cares. Recorded so it is not re-discovered.

### On `cbindgen`, and on the Rust-plugin alternative

The spike's header was written by hand to keep the shape honest;
`cbindgen` generates exactly this from `#[repr(C)]` + `#[no_mangle] extern
"C"`, and the opaque-token pattern is precisely what it expects for types
it cannot see through. No obstacle.

**The "write the whole plugin in Rust" alternative was checked and is
not recommended.** [`obs-wrapper`](https://crates.io/crates/obs-wrapper)
is the only real candidate: it is **GPL-2.0** (so it does not change the
licensing story at all), its last release is **0.4.1 from September
2022**, downloads are in the hundreds, and it wraps *sources, filters and
effects* — **not outputs**, which is half of what we want. Betting the
plugin on an unmaintained wrapper to avoid writing ~300 lines of C is a
bad trade. C against `obs-module.h`, driving Rust over a C ABI, is the
boring choice and the right one.

---

## 3. Pixel formats — the finding that makes this cheap

### OBS's formats, from the source and not from memory

**The mixer's own format** is one of eight, set in Settings → Advanced →
Video → Color Format
([`LoadColorFormats()`](https://github.com/obsproject/obs-studio)):
`NV12`, `I420`, `I444`, `P010`, `I010`, `P216`, `P416`, `BGRA`. Default
is NV12.

**A raw output** may ask for a different one via
`obs_output_set_video_conversion`; the conversion runs through
libswscale, and `get_ffmpeg_video_format()` in
[`libobs/media-io/video-scaler-ffmpeg.c`](https://github.com/obsproject/obs-studio/blob/master/libobs/media-io/video-scaler-ffmpeg.c)
maps — among others — `VIDEO_FORMAT_I210` → `AV_PIX_FMT_YUV422P10LE`.
So 4:2:2 10-bit *is* reachable on the output side. (`V210` and `R10L` are
**not** in that mapping — a raw output cannot ask for them.)

**An async source** hands frames in via `obs_source_output_video`, and
`get_convert_type()` in
[`libobs/obs-source.c`](https://github.com/obsproject/obs-studio/blob/master/libobs/obs-source.c)
shows what libobs will convert **on the GPU, for free**:

```c
case VIDEO_FORMAT_I422:  return CONVERT_422;
case VIDEO_FORMAT_I210:  return CONVERT_422P10LE;
case VIDEO_FORMAT_V210:  return CONVERT_V210;
case VIDEO_FORMAT_P010:  return CONVERT_P010;
case VIDEO_FORMAT_R10L:  return CONVERT_R10L;
case VIDEO_FORMAT_P216:
case VIDEO_FORMAT_P416:
        /* Unimplemented */
```

**`I210` is supported in both directions.** That is the format to build
against.

### The headline: this is a repack, not a colour conversion

Every OBS format above except `BGRA` is YCbCr. Our wire format is YCbCr
4:2:2 10-bit. **No BT.709 matrix is involved in either direction** — the
work is bit depth and chroma siting and nothing else. On the source side
libobs then does YCbCr → RGB itself, on the GPU, from `I210`. So:

- **The plugin never creates a `wgpu` device.** No GPU readback, no
  shared shader library inside OBS, no second renderer in OBS's process.
- The `shaders/README.md` note that "the OBS plugins at M5" would use
  `unpack_ycbcr422_10.wgsl` is, on this evidence, **wrong for the source
  plugin** — libobs's own `CONVERT_422P10LE` does that job better,
  because it lands the texture inside OBS's compositor where it is needed.
  Recorded, not changed; that file is `lunalux-meta`-adjacent doctrine and
  it is the architect's to amend.

### Measured cost

`prawnstar` (M2 Air), one thread, `--release`, no SIMD intrinsics. The
Rust and C implementations produce **byte-identical output** (checked with
`cmp` over a full 1080p frame) and land within 1 % of each other, so the
numbers are a property of the work, not of the language.

| conversion | 1920×1080 | % of one core @60 | 3840×2160 | % of one core @60 |
|---|---|---|---|---|
| **NV12 → pgroups** (output, OBS default) | **0.17 ms** | **1.0 %** | **0.81 ms** | **4.9 %** |
| **pgroups → I210** (source) | **0.75 ms** | **4.5 %** | **3.25 ms** | **19.5 %** |
| pgroups → V210 (source, alt) † | 1.30 ms | 7.8 % | 5.21 ms | 31.3 % |
| I210 → pgroups (output, via swscale) † | 1.43 ms | 8.6 % | 5.73 ms | 34.4 % |
| P216 → pgroups (output, 4:2:2 in) † | 1.63 ms | 9.8 % | 6.53 ms | 39.2 % |
| *for contrast:* pgroups → RGB8, `convert.rs` | 9.44 ms | 56.7 % | 37.9 ms | 227 % |

† These three were only written in the naive slice-indexed form, so they
carry the 4–8× penalty described in (c) below and are **upper bounds**,
not the achievable cost. Only the two bold rows — the two an actual
plugin would use — were written in the fast form and are directly
comparable to each other.

Read three things off that table.

**(a) The cost is small enough to ignore at 1080p and to accept at 4K.**
One core-percent for the output plugin's whole pixel path is not a number
that changes any decision.

**(b) The existing CPU reference must not be used, and the table says so
loudly.** `st2110-core::convert` is a *reference* implementation by its
own docstring — one `f64` per component, clarity over speed — and at
227 % of a core it cannot do 4K60 at all. Nobody should reach for it in a
plugin. Naming it here is cheaper than discovering it in O-02.

**(c) A codegen trap, worth writing into the brief.** The naive
slice-indexed Rust form of the *same* NV12 conversion measures
**1.41 ms** at 1080p (8.5 % of a core) — **8× slower** than the
`chunks_exact` form at 0.17 ms, which is what the equivalent C compiles
to. `-C target-cpu=native` changes nothing; bit-packing across byte
boundaries does not auto-vectorise, and the entire difference is bounds
checks blocking the unroll. Both forms produce identical bytes. The
lesson for O-02 is one line long: **iterate with `chunks_exact`, never
index**, and keep the naive version beside it as the correctness oracle.
Hand-written NEON was not explored and is not needed.

### The two quality decisions this leaves open

Both belong in O-02, with eyes open, and neither is expensive:

1. **Chroma, on the output side.** NV12 is 4:2:0; the wire is 4:2:2. The
   measurement above duplicates chroma lines (nearest). Interpolating
   vertically is better and costs more. Alternatively the operator sets
   OBS to `P216` and there is no chroma resampling at all — at the price
   of a heavier OBS pipeline and 9.8 % of a core instead of 1.0 %. The
   plugin should accept whatever the mixer format is, and say in its UI
   which one gives the best picture.
2. **Range and colorimetry.** `video_output_info` carries `range`
   (partial/full) and `colorspace` (601/709/2020/sRGB); our wire format is
   narrow-range BT.709. With OBS on **Rec. 709 / Limited** the repack is
   exact and the `<< 2` maps 8-bit black/white (16/235) onto 10-bit
   (64/940) precisely. Full range needs a scale; 601/2020 needs an actual
   matrix. The plugin must *read* those fields rather than assume, and
   either convert or refuse with a clear message. Silently sending
   mislabelled colour is the worst available outcome.

**Recommendation for the output plugin: request no conversion at all.**
Take the mixer's native format and handle NV12/P010/P216/I444/BGRA
directly. Asking OBS for I210 makes OBS run a full-frame libswscale pass on its own
video thread **and** still leaves us a repack to do; handling the mixer's
native format is one fused pass on our side and none on OBS's. The table
does not measure swscale and this recommendation does not rest on a
number — it rests on the pass count.

---

## 4. Timing: OBS's cadence against the 2110 grid

Two free-running clocks. OBS's video pipeline ticks on `os_gettime_ns` at
the configured FPS; our pacer runs the 2110 grid off `lunalux-timebase`.
Neither is disciplined to the other, and (M7-01) neither is disciplined
to PTP yet.

**What the engine already does, correctly, and what it means here.** The
sender's slot schedule **does not slide**: if no frame is ready when a
slot comes round, the slot is skipped, `slots_skipped` counts it, and the
media clock stays exact — *"a receiver sees missing frames rather than a
rate change"* (`sender.rs`). That is the right 2110 behaviour and it is
ADR 0013's philosophy applied one level up: a loud, counted failure in
preference to a silent phase error. The consequence for the plugin is
simply that **the repeat policy is the plugin's job**, not the engine's.

Concretely, in priority order:

1. **Match the rate exactly, and the problem mostly evaporates.** The
   plugin must read `obs_get_video_info()`'s `fps_num`/`fps_den` and
   configure the sender with the same `Rational` — 60000/1001, not 60/1.
   Getting this wrong is a 0.1 % rate error, i.e. a skipped slot roughly
   **every 17 seconds**, which looks exactly like a bug.
2. **With the rate matched, the residue is clock drift**, single-digit
   ppm by M7-01's measurement — one repeat or drop every few minutes.
   Repeat the previous frame into an empty slot (see §2's third note on
   the copy) and count it; an operator should be able to see that number.
3. **OBS falling behind under load** is the same mechanism at a larger
   amplitude and is handled by the same repeat. `EvictedOldest` covers
   the opposite case (OBS ahead of the grid) and is already counted.

The one thing to *not* do is re-anchor the sender's grid to OBS's frame
arrivals. ADR 0013 measured what re-anchoring does — a permanent phase
shift that looks like a working stream — and the answer is the same here.

---

## 5. Which direction first

### 2110 → OBS source: **~1 week.** Do this one.

- **Configuration is an SDP string.** `ReceiverConfig::from_stream_description`
  already exists and the spike drove it from C with the sender's own SDP.
  The properties panel is a text box and an interface picker. Manual paths
  are first-class here by default, which is the project's own preference
  rather than a compromise.
- **The async source is the simplest surface OBS has.** Register a
  `obs_source_info` with `OBS_SOURCE_ASYNC_VIDEO`, tick, call
  `obs_source_output_video`. No output lifecycle, no encoder interaction,
  no "Start Streaming" semantics to fight.
- **No audio, and therefore no M5-01.** A video-only async source is
  entirely normal in OBS; the user's audio comes from wherever it already
  comes from. The dependency simply does not arise on this side.
- **No pacing, no SDP generation, no NMOS sender registration, no
  thermal envelope conversation.**
- **One repack**, 4.5 % of a core at 1080p, and libobs does the colour.
- Reuses `try_recv_latest`'s newest-wins, which is what a source wants
  when its tick and the stream disagree.

### OBS → 2110 output: **~3–4 weeks video-only, plus M5-01 for audio.**

Everything above, inverted, plus:

- **Output plugins are the heavier OBS surface**: start/stop lifecycle,
  `obs_output_begin_data_capture`, reconnect behaviour, and a UI question
  that has no free answer — a 2110 output normally wants to run
  *alongside* whatever the user is already streaming, so it is driven
  from its own dock or Tools-menu item with its own start/stop, the way
  DistroAV does it, rather than from the Start Streaming button.
- **SDP generation and somewhere to put it.** `Sender::sdp()` gives us
  the text (the spike pulled it across FFI); the plugin has to show it,
  save it, or register it — and "or register it" is NMOS, which is a
  second sprint, not a checkbox.
- **Audio is the honest blocker on value, not on schedule.** A 2110
  sender fed by an OBS scene with no ST 2110-30 audio is half a product
  to the people who would use it. **M5-01 is the dependency** — noted, as
  the brief asks, and not allowed to block: the video-only output is
  shippable and useful, and should say plainly in its UI that audio is
  not yet carried.
- **The envelope conversation lands in the UI.** This is the machine's
  sender role (app-family "machines have roles"), and on a fanless M2 it
  is ~15 minutes clean before thermal. An OBS user will not read
  `STATUS.md`. The plugin has to surface `missed_boundaries` and
  `packets_late` somewhere visible, which is design work the source
  plugin does not need.

### The inversion worth naming

The cheaper plugin is the **less portable** one. The receive path is the
most Darwin-specific code we have (ADR 0011/0012 — BPF, `SO_TIMESTAMP_MONOTONIC`),
while the send path is close to plain UDP sockets. So "source first" buys
a fast first release and defers the Windows/Linux question; "output
first" would drag portability forward but cost three times as much and
wait on audio. **Source first is still right** — but the roadmap should
expect the *second* thing users ask for, after "does it work on Windows",
to be the output.

---

## 6. Distribution and platform

- **Format and location.** macOS OBS plugins are bundles under
  `~/Library/Application Support/obs-studio/plugins/` (the per-user path;
  installing to `/Library/...` is a known way to annoy people — DistroAV
  has a bug report about exactly that). The
  [plugin template](https://github.com/obsproject/obs-plugintemplate) is
  CMake-based and its guidance for macOS releases is a **Developer ID
  signed, notarized and stapled `.pkg`** — the same signing identity our
  own installer already uses.
- **Next to our `.pkg`: ship a separate one, from the `lunalux-obs`
  repo.** Our installer puts apps in `/Applications`; this puts a bundle
  in a per-user directory, for a third-party app that may not be
  installed. Folding it in as an optional component is possible but it
  mixes GPL artifacts into the permissive repo's release pipeline, which
  is the one thing ADR 0003's repo boundary exists to prevent.
- **The dev loop is unaffected.** A locally built bundle copied into
  `~/Library/Application Support/obs-studio/plugins/` carries no
  quarantine attribute, so it loads without Gatekeeper involvement —
  `scripts/dev-update.sh`'s user-space, passwordless model extends here
  cleanly. Dev installs stay off the `.pkg` path, as they should.
- **The recurring cost, stated plainly: libobs has no stable ABI across
  major versions.** A plugin is built against a particular libobs and
  checked at load; every OBS major release is a rebuild and a retest.
  It is a CI job rather than a redesign, but it is *permanent* — an
  ongoing maintenance stream the project does not have today, and the
  owner should agree to it before O-02 rather than discover it at OBS 33.
- **Portability is not forced *yet*, and the honest line is that
  macOS-only will be the most-asked-about limitation** of whatever we
  ship. OBS is tri-platform and its users assume plugins are. Nothing
  here argues for doing the port early; it argues for saying "arm64 macOS
  today" in the plugin's README on day one, in the same voice ADR 0006
  uses about clock accuracy.

---

## 7. Recommended shape for the O series

Sized so the architect can cut briefs. Nothing here is a decision.

- **O-02 — the 2110 → OBS source, macOS, video only.** The C ABI from §2
  (receiver half), a `cdylib`/`staticlib` from `lunalux-engine`, and a C
  `obs-module` in a new **GPLv2** `lunalux-obs` repo. Acceptance: an SDP
  pasted into the source's properties shows the Blackmagic converter's
  output in an OBS scene, with a "No signal" idle state matching the
  Viewer's (app-family). Carries the three §2 notes — `Mutex<Engine>` on
  the FFI side, `lunalux_last_error()`, `catch_unwind` on every entry
  point — and the §3 rule about `chunks_exact`.
- **O-03 — the C ABI as a real crate.** O-02 will have grown the surface
  by hand; this promotes it to `lunalux-ffi` in the engine workspace with
  `cbindgen` in the build, a generated header checked in, and the
  ownership contract documented. Deliberately *after* O-02, so the shape
  is designed against one real consumer rather than guessed.
- **O-04 — packaging and signing.** Signed, notarized, stapled `.pkg`
  from the `lunalux-obs` repo, plus the CI matrix that rebuilds against a
  new OBS major. Small, and the thing that turns a working plugin into
  something a stranger can install.
- **O-05 — the OBS → 2110 output, video only.** After the source has
  proven the ABI, the packaging and the version treadmill. Carries the
  timing policy from §4 and the envelope-visibility requirement from §5.
- **O-06 — audio**, once M5-01 exists: ST 2110-30 from the OBS mixer,
  which is what makes O-05 a product rather than a demo.

**Two things wanted from the architect first**, recorded and not acted on:

1. **ADR 0003 wants one added sentence** — that `lunalux-obs` consumes
   the engine under the **MIT** arm specifically, because Apache-2.0 is
   not GPLv2-compatible (§1). This is the only licence-correctness item
   in the whole recon, and it is a one-line amendment.
2. **`shaders/README.md` claims the OBS plugins will use the shared WGSL
   unpack shader.** On §3's evidence they will not: libobs converts
   `I210` on its own GPU, in its own compositor, and a `wgpu` device
   inside OBS would be strictly worse. The line is doctrine in this repo
   and in `frame-model.md`; correcting it is the architect's call, not an
   implementation session's.

**One open question O-02 must answer early, flagged because it is the
only thing that could still surprise us:** the receive path's BPF fast
path (ADR 0011/0012) needs access to `/dev/bpf*`, and inside OBS the
plugin inherits *OBS's* entitlements and sandbox posture rather than our
own app's. The loopback spike ran as a plain process and worked; it did
not run inside OBS. If BPF is unavailable there, the socket receive path
is the fallback and the plugin still works — but it is worth checking in
O-02's first week rather than its last, and worth reporting which path
`Receiver::receive_path()` actually selected inside OBS.

---

## Reproducing

Neither spike is committed — the brief says no plugin ships, and a
throwaway that only ever answered a feasibility question is churn if it
is kept. Both are small enough to reproduce from this document.

**The conversion bench** is a standalone crate with a path dependency on
`st2110-core` and no other dependency. Its inner loop, the one that
produced the 0.17 ms number, is:

```rust
// NV12 (OBS's default mixer format) -> RFC 4175 4:2:2 10-bit pgroups.
// `chunks_exact` everywhere: this is the 8x-faster form (see §3c).
fn nv12_to_pgroups(y: &[u8], ys: usize, uv: &[u8], uvs: usize,
                   w: usize, h: usize, out: &mut [u8]) {
    let rb = (w / 2) * 5;
    for (row, orow) in out.chunks_exact_mut(rb).take(h).enumerate() {
        let yr = &y[row * ys..row * ys + w];
        let ur = &uv[(row / 2) * uvs..(row / 2) * uvs + w];         // 4:2:0 -> 4:2:2
        for ((o, yc), uc) in orow.chunks_exact_mut(5)
            .zip(yr.chunks_exact(2)).zip(ur.chunks_exact(2))
        {
            let (cb, cr) = ((uc[0] as u16) << 2, (uc[1] as u16) << 2); // 8 -> 10 bit,
            let (y0, y1) = ((yc[0] as u16) << 2, (yc[1] as u16) << 2); // narrow range
            o[0] = (cb >> 2) as u8;
            o[1] = (((cb & 0x3) << 6) | (y0 >> 4)) as u8;
            o[2] = (((y0 & 0xF) << 4) | (cr >> 6)) as u8;
            o[3] = (((cr & 0x3F) << 2) | (y1 >> 8)) as u8;
            o[4] = (y1 & 0xFF) as u8;
        }
    }
}
```

The reverse (`pgroups -> I210`) is `st2110_core::pgroup::unpack_one`'s
arithmetic written straight into three `u16` planes. Every repack in the
bench was checked against `st2110-core`'s `pack_one`/`unpack_one` before
it was timed, and the wire → I210 → wire round trip is asserted to be the
identity; the NV12 path's C and Rust forms were compared byte-for-byte
over a full 1080p frame.

**The FFI spike** is the ABI in §2 implemented over `Engine`, `Sender`
and `FrameReceiver`, built as `crate-type = ["cdylib", "staticlib"]`,
with the two C drivers quoted above. The loopback run is
`./obs_loop lo0` — a sender with `multicast_loop` on and a receiver
opened from that sender's own SDP, 45 frames at 1080p60, about 1.5
seconds. Well inside the project's 45 s cap, and it needs no hardware:
`lo0` is enough.
