# P-02 — what the viewer window was waiting for

Offline, 2026-08-30. Apple M2 (MacBook Air, 8 cores), macOS 26.6, built
`--release`. Three synthetic 1920x1080@60 streams on loopback, which is
the load the brief sets its bar at, generated and received in the one
process the way `viewer-dev` always does it. Every run is 25 seconds, well
inside the project's 45-second cap.

The owner's report was that clicking a viewer window to move it "still
feels like it waits a moment before I'm allowed to drag it… it doesn't
feel like a real Mac app". The brief's diagnosis — the viewer renders on
the event-loop thread, so input handling waits on a vsync-blocked present
— is exactly what the numbers below say, down to the size of the wait.

## What is measured, and why it stands in for a drag

macOS begins a window drag only once AppKit has the mouse-down, and AppKit
gets that by running the application's main thread. So the delay a person
feels is not a graphics quantity at all: it is **how long the main thread
is unavailable to its own run loop**.

`viewer-dev --input-latency` measures that directly. A thread posts a
`winit` proxy wake-up every 4 ms carrying the instant it was posted; the
handler, on the event-loop thread, subtracts. A proxy wake-up and a
mouse-down are queued and dispatched by the same run loop, so the figure
is the wait a mouse-down posted at that instant would have suffered. It
measures the wait before the application can *act*, not the pixels moving
afterwards — which is the half this task is about.

Each run reports twice: **once running**, and **including startup**.
Opening a window costs the main thread real time on any platform (an
adapter, a device, the first pipelines) and there is nothing to drag while
it happens; both halves are printed so that the settled figure is a
narrower claim rather than a quietly chosen one.

## The result

| once running | p50 | p99 | worst | past one 60 Hz frame |
|---|---|---|---|---|
| before, run 1 | 8.60 ms | 16.56 ms | 17.30 ms | 23 of 4,492 (0.5%) |
| before, run 2 | 8.76 ms | 16.54 ms | 17.04 ms | 23 of 4,548 (0.5%) |
| **after, run 1** | **0.04 ms** | **0.41 ms** | **0.67 ms** | **0 of 4,480** |
| **after, run 2** | **0.04 ms** | **0.40 ms** | **0.70 ms** | **0 of 4,500** |

The "before" column is the mechanism written out. Its worst case is
17.3 ms, which is one refresh of a 60 Hz display: the longest a thread can
be stuck inside a `Fifo` present. Its median is 8.6 ms, which is *half* a
refresh — exactly where a click landing at a uniformly random moment
inside that block lands. The brief's diagnosis was right, and the delay
the owner could feel but not name was half a frame on average and a whole
one at worst, on every single grab.

After the split, a grab waits 0.04 ms. Nothing in either run — not one
wake-up in nine thousand — waited longer than one 60 Hz frame, which is
the acceptance criterion. The worst case is 0.7 ms, twenty-four times
inside the bar.

- `before-run1.txt`, `before-run2.txt` — `viewer-dev` as of 70ec858, with
  only the measurement added, so the two columns differ in one thing.
- `after-run1.txt`, `after-run2.txt` — the same, rendering on its own
  thread.

Both binaries were built from the same worktree and target directory and
run back to back, alternating, on an otherwise idle machine.

## Resizing while the streams run

`after-resize-stress.txt` — the same three streams with
`--resize-stress 0.25`, which resizes the window every 250 ms for the
whole run, so a surface is reconfigured on the render thread a hundred
times while frames keep arriving.

    294 frames ok, 16 damaged, 1 dropped (1 consumer, 0 no buffer, 0 partial start)
    1,101,422 packets placed, 0 lost in 0 events; rx 0 drops
    input latency once running — p50 0.03 ms / worst 3.85 ms (0 past one frame)

Three sessions, one evicted frame each across the run, no packet loss, no
rx drops, and the window still answering inside a frame throughout. It is
not a mouse — dragging a corner puts AppKit into a tracking loop that a
programmatic resize does not enter — but it drives the part that was at
risk in a two-thread design: a surface being reconfigured underneath a
render pass while the other thread lays out an overlay against a size the
surface has not caught up with.

The seam the brief asked about holds for a structural reason, and held
before this task: `lunalux-stream`'s `FrameSender::send` takes the frame
queue's mutex for a `VecDeque` push, evicts the oldest frame if there is
no room, and returns. It never waits for the consumer, and the consumer
never holds that lock across GPU work — so the receive path cannot wait on
the GPU, whichever thread the display is on. What a stalled display costs
is counted evictions, which is the `1 dropped (1 consumer)` above.

## One number that is not an improvement

Both columns show stalls of hundreds of milliseconds in the *startup*
figure, and the after column still does: the worst wake-up in every run is
at +0.0 s. That is the window opening — `create_window`, an adapter
request, a device, and the first pipeline compilations, all on the main
thread, all before there is a picture to grab. This task did not move any
of it and does not claim to. Whether the first second of a double-clicked
`LunaLux Viewer.app` should show something sooner is a real question, and
a different one.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/p-02-window-feel/`.*
