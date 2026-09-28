# LX-12 machine evidence — the-brain, 2026-09-27 evening

Ubuntu 26.04.1, kernel 7.0.0-34, NVIDIA 595.91.07 (RTX A6000), Vulkan
loader 1.4.341, PyroWave plugin 0.4.0 in the account's codec folder.

## The bench-day crash, read from its own report

`bench-day-crash-threads.txt` (from `/var/crash/_usr_bin_lunalux-viewer-dev.1000.crash`):

- Thread 2: `lunalux_codec_describe_v1` → the plugin's dma-buf probe →
  `vkCreateInstance` → negotiating with the NVIDIA ICD.
- Thread 1 (main): wgpu → `vkEnumerateInstanceExtensionProperties` →
  a call to address 0.

Two threads starting the NVIDIA driver at once. Not secure-execution mode
(an uncapped binary crashes the same), not the display variables (the
service's environment has WAYLAND_DISPLAY and DISPLAY).

## Headless stress (`lx12_race.rs`, `stress.sh`) — `stress-runs.txt`

The plugin's describe on one thread and a wgpu instance on the main
thread, released together by a barrier, as fresh processes under the
user manager (the service's environment):

| build | mode | crashed | hung | clean |
|---|---|---|---|---|
| main (before) | concurrent | 155 of 155 run (stopped early) | – | 0 |
| main (before) | one after the other | 0 | 0 | 100 of 100 |
| start-up lock only | concurrent | 16 | 6 | 78 of 100 |
| start-up lock only | concurrent, objects held until both done | 0 | 0 | 30 of 30 |
| start-up **and** tear-down lock | concurrent | 0 | 0 | 100 of 100 |

The third row is why tear-down takes the lock too ("double free or
corruption", before the work finished).

## The real workflow: step 4 of the check, rehearsed (`rehearse.sh`)

A scratch Bench beside the owner's (page 7898, node 7897, PTP off, one
slot "LX12 Rehearsal"), the viewer beside it capped `cap_sys_nice=ep` as
the package's is. A PyroWave route to a quiet group through IS-05, then
the Bench restarted 8 times.

Before (the dev install's binaries, main):

    routed LX12 Rehearsal over IS-05: HTTP 200
    restart 1..8: window came back, NOT up 5 s later   (all eight)
    slot note: LX12 Rehearsal is showing 239.21.99.12:5004.
    kernel: lunalux-viewer-[…]: segfault at 0 ip 0000000000000000 … error 14   (9 times)

After (this branch):

    routed LX12 Rehearsal over IS-05: HTTP 200
    restart 1..8: window came back, still up 5 s later   (all eight)
    after: 8 of 8 came back, 8 stayed up; kernel-logged crashes: 0

Note the "before" slot note: Bench still said the slot was showing,
with its window dead.

## A window that dies after opening is said in Connections

This branch, the same scratch Bench, its window sent SIGABRT:

    2s: LX12 Rehearsal's window stopped: the viewer crashed. Open the window
        again from Connections; if it keeps happening, the crash report
        names where. | window: False

(SIGSEGV sent with `kill` does not do: Rust's stack-overflow handler
returns from a signal nobody faulted into, and the process carries on.)

## The launch token — `activation-token-wayland-debug.txt`

`WAYLAND_DEBUG=client`, `XDG_ACTIVATION_TOKEN=lx12-test-token`: main sets
the app_id and never redeems the token; this branch sends
`xdg_activation_v1.activate("lx12-test-token", …)`. Whether GNOME then
ends the spinner and shows the Dock entry is the owner's step 3.

## prerm and capped processes

A capped copy (`cap_sys_nice=ep`, in a home folder — /tmp is nosuid, so
capabilities there are ignored) of a binary named like a packaged one:

    user readlink: denied
    as user: []
    as root: [1139333 ] expected 1139333

prerm, which runs as root, finds it; the old check, reading /proc as the
owner, could not see any packaged process — which is also why its
evidence missed that the bench day's grid launch ran the dev viewer
(journal: `_EXE=/home/engineer/.local/bin/lunalux-viewer-dev`).
