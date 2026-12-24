# C-01 — the PyroWave recon harness

*Machine names: see `docs/bench.md`.*

Evidence for the C-01 recon, not product. Nothing in this folder is a
workspace crate, nothing here is built by `cargo build --workspace`, and
nothing here is meant to ship. It exists so the numbers in C-01's
SESSION-NOTES can be re-run and disagreed with.

```
./run.sh [workdir]        # default workdir: $TMPDIR/c01-recon
```

That fetches PyroWave at the measured revision, applies the 10-bit patch,
builds the Metal port and both harnesses, generates the content, and
sweeps rate control. Everything lands in `workdir`; the engine tree is
only read.

## What is here

| path | what |
|---|---|
| `bench/pwbench.m` | Drives PyroWave's Metal port: encode, packetize, decode, time it, write decoded planes. Objective-C because the decode entry point takes `MTLTexture`s. |
| `frames/` | A Rust tool that **compiles the pattern generator's own source** (`tools/lunalux-pattern/src/*.rs`, via `#[path]`) so the content measured is the real thing, not a lookalike. Also does the chroma resampling, PSNR and PNG rendering. |
| `10bit-metal-input.patch` | The whole of "what 10-bit would take" on the Metal port: 46 added lines, no shader changes. |
| `results/` | `sweep.csv` (size/timing per rate), `quality.csv` (PSNR back in the 4:2:2 domain), `timing.csv` (the focused timing runs), `conversion-floor.csv` (what each sampling costs with the codec switched off). |
| `png/` | The crops the "visually transparent" judgement was actually made on. |

## Things worth knowing before trusting a number

- **Measured on `prawnstar`, an M2 Air — fanless.** Encode and decode
  timings are wall clock on an idle machine, first 10% of frames
  discarded as warm-up. A fanned machine will do better and a long run on
  this one will do worse; P-06's thermal finding applies to GPU work too.
- **PSNR is computed in the 4:2:2 10-bit domain**, after converting the
  decoded picture back to the wire format. It therefore includes every
  conversion a real path would pay, not just the codec's own error.
  `conversion-floor.csv` reports those conversions with the codec removed,
  so the codec's own contribution can be separated out.
- **4:2:2 → 4:4:4 → 4:2:2 is exactly lossless here** (co-sited upsample,
  even-column downsample), which is what makes 4:4:4 the honest
  comparison point. 4:2:0 is not, and its floor is in the same file.
- **`bitstream_bytes` is the sum of packet sizes** at the 1200-byte
  boundary, so it includes PyroWave's own block-alignment padding — the
  number a sender would actually put on the wire, not an idealised one.
- **Rate control is a ceiling, not a target.** On synthetic patterns the
  encoder stops well below it; the `bpp` column is what it actually spent,
  which is why several rows repeat as the requested rate rises.
