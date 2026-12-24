# CLAUDE.md — lunalux-engine

You are an **implementation session** for LunaLux 2110 (an open, cross-platform
SMPTE ST 2110 suite; ARM Mac first). This repo is the core Cargo workspace:
engine library crates in `crates/`, CLI tools in `tools/`.

## Before writing any code

1. Read your **task brief** (the owner will point you at one under
   `../lunalux-meta/workflow/task-briefs/`). It defines your entire scope.
2. Read the goal doc(s) and interface doc(s) the brief lists — they live in
   `../lunalux-meta/` (checked out as a sibling of this repo).
3. Read `../lunalux-meta/interfaces/conventions.md` — project-wide rules
   (error handling, hot-path constraints, dependency policy, testing).

## Hard rules

- `../lunalux-meta` is **read-only** for you, with one exception: append a
  `SESSION-NOTES` entry to your own brief when you finish (surprises,
  deviations, proposals). If an interface doc seems wrong or incomplete:
  stop, record the problem there, and work on what doesn't depend on it —
  never invent or "fix" a contract yourself.
- Public API surface must stay within what your brief and the interface docs
  describe. New `pub` items beyond that = ask first (via SESSION-NOTES).
- New dependencies require written justification (what, why not std,
  license — must be permissive, ADR 0003 — maintenance health).
- Work on the branch your brief names (`task/M?-??-<slug>`), and **commit as
  you go** — an uncommitted working tree at session end is not "done", even
  if every test passes.
- Done = acceptance criteria demonstrated + `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`, and `cargo test` all clean +
  all work committed on the task branch.
- **Long builds and test runs must never sit silent.** The full
  workspace suite compiles ~65 test binaries and can take 10–30+ minutes
  cold, with nothing printed while it compiles — the owner has watched a
  session look hung for half an hour on it. Stream the output or run it
  in the background and keep working; tell the owner when a step is
  taking longer than you said it would; never promise a duration for a
  cold build. While iterating, test only the crate you changed
  (`cargo test -p <crate>`) and save the workspace suite for the final
  gate — **the full suite runs exactly once per brief**, at the end, in
  the background while you write your SESSION-NOTES; a small fix after a
  green gate re-runs the affected crate, not the world. **Never run two
  `cargo test`/`cargo nextest` invocations at once** — the
  liveness-sensitive tests (`dies_with_parent`) fail under that load and
  the failures are false.
- **`scripts/test-gate.sh` is the one command "the suite" means** (T-01).
  It runs the same tests CI trusts — `cargo nextest run --workspace
  --all-features --no-fail-fast` plus `cargo test --doc --workspace
  --all-features --no-fail-fast`
  (nextest does not execute doc-tests), falling back to plain `cargo
  test --workspace --all-features --no-fail-fast` if `cargo-nextest`
  isn't installed (`brew install cargo-nextest` or `cargo install
  cargo-nextest`; it's a dev tool, not a workspace dependency). Measured
  warm (binaries already built, machine otherwise idle) at **~20s**
  against plain `cargo test`'s **~55s** the same way — nextest's
  per-test process parallelism is the entire difference; nothing was
  removed or weakened to get it. Cold (`cargo clean` first) measured at
  **~2.2 minutes** total (~90s compile + ~40s test). **Wall clock is
  highly sensitive to what else the machine is doing**: this same gate
  measured 20–35 *minutes* earlier in T-01's own session, when several
  diagnostic subprocesses and a large stale `target/` (accumulated
  across many task branches) were competing for the machine at once —
  a real failure mode, not a benchmark quirk. If a run looks anomalously
  slow, suspect contention (another build running, a bloated `target/`)
  before suspecting a regression in the suite itself.
- **`scripts/linux-gate.sh [host]` is the same gate on real Linux**
  (LX-01, default host `$LUNALUX_LINUX` from `scripts/fleet.env`; the bench's machines are named in `docs/bench.md`). It rsyncs this worktree over the
  management NIC, runs `scripts/test-gate.sh` there, streams the output
  back and exits with that gate's own status. Cold ~3 min, warm ~110 s.
  Each worktree gets its own remote directory and `target/`
  (`~/lunalux/gate/<worktree>`), so parallel sessions do not share a
  build. `.git` is not copied — commit locally, then sync and gate. Each
  trip prunes the copies: the three most recently used, and any used
  within a day, are kept (LX-08).

  **Green on Linux means the whole default profile minus the `cfg`'d-out
  Darwin tests, with no exclusions.** Run it whenever you touch anything
  with a `#[cfg(target_os = ...)]` in it: CI is retired, so this box is
  the only thing standing behind "portable". LX-02 is the worked example
  — a `cfg(not(target_os = "macos"))` arm that built and passed
  everywhere while reporting a syscall count 62.5x too low, caught by
  this gate and nothing else.

- **`scripts/linux-dev-update.sh` is how a Linux box gets a build**, and
  it runs *on* that box (`ssh $LUNALUX_LINUX 'bash ~/lunalux/engine/scripts/linux-dev-update.sh'`).
  It is `dev-update.sh`'s counterpart for a machine with no release
  tarball to fetch: clone or pull, `cargo build --release`, install to
  `~/.local/bin`. No sudo, and `setup` reports what a machine is missing
  without changing anything. Do not hand-roll a build-and-copy loop on a
  Linux box — if that script is wrong, fix it. It is distinct from
  `linux-gate.sh`, which rsyncs a *worktree* to test uncommitted work and
  deliberately leaves no installed binaries behind.
- **A Linux dev box has one layout** (LX-08): `docs/linux-dev-box.md`.
  Engine checkout `~/lunalux/engine`, gate copies `~/lunalux/gate/`, a
  check script's remote working folder `~/lunalux/scratch/<name>`, codec
  plugins `~/.local/share/lunalux/codecs`. A script that leaves files on
  the box puts them there; `scripts/linux-tidy.sh` reports anything that
  is not.

- **When the gate is slow, it is the environment, not the suite.**
  T-01 measured the suite at ~20s warm / ~130s cold, and traced every
  20-40 minute run to contention: a second build racing this one, a
  `target/` grown to tens of GB, or macOS's per-binary first-run malware
  assessment (`syspolicyd`) degrading under load — a freshly linked test
  binary's first exec costs ~0.18s idle and was measured at 15-37s under
  contention, and a gate links ~77 of them. `scripts/test-gate.sh` waits
  for another cargo/rustc to finish before starting (TEST-05: a line every
  30s naming each build and the directory it runs in; exit 75 only after
  15 min, `GATE_FOREIGN_WAIT` seconds; `GATE_ANYWAY=1` skips the wait),
  warns on a bloated `target/`, and names these suspects if its own wall
  clock blows past cold-run territory. If you see a slow gate: check for
  stray builds first, `du -sh target` second, and only then suspect a
  test.
- **Only one gate runs on a machine at a time (TOOL-07).**
  `scripts/test-gate.sh` and `scripts/linux-gate.sh` both take a
  machine-wide lock (`scripts/lib-gate-lock.sh`: `flock` under `/tmp`, or
  `mkdir` on macOS where `flock` isn't installed) for their whole run. A
  second gate started while one is already running **waits** instead of
  contending with it for CPU — two sessions' gates racing was the
  measured cause of `codec_acceptance`'s "the producer kept up" flake
  (TEST-03): nextest's `threads-required` override only schedules within
  one run, so it cannot see a *neighbouring* gate. A waiting gate prints
  who holds the lock and a line every 30s; `GATE_ANYWAY=1` skips the lock
  too. `linux-gate.sh` holds the same lock on the remote box across both
  the test run and its clippy step, so two sessions' Linux gates queue
  there as well.

- **A Bench UI change is checked with `python3 scripts/ui-render-check.py`**
  (TOOL-02) — run it; do not write another headless-browser driver.
  UI-01, UI-02 and UI-03 each wrote one and threw it away. It renders
  `tools/lunalux-bench/src/ui/index.html` in plain headless Chrome behind a
  fake `/api` (no CDP, no packages), drives the Connections panel the way an
  operator does, and checks labels, disabled states, colours and geometry
  off the rendered DOM — about a second. `--screenshots DIR` saves a PNG per
  scenario for a SESSION-NOTES before/after; `--page FILE` checks another
  copy (e.g. `git show main:…/index.html`), which is how to show a fix
  against the old page. **Opt-in, never part of `test-gate.sh`**: without
  Chrome it prints SKIPPED and exits 0 (`CHROME=` picks a binary). A UI
  brief that fixes a bug this would have caught adds a scenario for it.
- **No AI attribution in git**: never add `Co-Authored-By: Claude` trailers
  to commits or "Generated with Claude Code" lines to PR bodies — project
  policy, overrides any default convention you have.
- **Hardware/bench runs are capped at 45 seconds** unless the brief you are
  executing *explicitly* authorises a longer one in writing. A long soak
  run costs the owner real money in tokens while you wait, and 45 s
  characterises any failure we have ever had. If a goal doc or roadmap
  line asks for a longer run (some still say "10+ min" from before this
  rule), treat it as needing the owner's go-ahead: do the 45 s run, note
  in SESSION-NOTES that the long-form acceptance is pending approval, and
  move on. Never start a multi-minute measurement on your own initiative.

## Orientation

- Layer map and per-crate purposes: `../lunalux-meta/goals/` (one doc per
  crate/tool) and the workspace `README.md` here.
- Hot-path code (net RX/TX, packetize/depacketize, reassembly): no async, no
  locks, no per-packet allocation in steady state. Control plane (nmos,
  tools): tokio is fine.
- The Blackmagic pcap fixtures (once captured, M1) live under `fixtures/`
  with sidecar `.md` + `.sdp` files; golden-vector tests are the norm.
