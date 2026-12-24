# Building and testing

LunaLux is one Cargo workspace.
It builds on an Apple Silicon Mac and on x86-64 Linux.
It needs no system libraries to build.

## What you need

| | Mac | Linux |
|---|---|---|
| A linker | `xcode-select --install` | `sudo apt install git build-essential` |
| Rust | [rustup](https://rustup.rs) | [rustup](https://rustup.rs) |
| Faster tests (optional) | `brew install cargo-nextest` | `cargo install cargo-nextest` |

`rust-toolchain.toml` pins the compiler. rustup fetches that version by itself on the first build.

A desktop Ubuntu already has the Wayland, X11 and Vulkan pieces the windows load at run time.
A headless box builds and tests everything, but has no window to open.

## Build

```sh
cargo build                 # everything, debug
cargo build --release       # what the packages ship
cargo test -p st2110-core   # one crate's tests
```

## The gate: run it before a pull request

```sh
scripts/test-gate.sh
```

This is "the test suite". It runs every test in the workspace, with all features:

- through `cargo nextest` when it is installed, plus the doc-tests;
- through plain `cargo test` when it is not.

Warm, it takes about 20 seconds with nextest. Cold, about 2–3 minutes.
If it takes far longer, something else is using the machine.
The gate says so: it waits for another build to finish first, and warns about a large `target/`.

Only one gate runs on a machine at a time. A second one waits for the first.

While you work, test only the crate you changed. Run the gate once, at the end.

### The same gate on Linux

```sh
scripts/linux-gate.sh <host>
```

From a Mac, this copies your working tree to a Linux machine over SSH, runs the gate there, and streams the result back.
It exits with that gate's status. Commit first: `.git` is not copied.

Run it whenever you touch code under `#[cfg(target_os = …)]`.

### There is no CI

The project does not run hosted CI.
The gates above are the quality bar.
A pull request says which of them were green, and on what.
If you have no Linux machine, say so; a maintainer runs that one.

### Tests that need hardware

- **GPU tests** (`crates/lunalux-view`) need Metal or Vulkan.
  Without one they skip, and say the shader was **not** validated.
- **Timing tests** that assert a fact about real hardware are not in the gate.
  They are in `scripts/bench-timing.sh`.
- **Settings' page** has its own check: `python3 scripts/ui-render-check.py`.
  It renders the page in headless Chrome behind a fake API.
  It is opt-in and prints SKIPPED without Chrome.

Tests never read your own settings file.
Every test that starts a LunaLux binary points it at a settings path that does not exist.

## Packages

| Command | Makes |
|---|---|
| `bash scripts/package.sh` | `dist/LunaLux-<version>.pkg`, the Mac installer |
| `bash scripts/release.sh` | `dist/lunalux-<version>-macos-arm64.tar.gz`, the same build for terminal installs (`./install.sh`) |
| `bash scripts/build-deb.sh` | `dist/lunalux_<version>_amd64.deb`, the Ubuntu package. [scripts/deb/README.md](../scripts/deb/README.md) explains what it does |

The version comes from `git describe`.

### One signing identity per release Mac

Builds are not signed with an Apple Developer ID.
Without a stable identity, macOS treats every build as a new app and asks for Local Network access again.
Run this once on the Mac that builds releases:

```sh
bash scripts/make-signing-identity.sh
```

It puts a self-signed "LunaLux Dev" certificate in the login keychain.
Every build after that keeps macOS's answers.

If prompts from older, unsigned builds have piled up on a Mac:

1. Quit the LunaLux apps. Click **Don't Allow** on each old prompt still on screen.
2. Clear the old folder answers:
   ```sh
   for id in org.lunalux.engine org.lunalux.bench org.lunalux.multiview org.lunalux.viewer; do
     tccutil reset SystemPolicyDesktopFolder "$id"
   done
   ```
3. Install a signed build. Open LunaLux, and allow **Local Network** once.

## Keeping a dev machine current

These install the latest build for your own account. No admin password, no installer.

| | |
|---|---|
| Mac | `bash scripts/dev-update.sh` installs the latest release into `~/Applications/LunaLux`. `setup` says what it will do first |
| Linux | `bash scripts/linux-dev-update.sh` clones or pulls, builds, and installs into `~/.local/bin`. `setup` lists what the machine is missing |

They do not mix with the `.pkg` or `.deb`. Use one or the other on a machine.
[linux-dev-box.md](linux-dev-box.md) lists where a Linux dev box keeps each file.

## Where results go

A binary run from `target/` writes its results into this checkout's `fixtures/validation/`.
An installed one writes to `~/Library/Application Support/LunaLux/results` on a Mac, or `~/.local/share/lunalux/results` on Linux.

## A run's log

Every tool can write one run's diagnostics to one file, with `--log` (or `--log <path>`).
It is off unless asked, and costs nothing when off.
The file is JSON Lines.
The first line carries the build, the machine, the settings and every network interface, so the file makes sense on another computer.
The last five runs per tool are kept.
In Settings, it is the **Run log** switch on **System**.
