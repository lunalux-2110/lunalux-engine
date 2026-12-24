# Contributing to LunaLux

Thank you for looking. Issues and pull requests are welcome.

## Before you start

- For a bug, open an issue with what you did, what you saw, and the machine.
  A run log helps most: start the tool with `--log`, or switch on **System → Run log** in Settings, and attach the file.
- For a feature or a larger change, open an issue first.
  Design choices are recorded by the maintainers as decisions;
  [docs/architecture.md](docs/architecture.md) summarises them. A change against one needs a talk first.

## Build and test

[docs/building.md](docs/building.md) has the toolchain and the build.
While you work, test the crate you changed:

```sh
cargo test -p <crate>
```

Before you open a pull request, run the gate once:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
scripts/test-gate.sh
```

If you touched code under `#[cfg(target_os = …)]`, also run `scripts/linux-gate.sh <host>` on a Linux machine.
There is no hosted CI. Say in the pull request which gates you ran, and on what.

## Making the change

- **One branch per change.** Keep a pull request to one subject.
- **Stage by path.** `git add <file> …`, never `git add -A` or `git add .`.
  This keeps build output, logs and local settings out of commits.
- **Commits carry the author's name only.** No generated-by lines and no co-author trailers for tools, of any kind.
- **Write the commit subject as what changed**, in plain words: `a wall tile goes black at once when its stream stops`.
- **Tests come with the change.** A bug fix carries a test that failed before it.
- **No new dependency without a reason** in the pull request: what it is, why not the standard library, its licence (permissive only: MIT, Apache-2.0, BSD or similar) and its health.
- **Hot paths stay lean.** Send, receive and reassembly code takes no locks and allocates nothing per packet.

## Words on screen

Text an operator reads is short sentences, one idea each, with line breaks.
A machine, node, sender or receiver is named by the machine's host name first.
A refusal says what is wrong and what to do, in one sentence.

## Where things live

| | |
|---|---|
| `crates/` | The library |
| `tools/` | The engine, the apps' processes, and the command-line tools |
| `shaders/` | The shared WGSL pixel conversions |
| `scripts/` | The gates, the packages, the dev updaters, the hardware checks |
| `docs/` | Everything a user or contributor reads |
| `fixtures/` | Test inputs, and each hardware run's summary |
| `research/` | Notes from measurement work, kept for the reasoning |

## Licence

By contributing you agree that your work is licensed as the project is: MIT OR Apache-2.0.
The OBS plugin uses this code under MIT, so nothing here may make the MIT arm unavailable.
