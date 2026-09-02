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
  green gate re-runs the affected crate, not the world. **Never run two `cargo test` invocations at once** — the
  liveness-sensitive tests (`dies_with_parent`) fail under that load and
  the failures are false.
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
