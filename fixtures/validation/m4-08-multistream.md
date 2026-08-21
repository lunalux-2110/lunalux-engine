# M4-08 — three 1080p60 streams at once, before and after

Two 45-second runs on the bench, **same binary, same hardware, same three
channels, minutes apart**. The only difference is how the engine is wired
to the network:

| | `bench-20260821-112737` | `bench-20260821-112409` |
|---|---|---|
| wiring | per-session (`Engine::add_receiver` ×3) | shared (`Engine::add_receivers`) |
| BPF taps on `en5` | 3 | 1 |
| arrived on the network card | 21,844,826 | 34,952,765 |
| taken in by LunaLux | 21,838,237 | 34,941,686 |
| packets lost | 13,154,151 (**37.6%**) | 54,610 (**0.16%**) |
| frames complete | **0** of 8,096 | **8,024** of 8,096 |
| frames damaged | 8,096 | 72 |
| `rx_drops` / `drops_bpf_kernel` / socket-buffer drops / NIC errors | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 |
| arrival→delivery p50 | 17.4 ms | 16.4 ms |

Reproduce either arm:

```sh
./target/release/lunalux-bench --iface en5     # then POST the run:
curl -X POST -H 'Content-Type: application/json' \
     -d '{"test":"multi-stream","seconds":45}' \
     http://127.0.0.1:7810/api/run/start
# the "before" arm: start the server with
#   LUNALUX_BENCH_RX_WIRING=per-session ./target/release/lunalux-bench --iface en5
```

## What the numbers say

Every counter LunaLux owns is zero in **both** runs: nothing we held was
thrown away, the BPF buffer never overran, no socket buffer overflowed and
the NIC reported no errors. The 37.6% simply never reached us — and the
network card's own counter is 13.1 M packets lower in the per-session run
than in the shared one, for a sender that was emitting the same three
1080p60 flows throughout. The loss is therefore at or below the interface's
input path, which is exactly where `bpf_tap` runs.

That is the per-tap cost the M4-08 brief predicted: a tap is charged on
every packet the interface carries, not only the ones that tap wants, so
three taps means three filter evaluations and three tap-point traversals
for all ~780 k packets a second. One tap filtered to all three flows, with
the demux done in userspace by `FlowId`, pays it once.

## What this evidence does not cover

- **Loopback cannot show this.** On `lo0` the tap cost lands on the
  *sending* thread, so the senders slow down instead of packets being lost
  — three streams there produce zero drops and no damage at a throttled
  rate. The bench is the only place the effect is visible, because a
  Blackmagic box cannot be backpressured.
- **The residual 0.16%** in the shared run is 209–211 loss events per
  stream, detected as sequence gaps, with the network-card counter showing
  those packets never arrived. Whether that is the sender, the switch or
  the cable is not something this run can distinguish, and it was not
  investigated.
- **Only three streams**, only 1080p60, only this Mac. Where the shared
  tap's own ceiling is has not been measured.
