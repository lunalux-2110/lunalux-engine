# A Linux dev box: where LunaLux keeps things

*Machine names: see `docs/bench.md`.*

LX-08. The owner, after the 2026-09-26 bench day: "The brain has lunalux
files all over." This is the one layout for a Linux box that builds
LunaLux from source (the-brain today). A script that leaves files on the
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
| `~/.local/bin/` | The installed binaries, plus `lunalux-settings-open`, `lunalux-settings-window` and the `lunalux-bench` alias (R-41: 0.3's name for `lunalux`, for one release). | `linux-dev-update.sh` |
| `~/.local/share/applications/`, `~/.local/share/icons/` | The app-grid launchers and their icons. | `linux-dev-update.sh` |
| `~/.config/systemd/user/lunalux.service` | The engine's user service (`lunalux-bench.service` before 0.4; an update takes that away). | `linux-dev-update.sh` |

The last five are the XDG places every desktop app uses. They hold
nothing but LunaLux's own files under LunaLux's own names.

`$XDG_CONFIG_HOME` and `$XDG_DATA_HOME` move the config and data folders
when they are set to an absolute path, exactly as the XDG spec says.
Nothing on the-brain sets them.

### Codecs are in the XDG data folder

Before LX-08 the codec host looked in the Mac's folder on every platform,
so the-brain had a `~/Library/Application Support/LunaLux/codecs` of its
own. Off the Mac it now looks in `~/.local/share/lunalux/codecs`, beside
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
- Anything **used within a day** is kept. Another session may be syncing
  into it right now, and the sync runs outside the gate lock.
- The rest are removed. They are renamed out of reach under the machine's
  gate lock (`scripts/lib-gate-lock.sh`), so no gate is running at that
  moment, and deleted after the lock is released.

"Used" is the time on `.gate-used`, a file each trip touches in its copy
(and excludes from the sync). The copy's folder cannot say: `rsync -a`
gives it the worktree's own dates.

A removed copy costs its worktree one cold build (~3 min) the next time
it is gated. Before this rule, the-brain held 25 copies, 330 GB of a
458 GB disk.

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
ssh -t the-brain 'bash ~/lunalux/engine/scripts/linux-tidy.sh --apply'   # from the Mac
```

It lists what is outside the layout and, with `--apply`, asks about each
item: remove it, move it to `~/lunalux/scratch` (`s`), or leave it (the
default). It only offers what it recognises as LunaLux's. Anything else in
the home folder is named and left alone. Stale gate copies are offered by
the same rule as the prune, and removed under the gate lock.

The old gate folder `~/lunalux-gate` drains by itself. A branch cut before
LX-08 still gates there until it takes `main`; its copies are pruned like
any other, and the folder is removed when its last copy goes.

## Capped binaries run in secure-execution mode

`linux-dev-update.sh` and the `.deb` grant file capabilities (LX-09):
`cap_sys_nice` to `lunalux-viewer-dev`, `lunalux-multiview`,
`lunalux-probe` and (LX-14) `lunalux-pattern`, and `lunalux` (the engine) also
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

## Real-time priority: who outranks whom

Linux has no counterpart of the Mac's time-constraint reservation. What
keeps LunaLux's timing threads running on a busy box is `SCHED_FIFO`, in
one ladder (`lunalux-net`'s `sys.rs`):

| Thread | `SCHED_FIFO` | Why there |
|---|---|---|
| Receive reader (`lunalux-rx`) | 30 | Drains the socket. Nothing may starve it (LX-13). |
| Receive session | 25 | Drains the reader's queue. |
| Sender pacer (`lunalux-tx`) | 20 | Holds the 1 ms marks (LX-14). Below receiving, so a box that sends and shows never loses packets on the way in. |
| What feeds a pacer: sender session, a pattern's frame loop, a view's audio pump | 15 | Below the pacer it feeds. |

A thread gets its class only if the binary has `cap_sys_nice` or the
user an `RLIMIT_RTPRIO` at least that high. Otherwise it runs at ordinary
priority, and a sender says so once: on stderr, and on its row in
Settings. `ps -L -o tid,cls,rtprio,comm -p PID` shows what the kernel
granted (`FF` is FIFO, `TS` is ordinary).

**OBS on Linux** is not ours to capture. Its LunaLux output asks for the
same priorities from inside OBS's process, and is refused unless the user
may have them. The way to grant it without touching OBS's binary is a
limit for a group:

```sh
echo '@lunalux - rtprio 30' | sudo tee /etc/security/limits.d/90-lunalux-rtprio.conf
sudo groupadd -f lunalux && sudo usermod -aG lunalux "$USER"
# log out and back in; `ulimit -r` then says 30
```

Capping `obs` itself (`setcap cap_sys_nice=ep /usr/bin/obs`) also works,
but puts OBS in secure-execution mode (above), which changes how it finds
its own plugins and libraries.

## Receive work on CPUs of its own (LX-16)

A network card's receive work (the NET_RX softirq) runs on the CPU its
queue's interrupt is delivered to. **A receiver on that CPU loses
packets**: the softirq always wins the CPU, and a 1080p60 reader at ~50 %
of a core does not fit beside it. On the-brain each 1080p60 flow's softirq
took 31-36 % of its CPU, and a wall of four sources lost 25,000-47,000
packets a tile in 34 s. Kept off those CPUs, it lost none.

So the media NIC's interrupts go to a few named CPUs, and LunaLux keeps
its receive threads (readers, sessions, decoders) on the others:

| | Where | Set by |
|---|---|---|
| The interrupts | two cores (both threads) per 10 Gb/s of media link, at most half the CPUs; the-brain: `0-1,8-9` | `lunalux-receive-cpus`, from `/etc/lunalux/receive-cpus.conf` (`interfaces=`, `interrupt_cpus=`) |
| The readers | every other CPU | LunaLux, from where the interrupts actually are; `reader_cpus=` in the same file, or `LUNALUX_RX_CPUS` for one process (`auto`, `off`, a CPU list) |
| The receive ring (LX-17) | 2048 descriptors, or the card's largest if smaller | `lunalux-receive-cpus`, `rx_ring=` in the same file (`keep` leaves it) |

```sh
lunalux-receive-cpus show                # where everything is (no root)
sudo lunalux-receive-cpus apply          # pin as the conf says, now
sudo lunalux-receive-cpus unpin          # back on every CPU, and the rings back to their size
```

The `.deb` does it at install and at every boot (`lunalux-receive-cpus.service`).
At boot it runs before LunaLux starts, and waits for a ring change's link
drop to end (LX-18): the headless engine is ordered after it, and the
desktop's user service runs `lunalux-receive-cpus wait` first.
On a source-built box `linux-dev-update.sh` asks sudo to run
`scripts/deb/lunalux-receive-cpus install`, which does the same from
`/usr/local/bin`; `linux-dev-update.sh setup` says where they are.
irqbalance, where it runs, is given the script as its `--policyscript`,
which bans those interrupts and leaves it the rest.

Readers are placed only when the interrupts are on at most half the CPUs.
A NIC with a queue per CPU and nothing pinned (the-brain before LX-16)
leaves no CPU free of them, and Settings' Machines says "receive work on
every CPU" in red. A real-time session on a softirq CPU starves the
kernel's `ksoftirqd` too, which is why sessions follow the readers: with
only readers placed, the NIC dropped 225 packets for want of a descriptor.

**The ring** (LX-17) is the card's room to wait for that softirq. The
X540 ships with 512 descriptors a queue, ~2 ms of a 1080p60 flow; a
softirq CPU held up longer than that and the card drops
(`rx_no_dma_resources`), whatever the socket has room for. On the-brain,
pinned, four sources lost 54-4,464 packets in 34 s at 512 (three runs of
three) and none at 2048, 4096 or 8192. A deeper ring holds more memory: each queue gets it, and at MTU
9000 each descriptor holds a large buffer (see LX-17's SESSION-NOTES for
the-brain's figures). Changing it resets the link for ~6 s, so `apply`
changes it only when it differs, and records the size it found
(`/var/lib/lunalux/receive-rings`) for `unpin`. Settings shows "receive
CPUs 0-1,8-9 · rings 2048", and the ring in red when it is shorter.

Only the queues' interrupts count, by their handlers' names (ens6's are
`ens6-TxRx-N`): the misc vector, named `ens6`, keeps its old CPU until it
next fires, and is not where packets are received.

## Sending: segmented, and the multicast route

A Linux sender hands the kernel each run of equal-sized packets as one
segmented message (`UDP_SEGMENT`, MV-22); the NIC cuts it back into
packets. `ethtool -k ens6 | grep udp-segmentation` says whether the card
does that in hardware (the-brain's X540 does); without it the kernel does
it, still far cheaper than one packet at a time. A run says which path it
took: `sendmmsg-segmented`, or `sendmmsg` on a kernel that refused it.

**An operator's option, not something LunaLux sets:** with no route for
the multicast range, Linux sends every multicast packet by the default
route and builds a fresh route for it each time. A route for the range on
the media NIC lets the kernel keep one:

```sh
sudo ip route add 224.0.0.0/4 dev ens6       # until the next boot
# for every boot, add it to the NIC's netplan / NetworkManager profile
```

It matters less since segmented sends (one route per ~54 packets, not per
packet), and a box whose default route already points at the media
network does not need it.

**The CPU governor does not matter to a sender.** LX-14 measured
`schedutil` (Ubuntu's default) against `performance` on the-brain: a
1080p60 pattern missed no 1 ms marks under either, and a 4K50 one missed
as many under both. Leave it. To try it anyway:
`sudo cpupower frequency-set -g performance`, and `-g schedutil` to put
it back.

## A dedicated core: locking the GPU clocks

The NVIDIA driver lowers the GPU's clocks when it is lightly loaded, and
a 4K decode then takes about twice as long. LX-09 made the default fast
enough with no lock (1080p60 2.15 ms, 4K60 5.45 ms, no loss). On a box
that is a dedicated production core, where idle power does not matter,
the operator can choose to lock them:

```sh
sudo nvidia-smi -lgc 1200,2100     # lock graphics clocks to 1200-2100 MHz
sudo nvidia-smi -rgc               # undo
```

That roughly halves 4K decode time, and raises idle power. The lock does
not survive a reboot or the driver unloading. To make it permanent, use a
root unit, e.g. `/etc/systemd/system/lunalux-gpu-clocks.service`:

```ini
[Unit]
Description=Lock the GPU clocks for LunaLux decode
After=nvidia-persistenced.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/nvidia-smi -lgc 1200,2100
ExecStop=/usr/bin/nvidia-smi -rgc

[Install]
WantedBy=multi-user.target
```

then `sudo systemctl enable --now lunalux-gpu-clocks.service`. On a
headless box, also turn on persistence mode (`sudo nvidia-smi -pm 1`, or
`nvidia-persistenced`) so the driver stays loaded between clients.

The `.deb` does not do this. It would raise idle power on every Linux
install, and that is the operator's call.
