# `shaders/` — the shared WGSL library

ADR 0004 puts GPU pixel-format conversion in WGSL, written once and reused
by every consumer: the M3 dev viewer, the OBS plugins at M5, the Viewer app
whenever its GUI framework is chosen. This directory is that shared home,
at the workspace root rather than inside any one crate, because none of
those consumers owns it.

| File | What it does |
| --- | --- |
| `unpack_ycbcr422_10.wgsl` | YCbCr 4:2:2 10-bit pgroups → RGBA8, BT.709 narrow range. Compute shader, one invocation per pixel group. |

## Rules

- **The CPU reference is the contract.** Every shader here that has a
  pixel-math equivalent in `st2110-core` states which module it mirrors and
  is validated against it by a checked-in test that runs both paths over
  the same bytes. `tools/lunalux-viewer-dev/tests/shader_cpu_parity.rs` is
  that test for the unpack shader.
- **Constants are copied, not re-derived.** A matrix coefficient in a
  shader names the `st2110-core` constant it came from, so the two cannot
  drift apart unnoticed.
- **Shaders are included with `include_str!`**, so a change here is a
  rebuild, and a syntax error is a test failure rather than a runtime
  surprise in one consumer.
