# P-07 — a viewer must actually die when its parent does

`bash scripts/p07-parent-watch.sh`, on the dev Mac, 2026-09-03.

A real `lunalux-bench` launches a real `lunalux-pattern` and a real
`viewer-dev` through its own launcher (the Test Pattern Sender panel with
"watch" ticked), and is then `kill -9`ed — the worst case, no signal and
no chance for Bench to reap anything. Everything is on `lo0`, so the
sender's multicast never leaves the machine. About twenty seconds, inside
the project's 45 s cap.

## Result

`ps-before.json` is `/api/ps` with all three up, each child correctly
`started_by: lunalux-bench (pid 67346)`. `pgrep-after.txt` is empty.

```
bench pid       67346  (kill -9)
viewer-dev      67444  followed its parent down in 0.04s
lunalux-pattern 67368  followed its parent down in 0.04s
```

## What the same run did before the fix

The first run of this harness, against the build that had only P-07's
`_exit` change, **reproduced R-35's ghost exactly**:

```
viewer-dev pid  63421  gone at never
viewer-dev: STILL RUNNING 15s after its parent was killed
```

and a minute later it was still there, parented to launchd, burning a
core, with a `--watch-parent 63308` on its command line naming a pid that
no longer existed:

```
  PID  PPID STAT  %CPU ELAPSED COMMAND
63421     1 S      9.2   01:22 target/release/viewer-dev … --watch-parent 63308
```

`sample(1)` on it named the cause. Every thread was accounted for —
`com.apple.main-thread`, `lunalux-rx`, `lunalux-session-0`,
`com.apple.NSEventThread`, `viewer-render` — except one:

```
773 Thread_20430519   DispatchQueue_1: com.apple.main-thread  (serial)
773 Thread_20430578: lunalux-rx
773 Thread_20430579: lunalux-session-0
773 Thread_20430598: com.apple.NSEventThread
773 Thread_20430621: viewer-render
```

There is no `watch-parent` thread. It had not wedged in `exit()`, which
was the hypothesis; it was **gone**. `eprintln!` panics when the write
fails, the write fails with `EPIPE` the moment Bench dies holding the
read end, and the panic unwound the watcher thread one line before it
reached its exit. See `stderr-pipe-experiment/` for the controlled
version of that, and the task brief's SESSION-NOTES for the argument.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-07-parent-watch-hard-exit/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-07-parent-watch-hard-exit/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-07-parent-watch-hard-exit/`.*
