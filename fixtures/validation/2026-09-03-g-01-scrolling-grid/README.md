# G-01 — the scrolling grid, measured

What `lunalux-pattern grid` costs to generate, and what it looks like on
the wire after a full send → packetize → network → depacketize → decode
round trip. Dev Mac (`hw.model` in each case's `env.txt`), branch
`task/G-01-scrolling-grid`.

## Per-frame cost (`render-cost/`)

The brief's condition on movement: a scroll must be composed from
pregenerated content, not re-rendered, and must cost the same order as a
static pattern. Measured by
`patterns::tests::render_cost_of_a_scrolling_grid_is_the_order_of_a_static_one`
— 300 frames of `render_frame` at 1920x1080, release build, buffers warmed
first so the measurement is not one frame's page faults:

| case                    | µs/frame | share of a 1080p60 frame slot |
| ----------------------- | -------: | ----------------------------: |
| `bars`                  |    108.8 |                          0.7% |
| `bars` + overlay        |    575.6 |                          3.5% |
| `grid`, `--scroll 0`    |    107.9 |                          0.6% |
| `grid`, `--scroll 2`    |    105.9 |                          0.6% |
| `grid --scroll 2` + overlay | 544.7 |                          3.3% |

A scrolling grid costs what colour bars cost — within the noise of the
measurement, and slightly *under* it, because composing a wrapped window
is two `copy_from_slice` calls where bars is one plus a first-frame
`FrameCache` that is 1280 rows instead of 1080. Movement adds nothing per
frame: the picture is packed once, at construction, and each frame selects
a window of it ([`scroll_offset`]). The overlay, not the scroll, is what
costs anything worth naming — and it costs the same on both patterns.

Rerun it with:

```
cargo test -p lunalux-pattern --release --bin lunalux-pattern \
    render_cost -- --ignored --nocapture
```

## 30 s loopback, grid against a static-pattern baseline

`scripts/g01-loopback.sh` — `lunalux-pattern` at 1920x1080@60 into a real
`lunalux-probe live` over unicast loopback, 30 s (the brief's acceptance
length, inside the project's 45 s bench-run cap), PNG snapshots every 450
frames and on any damaged frame. `baseline-bars/` is the same script run
with `bars`, immediately before, so "beyond the static pattern's
baseline" is a measured comparison rather than a memory:

```
cargo build --release -p lunalux-pattern -p lunalux-probe
bash scripts/g01-loopback.sh baseline-bars bars
bash scripts/g01-loopback.sh grid-scroll2 grid --scroll 2
```

| last stats line              | `baseline-bars` | `grid-scroll2` |
| ---------------------------- | --------------: | -------------: |
| `elapsed_ms`                 |           30017 |          30014 |
| `frames_completed`           |            1788 |           1793 |
| `frames_damaged`             |               0 |              0 |
| `frames_damaged_at_join`     |               0 |              0 |
| `frames_damaged_at_teardown` |               1 |              1 |
| `frames_dropped_no_buffer`   |               0 |              0 |
| `packets_lost`               |               0 |              0 |
| `packets_too_late`           |               0 |              0 |
| `packets_reordered`          |               0 |              0 |
| `loss_events`                |               0 |              0 |
| `sequence_resyncs`           |               0 |              0 |
| parse/placement errors       |               0 |              0 |
| latency p99                  |       17.407 ms |      16.836 ms |
| rate lock                    |   locked, 0 resets | locked, 0 resets |

Zero damaged, zero lost, zero late, and no growth in latency over the
static baseline — the grid's p99 is in fact half a millisecond *lower*.
The single `frames_damaged_at_teardown` in both columns is the M2-05
frame in flight when the receiver's deadline lands, the same one every
self-interop run here has always reported.

`probe live` exited 0 in both cases, which is its own statement that
nothing unexplained dropped.

## The picture itself (`grid-scroll2/png/`)

Three snapshots decoded by the receiver, not by the sender — this is the
grid as it survived the wire. Measuring the luma down column x=1000 (clear
of the overlay plate):

| snapshot            | first eight line rows          | widths          |
| ------------------- | ------------------------------ | --------------- |
| `frame_00000000`    | 0, 64, 128, 192, 256, 320, 384, 448 | 4,2,2,2,4,2,2,2 |
| `frame_00000450`    | 4, 68, 132, 196, 260, 324, 388, 452 | 2,2,4,2,2,2,4,2 |
| `frame_00001350`    | 12, 76, 140, 204, 268, 332, 396, 460 | 2,2,4,2,2,2,4,2 |

The default 64-pixel pitch, 2-pixel minor lines, 4-pixel major lines every
fourth line — and the whole grid moved down the frame between snapshots
with its spacing intact. The major lines stay exactly 256 rows apart
across every snapshot, which is the seam test: the base buffer holds a
whole number of 256-row periods (1280 rows for a 1080-row frame), so the
window wrapping round its end lands where the pattern's own repeat lands.

The overlay plate — hostname, source and destination address, format, and
the running clock with its frame counter — is drawn on top of the moving
grid unchanged, at a fixed position, with correct grid restored underneath
it every frame.

## SDP and NMOS: nothing new

The brief asked for this to be confirmed rather than assumed. Two runs at
the same geometry, one `bars` and one `grid`, produce **byte-identical**
SDP — the generated file is a function of `SenderConfig` (format,
geometry, rate, destination, clock), and the pattern never reaches it.
`lunalux-bench`'s NMOS sender registration
(`pattern_sender::registration`) is built from the same `SenderConfig` and
likewise never sees a `PatternRequest`, so a controller is offered the
identical sender whichever pattern the panel is set to.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-g-01-scrolling-grid/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-g-01-scrolling-grid/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-g-01-scrolling-grid/`.*
