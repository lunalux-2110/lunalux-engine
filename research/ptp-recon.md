# PTP reconnaissance — what the house clock is, and how far off we are

*Machine names: see `docs/bench.md`.*

Task: **M7-01** · Date: **2026-09-03** · Status: **findings, no
implementation**

Sibling of the timing-research track's findings in
`../lunalux-meta/research/`; it lives here because everything in it was
produced by a tool in this repo and is re-derivable from captures
committed beside it. It answers the four questions in M7-01's brief and
proposes a shape for M7. It **does not** pre-empt an ADR: no PTP client
was written, no contract changed.

## Setup

| | |
|---|---|
| Host | `Mac14,2` (Apple M2, 8 logical), macOS 26.6, kernel 25.6.0 |
| Media NIC | `en5`, Thunderbolt Ethernet Slot 1, 10GBase-T, 10.0.0.100 |
| Switch | Netgear M4300-96X, 10G line cards, IGMP snooping + querier |
| Devices | Blackmagic 2110 IP Converter 3x3G at 10.0.0.2 and 10.0.0.3 |
| Tool | `timelab ptp` (this repo), live and replaying captures |
| Evidence | `fixtures/validation/2026-09-03-m7-01-ptp-recon/` |

Three 45-second windows plus the 60-second capture committed in August
(`fixtures/bmd_ptp_60s.pcap`). Every run is inside the project's 45 s cap
on unattended bench runs; no long soak was taken, and none is needed for
anything below.

The parser was cross-checked against `tcpdump`'s own PTP decode on the
same bytes — every Announce field agrees — so the numbers below are not
resting on one reading of the standard.

---

## 1. What is on the wire

**One master, and it is a converter.** Domain **127** (the SMPTE ST
2059-2 default, not IEEE 1588's 0). Everything comes from clock identity
`7c:2e:0d:ff:fe:1b:a4:74`, port 1 — the converter at 10.0.0.2, EUI-64 of
its own MAC. In 45 seconds:

| Message | Count | Rate | Advertised interval |
|---|---|---|---|
| Sync | 353 | 8.02/s | `logMessageInterval` −3 → 0.125 s |
| Announce | 176 | 4.00/s | `logMessageInterval` −2 → 0.250 s |

**Its Announce data set says, honestly, that it is not a real
grandmaster:**

```
priority1 127, priority2 128, stepsRemoved 0
clockClass 248   — "default: not traceable to any reference"
clockAccuracy 0xFE — unknown
offsetScaledLogVariance 0xFFFF — unknown
timeSource 0xA0  — internal oscillator
currentUtcOffset 37, flagField 0x0000
```

`flagField` is **zero**, which means `ptpTimescale` is clear: the box is
running an **arbitrary (ARB) timescale**, not TAI, and its
`currentUtcOffset: 37` is decoration — `currentUtcOffsetValid` is clear
too. Its origin timestamps confirm it: they start around 32 421 s in the
06:55 capture and 2 878 s in the August one, i.e. **seconds since the box
powered on**. This is a free-running oscillator that has agreed to be
called a clock, which is exactly what `clockClass 248` is for.

**What is *not* on the wire matters as much:**

- **No Follow_Up** — it is a one-step master.
- **No Delay_Req, no Delay_Resp, no Pdelay anything.** Nothing on this
  segment is behaving as a follower. The peer-delay group `224.0.0.107`
  was joined for a full 45 s run and received zero frames.
- **The second converter (10.0.0.3) is configured follower-only and we
  see nothing from it — which is not what a follower should look like.**
  The owner confirms the setting (2026-09-03): it is not trying to be
  grandmaster, 10.0.0.2 is, and that part is working as intended. But a
  follower runs the end-to-end delay mechanism — Delay_Req every few
  seconds, and Delay_Resp back — and we captured **not one** in 45 s.
  That is an anomaly to explain, not a behaviour to write down. Three
  candidates, in the order they are worth checking:

  1. **It is sending Delay_Req as unicast to 10.0.0.2, and we cannot see
     it.** This is the most likely explanation and the one our method is
     blind to: on a switched network a unicast frame between two other
     ports never reaches ours. Both capture points (the BPF tap and the
     joined multicast group) would miss it entirely. Mixed-mode PTP —
     multicast Sync/Announce, unicast delay — is common in real gear.
  2. **It has not selected a master.** A port in LISTENING sends nothing;
     the box's own UI would say whether it reports locked.
  3. **Its delay mechanism is genuinely not running**, in which case it
     is syntonizing on Sync alone and its phase is uncorrected.

  **How to tell, cheaply:** capture at 10.0.0.2 instead of at us, or a
  mirror/SPAN port on the M4300, or simply read 10.0.0.3's PTP status
  page. Until then this is open, and it is *our capture geometry* that is
  the prime suspect rather than the box.
- **BMCA has never had to run here.** One candidate, one follower, no
  election — so nothing on this bench has ever exercised the part of a
  PTP client that decides *which* clock to follow.
- **`correctionField` is zero on all 529 messages.** Nothing in the path
  is a transparent clock.
- **`stepsRemoved` is 0 in every Announce**, and no second clock identity
  appears. Nothing in the path is a boundary clock either.

**So the M4300 is passing PTP as ordinary multicast** — not BC, not TC,
not adding residence time. The owner confirms it cannot be a boundary
clock (2026-09-03), and that is fine: it is a good switch for video, and
a plain switch is an ordinary PTP deployment. It simply means **the
delay mechanism has to work the path out for itself**, end-to-end,
without help from the network — which is what the E2E mechanism is for.
The only residue is queuing asymmetry between the two directions, which
a client cannot see and which shows up as a small fixed phase error.

### The finding that limits everything else

**The master's Sync timestamps are a nominal counter, not transmit
stamps.** Across 352 consecutive intervals the `originTimestamp` advanced
by **exactly 125 000 000 ns every time** — not once did it vary. A real
one-step clock stamps the packet as it leaves and no two intervals are
identical. This box computes the timestamp its Sync *should* carry and
sends that.

The consequence is not academic: the box's actual emission jitter still
exists (±50 µs, p99 83 µs, measured below) but is now *invisible* in the
protocol, so it lands directly in any follower's offset estimate and
cannot be filtered out with more averaging. **Against this master,
sub-100 µs synchronisation is not reachable by anyone** — not by us, not
by a hardware-timestamping receiver. A real grandmaster would behave
differently, and this bench cannot tell us how much differently.

---

## 2. How far off are we

`timelab ptp` fits a line through (master origin time − our receive time)
against our receive time. The slope is the frequency error; the scatter
about it is packet delay variation. A passive listener cannot separate
clock offset from path delay, so the *rate* is the trustworthy product
and the absolute offset is quoted with a one-way delay inside it.

| Window | Our clock | ppm (all samples) | ppm (1 s min-filtered) | PDV p99 | residual p99 |
|---|---|---|---|---|---|
| 2026-08-16, 61 s | wall (pcap) | +2.94 | +3.03 | 28 µs | 18 µs |
| 2026-09-03 06:55, 44 s | wall (pcap) | **+294.0** | +292.8 | 141 µs | 3.0 ms |
| 2026-09-03 07:14, 45 s | mach | −5.17 | −5.49 | 376 µs | 307 µs |
| 2026-09-03 07:15, 45 s | mach | −3.21 | −2.26 | 356 µs | 291 µs |
| 2026-09-03 07:15, 45 s | wall (pcap) | −8.76 | −8.75 | 83 µs | — |

The last two rows are **the same 45 seconds of the same Sync stream**,
captured two ways at once. Read them together:

**(a) The converter's clock is a few ppm from ours, and that is all we
can say to better than ±2 ppm.** Three sane measurements land at +2.9,
−5.2 and −3.2 ppm. The run-to-run spread is larger than any one run's
precision, so the honest statement is *"single-digit ppm, sign not
stable over tens of minutes"* — consistent with two free-running
oscillators, and consistent with the ≈+1.5 ppm that Probe estimates
stream-relative from RTP timestamps (STATUS, 2026-08-31). This brief's
job was to numberize that estimate; it does, and it confirms it.

**(b) The wall clock is unusable for this, demonstrated rather than
asserted.** The same packets read −8.76 ppm on the wall clock and
−3.21 ppm on mach: macOS was slewing the wall clock by 5.6 ppm during
those 45 seconds. At 06:55 it was slewing it by **~300 ppm** — an 11 ms
correction inside 44 s — which is why that row is nonsense and why its
residual is 3 ms of curve rather than noise. `research/01`'s ban on
NTP-disciplined clocks for media time was decided on principle; this is
the first time the project has watched it happen to a real measurement.
It also means any PTP work must take receive stamps from
`SO_TIMESTAMP_MONOTONIC`, never from a capture file.

**(c) The socket path's stamps are noisier than BPF's, on the same
packets.** Same window, same 352 Syncs: PDV p99 **356 µs** through
`recvmsg` + `SCM_TIMESTAMP_MONOTONIC`, **83 µs** through BPF's
`bh_tstamp`. Roughly 4× — BPF stamps in the driver's input path, the
socket stamp is taken later and behind more of the stack. This is an
awkward trade for a future client: **BPF has the tighter stamp on the
wrong clock (wall only — Darwin's BPF has no `BIOCSTSTAMP`), the socket
has the right clock with 4× the jitter.** Neither is obviously correct
and the choice deserves a measurement of its own before it is made.

**Absolute offset** is ≈ −1.788 400 533 8 × 10⁹ s — i.e. the box's ARB
timescale reads about 56.7 years behind our wall clock, because it counts
from its own power-on. The number is meaningless as an offset and
meaningful as confirmation of (1)'s ARB finding.

---

## 3. What listening properly would take on macOS

Facts established on this machine, not recalled:

- **`SO_TIMESTAMP_MONOTONIC` exists and works**, delivering mach ticks
  per datagram; 0 fallbacks in 541 messages across a 45 s run. This is
  the only kernel receive stamp on the right clock.
- **There is no `SO_TIMESTAMPING`.** `sys/socket.h` on the macOS 26 SDK
  defines exactly two timestamp options: `SO_TIMESTAMP` (0x0400) and
  `SO_TIMESTAMP_MONOTONIC` (0x0800).
- **There is no hardware timestamping interface at all.** No
  `SIOCSHWTSTAMP`, no `hwtstamp_config`, nothing in `sys/` or `net/`.
  There is no `/dev/ptp*` equivalent and no PHC.
- **There is no transmit timestamp of any kind**, which caps a
  *sender*'s Delay_Req accuracy at userspace scheduling.
- **macOS ships no PTP daemon.** The only match for "ptp" anywhere in
  `/usr/{bin,sbin,libexec}` is `ptpcamerad`, which is about photos.
- **Binding PTP's ports needs no privilege, in one specific form.** On
  macOS 26.6, a non-root process may bind a port below 1024 **only with a
  wildcard local address**: `bind(0.0.0.0:319)` succeeds,
  `bind(224.0.1.129:319)` and `bind(10.0.0.100:319)` both fail `EACCES`.
  Joining groups afterwards works normally. So a PTP client does not need
  root — but `lunalux-net`'s `RxSocketConfig::multicast` binds the group
  address by design, which is precisely the form that is refused. See
  "for the architect" below.

### Options

| Option | License | Portable to macOS? | Verdict |
|---|---|---|---|
| **linuxptp / `ptp4l`** | **GPL-2.0** | No — built on `SO_TIMESTAMPING` and `/dev/ptp*`, neither of which exists here | **Ruled out twice over.** ADR 0003 requires permissive licensing, so it is not adoptable even where it runs. Still the reference to measure a Linux baseline against (timing-research q5). |
| **PTPd** | BSD | Yes — it has run on Darwin historically, software timestamps only | Adoptable in principle. But it is a C daemon we would have to package, sign, keep alive and translate into `ClockQuality`, and the upstream is long quiet. It buys a servo we would still have to wrap. |
| **`statime`** (pendulum-project) | **Apache-2.0 OR MIT** | The core crate is platform-agnostic (`statime` 0.4.0, "for embedded and desktops"); only `statime-linux` ships a ready binary, so **a Darwin port layer would be ours to write** | The serious external candidate: correct protocol and servo in Rust, permissive, maintained. What it needs from us is exactly the part we already have — a socket, a clock, and a place to apply corrections. |
| **Our own client** | — | By construction | The manifesto's preference, and the work is smaller than it looks *for the receive-only case*: parse (done, this brief), send Delay_Req, run a servo. What is genuinely hard is the servo's discipline behaviour, which is where `statime` has years we do not. |

**On "disciplining the clock": we never have to.** We cannot steer the
mach counter and should not steer the system clock. `lunalux-timebase`
exists precisely so a `SoftwarePtp` backend can be *mach plus a
correction*: `media_ns = mach_ns × (1 + rate) + offset`, with
`ClockQuality` reporting `Locked`/`Holdover` and the estimated error
honestly. That is a virtual clock, entirely inside our process, and it is
the shape ADR 0006 already ratified.

### What precision is honestly achievable

Bounded by three things measured above, in order of severity:

1. **This master's synthetic timestamps** — its own ±50 µs emission
   jitter is unrecoverable by any follower. Against *this* box, tens of
   microseconds is the floor no matter what we build.
2. **Software receive stamps** — PDV p99 356 µs (socket) or 83 µs (BPF)
   per Sync; a servo averaging over seconds pulls the *frequency* well
   below 1 ppm but leaves offset at the tens-of-µs level.
3. **No transmit timestamp** — Delay_Req departure is scheduled in
   userspace, so the measured path delay carries our own scheduling
   jitter (`timelab sleep`'s numbers apply directly).

So: **frequency lock to well under 1 ppm is realistic; phase lock is
realistically tens of microseconds, not the sub-microsecond ST 2059
assumes.** That is enough for RTP timestamp generation that a receiver
will accept, enough for lip-sync, and *not* enough to certify another
sender's 2110-21 conformance to the standard's own tolerances. Saying so
in the docs is the manifesto's "understand the effect and work around
it", and it is the honest marketing line per ADR 0006.

The Timing Anchor (`research/03` — an I210 PHC over Thunderbolt via
PCIDriverKit) remains the only route to better, and remains correctly
gated: nothing above says we need it yet.

---

## 4. What breaks first without PTP

Ranked by when it actually bites, not by how loudly it sounds:

1. **Receiver-side QC — measuring arrival against RTP timestamp.**
   Already broken, today, and it is the owner's stated use case ("consume
   a stream to QC it"). Without a common clock we can report inter-packet
   spacing and rate but cannot say whether a sender's RTP timestamp means
   what it claims. Probe's "media — ppm (settling)" column is
   stream-relative for exactly this reason. Everything in
   `research/07`'s item 4 (2110-21 compliance, VRX, CMAX, TROFF) sits
   behind it.
2. **Multi-sender alignment.** Becomes real the moment G-02 ships two
   senders from one Bench, and worse with two machines. Two free-running
   senders share nothing; a receiver switching between them sees a
   discontinuity that is ours, not theirs.
3. **Audio lip-sync (M5).** Video and audio are separate flows with
   separate media clocks; alignment across them is a PTP problem the
   moment audio exists. It ranks below (2) only because M5 has not
   started.
4. **SDP honesty (`a=ts-refclk`).** Ranks last on *urgency* — M4's demo
   proved a strict Blackmagic receiver accepts a `localmac` sender — and
   first on *cheapness*: it is a one-line consequence of (1)–(3) being
   solved, and lying about it would be worse than the current honest
   `localmac`. It is a symptom, not a cause.

---

## 5. Recommended shape for M7

Sized so the architect can cut briefs from it. Nothing here is a decision.

- **M7-02 — ask the clock how far away it is.** Add the E2E delay
  mechanism to `timelab ptp`: send Delay_Req, match Delay_Resp, report
  mean path delay and a *corrected* offset. Still measurement, still no
  discipline, but it is the first thing that turns "rate" into "offset"
  and it is small. It also, finally, makes something on this network act
  as a follower — and with no boundary clock in the path, working the
  delay out for ourselves is exactly the job. It also settles the
  10.0.0.3 puzzle from the other end: if our Delay_Req is answered, the
  master's half works, and the question narrows to what the other
  follower is doing or where it is sending it.
- **M7-03 — `SoftwarePtp` as a `TimeBase` backend.** The virtual clock
  described above: BMCA (trivial with one master, correct with two),
  servo, `ClockQuality` reporting `Locked`/`Holdover`/`FreeRunning` with
  an honest `est_error`. The build-vs-`statime` decision belongs in this
  brief's ADR, informed by M7-02's numbers.
- **M7-04 — which stamp, and where from.** A `timelab` experiment that
  settles the socket-vs-BPF trade in §2(c) properly, because M7-03 has to
  pick one. Cheap, no new hardware.
- **M7-05 — say it in the SDP.** `a=ts-refclk:ptp=IEEE1588-2008:<gmid>:<domain>`
  and `a=mediaclk:direct=` driven by real `ClockQuality`, degrading to
  `localmac` when not locked. Small, and only correct after M7-03.
- **Then** `research/07` item 4 (2110-21 conformance) becomes possible.

**One thing needed from the architect first**, recorded and not acted on:
`lunalux-net`'s `RxSocketConfig::multicast` binds the group address, and
macOS refuses that for ports below 1024 without root (§3). Any PTP
backend using our own RX path needs a wildcard-bind option — a small,
deliberate change to a socket contract that this brief had no mandate to
make. `timelab ptp` opens its own socket instead, as `socket-ts` does.

## Reproducing

```
timelab ptp --iface en5 --secs 45              # live, mach domain
timelab ptp --pcap fixtures/bmd_ptp_60s.pcap   # the committed fixture
timelab ptp --pcap fixtures/validation/2026-09-03-m7-01-ptp-recon/ptp-simultaneous.pcap
```

Add `--json` for the machine-readable form, which carries the machine,
the moment and the configuration that produced it.
