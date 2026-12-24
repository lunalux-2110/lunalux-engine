# A Linux dev box: where LunaLux keeps things

*Machine names: see `docs/bench.md`.*

This is the one layout for a Linux box that builds LunaLux from source. A script that leaves files on the
box puts them here. `scripts/lib-linux-layout.sh` holds the same paths as
code; change the two together.

## The layout

| Path | What | Written by |
|------|------|------------|
| `~/lunalux/engine` | The dev checkout: a real git clone, on `main`. | `linux-dev-update.sh` (clone, pull, build) |
| `~/lunalux/codec-pyrowave` | The codec build the installed plugin came from. | the codec repo's `scripts/linux-build.sh` |
| `~/lunalux/gate/<worktree>` | One copy per worktree gated here, with its own `target/`. Build scratch, not a checkout (no `.git`). | `linux-gate.sh`, `build-deb.sh` |
| `~/lunalux/scratch/<name>` | A check script's working folder on the box (`lx03`, `lx05`, `lx06`, a spike's). Yours to empty. | `lx0*-check.sh`, `spikes/lx01/run.sh` |
| `~/.config/lunalux/` | Settings: `config.toml`, Viewer's windows, the node's saved state. | the engine (`lunalux-config`) |
| `~/.local/share/lunalux/` | Results (`results/`) and `bench.log`. | the engine (`lunalux-config`) |
| `~/.local/share/lunalux/codecs/` | Codec plugins (`*.so`). | you, or `linux-dev-update.sh` moving an old one |
| `~/.local/bin/` | The installed binaries, plus `lunalux-settings-open`, `lunalux-settings-window` and the `lunalux-bench` alias (0.3's name for `lunalux`, for one release). | `linux-dev-update.sh` |
| `~/.local/share/applications/`, `~/.local/share/icons/` | The app-grid launchers and their icons. | `linux-dev-update.sh` |
| `~/.config/systemd/user/lunalux.service` | The engine's user service (`lunalux-bench.service` before 0.4; an update takes that away). | `linux-dev-update.sh` |

The last five are the XDG places every desktop app uses. They hold
nothing but LunaLux's own files under LunaLux's own names.

`$XDG_CONFIG_HOME` and `$XDG_DATA_HOME` move the config and data folders
when they are set to an absolute path, exactly as the XDG spec says.
LunaLux itself never sets them.

### Codecs are in the XDG data folder

Older builds looked in the Mac's folder on every platform, so an older
box may have a `~/Library/Application Support/LunaLux/codecs` of its own. Off the Mac it now looks in `~/.local/share/lunalux/codecs`, beside
the results. On the Mac nothing changed.

Install a plugin you built:

```sh
mkdir -p ~/.local/share/lunalux/codecs
cp ~/lunalux/codec-pyrowave/build/lunalux-codec-pyrowave.so ~/.local/share/lunalux/codecs/
lunalux-probe codecs        # says what loaded, and why anything did not
```

`--codec-dir` still overrides it, for tests.

## Gate copies are pruned

Every `linux-gate.sh` trip ends by pruning the copies:

- The **three most recently used** are kept, however old.
- Anything **used within a day** is kept. Another gate run may be syncing
  into it right now, and the sync runs outside the gate lock.
- The rest are removed. They are renamed out of reach under the machine's
  gate lock (`scripts/lib-gate-lock.sh`), so no gate is running at that
  moment, and deleted after the lock is released.

"Used" is the time on `.gate-used`, a file each trip touches in its copy
(and excludes from the sync). The copy's folder cannot say: `rsync -a`
gives it the worktree's own dates.

A removed copy costs its worktree one cold build (~3 min) the next time
it is gated.

## Moving an older box over

`linux-dev-update.sh` moves the two things that cannot move while they
are in use by something else:

- a checkout at `~/lunalux-engine` is renamed to `~/lunalux/engine`. The
  first build after the move recompiles the workspace's own crates.
- plugins in `~/Library/Application Support/LunaLux/codecs` are moved to
  `~/.local/share/lunalux/codecs`. This happens after the new binaries are
  installed and before the engine is restarted, so the running engine
  never looks in an empty folder. The empty `~/Library` goes with them.

`linux-dev-update.sh setup` says whether either is waiting.

Everything else is `scripts/linux-tidy.sh`:

```sh
bash ~/lunalux/engine/scripts/linux-tidy.sh             # report; changes nothing
bash ~/lunalux/engine/scripts/linux-tidy.sh --apply     # ask about each item
ssh -t <host> 'bash ~/lunalux/engine/scripts/linux-tidy.sh --apply'   # from the Mac
```

It lists what is outside the layout and, with `--apply`, asks about each
item: remove it, move it to `~/lunalux/scratch` (`s`), or leave it (the
default). It only offers what it recognises as LunaLux's. Anything else in
the home folder is named and left alone. Stale gate copies are offered by
the same rule as the prune, and removed under the gate lock.

The old gate folder `~/lunalux-gate` drains by itself. A branch cut before
this layout still gates there until it takes `main`; its copies are pruned like
any other, and the folder is removed when its last copy goes.

## Capped binaries run in secure-execution mode

`linux-dev-update.sh` and the `.deb` grant file capabilities:
`cap_sys_nice` to `lunalux-viewer-dev`, `lunalux-multiview`,
`lunalux-probe` and `lunalux-pattern`, and `lunalux` (the engine) also
`cap_net_admin` and `cap_net_bind_service`. A binary with file capabilities runs with
`AT_SECURE` set, and that changes what its environment can do:

- **The dynamic loader ignores `LD_LIBRARY_PATH`, `LD_PRELOAD` and the
  rest of `LD_*`.** glibc also drops `TMPDIR`, so temporary files go to
  `/tmp`.
- **The Vulkan loader ignores `VK_*` overrides** (`VK_ICD_FILENAMES`,
  `VK_DRIVER_FILES`, `VK_LAYER_PATH`, `VK_INSTANCE_LAYERS`, ...). It reads
  its environment with `secure_getenv`, so it also skips the per-user
  folders and finds ICDs and layers only in the system ones
  (`/usr/share/vulkan`, `/etc/vulkan`). The NVIDIA driver's ICD is there.
- **The codec is found by absolute path**, from `$HOME`, which glibc
  leaves alone, so the plugin still loads.
- **The process is not dumpable**: no core file, and attaching `gdb` or
  `perf` to it needs root.

To debug with any of those, run an uncapped copy: a build straight out of
`target/`, or `cp ~/.local/bin/lunalux-viewer-dev /tmp/` (a copy does not
keep the capabilities). `getcap ~/.local/bin/*` shows which are capped.

## Tuning

Real-time priority, receive CPUs and rings, the multicast route and locked
GPU clocks are the same on a dev box as on an operator's machine:
[linux.md](linux.md#tuning).
