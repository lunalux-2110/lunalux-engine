#!/usr/bin/env bash
# C-01 — the whole recon, from a bare checkout to the results CSVs.
#
#   ./run.sh [workdir]
#
# Fetches PyroWave, builds its Metal port and both harnesses, generates
# LunaLux's own patterns plus the Blackmagic camera clip as plane files,
# then sweeps rate control and records size, timing and PSNR.
#
# Nothing here touches the engine workspace: the work lands in `workdir`
# (default: a scratch dir), and the only engine code involved is the
# pattern generator's own source, compiled into the frames harness.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="${1:-${TMPDIR:-/tmp}/c01-recon}"
PYROWAVE_REF="d2997ac172bdc00e29c58e3f2938acb7e94580bf"   # the revision measured
DUCKS="${DUCKS:-$HERE/../../../Compression Research/Blackmagic IP10 Codec v1.1/DucksTakeOff_1920x1080_422_10bit.yuv}"

mkdir -p "$WORK"
cd "$WORK"

# --- PyroWave -------------------------------------------------------------
if [ ! -d pyrowave ]; then
	git clone https://github.com/Themaister/pyrowave.git
	git -C pyrowave checkout "$PYROWAVE_REF"
fi

# The 10-bit input patch is the whole of "what would it take"; applied
# only if it has not been already, so re-running is safe.
if ! git -C pyrowave diff --quiet -- metal; then
	echo "note: pyrowave/metal already carries local changes, not re-applying the patch"
elif [ "${C01_TENBIT:-1}" = 1 ]; then
	git -C pyrowave apply "$HERE/10bit-metal-input.patch"
fi

cmake -S pyrowave/metal -B build-metal -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build build-metal -j"$(sysctl -n hw.ncpu)" >/dev/null

# --- harnesses ------------------------------------------------------------
clang -O2 -fobjc-arc -std=gnu11 -DPW_HAS_P16="${C01_TENBIT:-1}" \
	-I"$WORK/pyrowave/metal" -o "$WORK/pwbench" "$HERE/bench/pwbench.m" \
	-L"$WORK/build-metal" -lpyrowave-metal \
	-framework Metal -framework Foundation -framework IOSurface \
	-Wl,-rpath,"$WORK/build-metal"

CARGO_TARGET_DIR="$WORK/rust-target" cargo build --release \
	--manifest-path "$HERE/frames/Cargo.toml" >/dev/null 2>&1
FRAMES="$WORK/rust-target/release/c01-frames"

# --- content --------------------------------------------------------------
mkdir -p "$WORK/content" "$WORK/results" "$WORK/decoded"
"$FRAMES" gen --out "$WORK/content" --ducks "$DUCKS" \
	| tee "$WORK/results/conversion-floor.csv"

# --- the sweep ------------------------------------------------------------
# Bits per pixel against the luma raster. Uncompressed 4:2:2 10-bit is 20
# bpp, so 2 bpp is 10:1 and 4 bpp is 5:1.
BPPS="${C01_BPPS:-0.5 1 1.5 2 3 4 6 8}"
CONTENT="${C01_CONTENT:-bars100 bars75 gradient grid synctest ducks}"
FRAMES_PER_RUN="${C01_FRAMES:-180}"
PIXELS=$((1920 * 1080))

"$WORK/pwbench" --csv-header > "$WORK/results/sweep.csv"
echo "label,psnr_y,psnr_cb,psnr_cr,max_err_y,max_err_c" > "$WORK/results/quality.csv"

for depth in ${C01_DEPTHS:-8 10}; do
	[ "$depth" = 10 ] && [ "${C01_TENBIT:-1}" != 1 ] && continue
	ext=$([ "$depth" = 10 ] && echo p16 || echo p8)
	for chroma in ${C01_CHROMA:-444 420}; do
		for name in $CONTENT; do
			for bpp in $BPPS; do
				bytes=$(python3 -c "print(int($bpp * $PIXELS / 8))")
				tag="$name.$chroma.$depth.$bpp"
				out="$WORK/decoded/$tag.$ext"
				"$WORK/pwbench" --input "$WORK/content/$name.$chroma.$ext" \
					--label "$name" --chroma "$chroma" --depth "$depth" \
					--target "$bytes" --frames "$FRAMES_PER_RUN" \
					--out-planes "$out" >> "$WORK/results/sweep.csv"
				"$FRAMES" psnr --orig "$WORK/content/$name.422.p16" \
					--decoded "$out" --chroma "$chroma" --depth "$depth" \
					--label "$tag" >> "$WORK/results/quality.csv"
			done
		done
	done
done

echo
echo "results in $WORK/results:"
ls -la "$WORK/results"
