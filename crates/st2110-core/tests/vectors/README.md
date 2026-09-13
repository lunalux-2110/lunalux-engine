# Audio golden vectors (M5-01a)

One ST 2110-30 packet's payload, at the project's default audio
parameters, computed **outside this codebase** and checked in as data —
so `st2110_core::audio::pack` is compared against an independent answer
rather than against itself.

| File | Format | Bytes |
| --- | --- | --- |
| `tone_1khz_1ms_l16_48k_2ch.bin` | L16, 48 kHz, 2 channels, 1 ms | 192 |
| `tone_1khz_1ms_l24_48k_2ch.bin` | L24, 48 kHz, 2 channels, 1 ms | 288 |

## What the samples are

A 1 kHz sine at half of digital full scale, 48 sample frames (1 ms at
48 kHz), two channels in antiphase. For sample frame `n` of `N = 48`,
with `bits` the format's depth and `full = 1 << (bits - 1)`:

```
s(n)        = 0.5 * full * sin(2*pi * 1000 * n / 48000)
channel 0   = round_half_away_from_zero( s(n))
channel 1   = round_half_away_from_zero(-s(n))
```

Channel 1 is the negation of channel 0, not a phase shift of it: that
makes a channel-order mistake visible as a sign flip rather than as a
plausible-looking waveform. Half scale rather than full leaves headroom
on both sides, so no sample sits on the asymmetric `-full` bound by
accident.

`round_half_away_from_zero` is `copysign(floor(abs(x) + 0.5), x)` — the
same rule Rust's `f64::round` uses, which is why the test can recompute
these integers and get the generator's answers exactly.

## What the bytes are

Channel-interleaved, big-endian two's complement, `bits / 8` bytes per
sample, no payload header of any kind (ST 2110-30 has none — see
`st2110_core::audio`). So the first six bytes of the L24 file are sample
frame 0: `00 00 00` for channel 0 and `00 00 00` for channel 1, and the
next six are frame 1 at `+547467` / `-547467`:
`08 599B` → `08 59 9B` and `F7 A6 65`.

## How they were made

```python
import math
def rnd(x): return int(math.copysign(math.floor(abs(x) + 0.5), x))
full = 1 << (bits - 1)
vals = []
for n in range(48):
    s = 0.5 * full * math.sin(2 * math.pi * 1000 * n / 48000)
    vals += [rnd(s), rnd(-s)]
data = b"".join((v & ((1 << (8 * width)) - 1)).to_bytes(width, "big") for v in vals)
```

`tests/audio_golden.rs` recomputes `vals` from the formula above, packs
them with `st2110_core::audio::pack`, and asserts the result is these
files byte for byte — then unpacks the files and asserts the integers
come back.
