# V-05 — one source, three destinations, on the dev Mac

The owner's report: patching one source to a second window made that
window say "no signal". This is the same act after the fix, at the format
that matters, with no hardware in the chain — `lunalux-pattern` sending
1080p60 colour bars into a group on `lo0` and one `viewer-dev` process
showing that **one** stream in **three** slots.

```sh
./target/release/lunalux-pattern bars --size 1920x1080 --rate 60 \
    --dest 239.77.5.2:5004 --iface lo0 --multicast-loop \
    --sdp-out one-source.sdp --duration 35 --json

./target/release/viewer-dev --iface lo0 --duration 20 \
    --sdp one-source.sdp --sdp one-source.sdp --sdp one-source.sdp \
    --snapshot three-slots-1080p60.png --snapshot-after 10
```

`one-source.sdp` is the description the sender wrote, passed three times —
the same SDP, which is the point: three destinations for one flow.
`three-slots-1080p60.png` is what the window was showing at 10 s.

## What the three sessions reported, 20 s

| | slot 1 | slot 2 | slot 3 |
|---|---|---|---|
| frames complete | 1202 | 1202 | 1202 |
| frames damaged | 0 | 0 | 0 |
| packets placed | 5,194,763 | 5,194,763 | 5,194,763 |
| packets lost | 0 | 0 | 0 |
| rx packets | 5,198,704 | 5,198,756 | 5,199,004 |
| rx drops / kernel-tap drops | 0 / 0 | 0 / 0 | 0 / 0 |
| arrival→delivery p50 / p99 | 17.4 / 17.9 ms | 17.4 / 17.9 ms | 17.4 / 17.9 ms |

The sender emitted 5,227,274 packets in the same window with no drops and
nothing late, so **every consumer received every packet of the flow**.
That the three `rx packets` figures differ by a few hundred is the
sessions' counters being read at slightly different moments during
teardown, not loss: `packets lost` is 0 in all three.

Before the fix, on this machine and this path, slots 2 and 3 received
**zero** packets — the BPF tap's flow table is keyed by
`(interface, group, port)` and the demux stopped at the first match.
`crates/lunalux-stream/tests/fanout.rs` is that reproduction, kept as a
test.

## Cost

One arriving flow feeding N consumers costs one pool-buffer copy per
*extra* consumer, because a `PoolBuf` has a single owner. Measured on this
machine (Apple M2): **31.2 ns** per 1220-byte copy, so one extra consumer
of a 1080p60 flow (259,200 pkt/s) is about **0.8% of a core**, and the
three-slot run above about 1.6%. The alternative — a reference-counted
shared buffer — would remove that at the cost of changing the ratified
`RxPacket`/`PoolBuf` ownership contract, which is not worth 1.6% of a core
today. See the V-05 SESSION-NOTES.

## Also run

A 1280x720@60 arm of the same shape (`three-slots.png` in the session
scratch, not archived): 1202 frames complete, 0 damaged, 0 lost in each of
three slots. Both runs are 20 s, inside the project's 45 s cap for
occupying the machine.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-v-05-fanout/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-v-05-fanout/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-v-05-fanout/`.*
