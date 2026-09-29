#!/usr/bin/env bash
# LX-01 — PyroWave's *native Vulkan* encoder/decoder, measured on the
# A6000, from a bare box to the numbers in the SESSION-NOTES.
#
#   ssh the-brain; bash run.sh [workdir]
#
# This is the Vulkan mirror of C-01's `spikes/c01/run.sh`, which measured
# the same codec's Metal port on a Mac. It runs *on* the Linux box (the
# GPU is there), not over SSH, and it deliberately reuses C-01's content
# generator so both columns of the comparison describe the same pictures.
#
# Nothing here touches the engine workspace: the work lands in `workdir`,
# and the only engine code involved is the pattern generator's own source,
# compiled into C-01's frames harness.
#
# Evidence, not product.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="${1:-$HOME/lunalux/scratch/lx01}"
ENGINE="${ENGINE:-$HOME/lunalux/engine}"          # a checkout with crates/ and tools/
PYROWAVE_REF="d2997ac172bdc00e29c58e3f2938acb7e94580bf"   # the same revision C-01 measured
DUCKS="${DUCKS:-$WORK/DucksTakeOff_1920x1080_422_10bit.yuv}"

mkdir -p "$WORK"
cd "$WORK"

# --- packages -------------------------------------------------------------
# Over eno1. The media NIC (ens6) has no route to the world and must never
# be asked for one.
sudo apt-get update -qq
sudo apt-get install -y -qq \
	ninja-build cmake clang libclang-dev pkg-config python3 \
	libvulkan-dev glslang-tools libshaderc-dev \
	libxss-dev libxtst-dev libxcursor-dev libxinerama-dev libxkbcommon-dev \
	libxfixes-dev libxext-dev libwayland-dev wayland-protocols libdecor-0-dev \
	libdrm-dev libgbm-dev libegl1-mesa-dev libgl1-mesa-dev libasound2-dev \
	libpulse-dev libudev-dev libibus-1.0-dev

# --- PyroWave, the Vulkan build -------------------------------------------
if [ ! -d pyrowave ]; then
	git clone https://github.com/Themaister/pyrowave.git
fi
git -C pyrowave checkout -q "$PYROWAVE_REF"
(cd pyrowave && ./checkout_granite.sh)
# checkout_granite.sh fetches only what a *non*-devel build needs; the
# bench/encode/decode tools are behind PYROWAVE_DEVEL, which needs the rest.
git -C pyrowave/Granite submodule update --init --recursive -j8

# PYROWAVE_UTILS=OFF: it turns on GRANITE_FFMPEG for the evaluator and the
# PSNR tool, neither of which this measurement uses, and it drags in ffmpeg
# and pyroenc. SDL's windowing is off for the same reason — the three tools
# built here are offline tools that never open a window.
cmake -S pyrowave -B build-vk -G Ninja \
	-DCMAKE_BUILD_TYPE=Release \
	-DPYROWAVE_DEVEL=ON -DPYROWAVE_UTILS=OFF \
	-DSDL_X11=OFF -DSDL_WAYLAND=OFF -DSDL_UNIX_CONSOLE_BUILD=ON
ninja -C build-vk pyrowave-bench pyrowave-encode pyrowave-decode

# --- content, C-01's own --------------------------------------------------
# Built from C-01's `frames` harness so the pictures are identical to the
# Metal column. The 4K build is the same source with W/H raised: the
# generator is resolution-independent, and 48 GB of VRAM is the reason to
# ask.
build_frames() {   # <srcdir> <w> <h> <targetdir>
	local src="$1" w="$2" h="$3" target="$4"
	rm -rf "$src"
	cp -r "$ENGINE/spikes/c01/frames" "$src"
	sed -i "s/^const W: u32 = .*/const W: u32 = $w;/; s/^const H: u32 = .*/const H: u32 = $h;/" "$src/src/main.rs"
	# The harness reaches into the engine by relative path; it is being
	# built from somewhere else, so make those paths absolute.
	sed -i "s#\"../../../../tools/#\"$ENGINE/tools/#g" "$src/src/main.rs"
	sed -i "s#path = \"../../../crates#path = \"$ENGINE/crates#g" "$src/Cargo.toml"
	(cd "$src" && CARGO_TARGET_DIR="$target" cargo build --release)
}

build_frames "$WORK/frames-1080-src" 1920 1080 "$WORK/frames-1080-target"
build_frames "$WORK/frames-4k-src"   3840 2160 "$WORK/frames-4k-target"

mkdir -p content1080 content4k y4m results
"$WORK/frames-1080-target/release/c01-frames" gen --out content1080 --ducks "$DUCKS" \
	> content1080/conversion-floor.csv
# No --ducks at 4K: the clip is 1080p. Timing is content-independent to
# within a few percent (see the table), so the patterns carry that column.
"$WORK/frames-4k-target/release/c01-frames" gen --out content4k \
	> content4k/conversion-floor.csv

for c in bars100 grid synctest ducks gradient; do
	python3 "$HERE/p16toy4m.py" "content1080/$c.444.p16" "y4m/$c.1080p.y4m" 1920 1080 1
done
for c in bars100 grid synctest gradient; do
	python3 "$HERE/p16toy4m.py" "content4k/$c.444.p16" "y4m/$c.2160p.y4m" 3840 2160 1
done

# --- the measurement ------------------------------------------------------
# pyrowave-bench loops one frame 10,000 times through encode and again
# through decode, and reports the GPU timestamp interval around each. That
# is GPU cost, not the serialized wall clock C-01's Metal harness reported
# — the SESSION-NOTES says so where it puts the two side by side.
{
	echo "file,encode_us,readback_us,decode_us"
	for f in y4m/*.y4m; do
		out=$("$WORK/build-vk/pyrowave-bench" "$f" 2>&1)
		enc=$(sed -n 's/.*Overall Encode -> \([0-9.]*\) us avg.*/\1/p' <<<"$out")
		rb=$(sed -n 's/.*Bitstream Readback -> \([0-9.]*\) us avg.*/\1/p' <<<"$out")
		dec=$(sed -n 's/.*Overall Decode -> \([0-9.]*\) us avg.*/\1/p' <<<"$out")
		echo "$(basename "$f"),$enc,$rb,$dec"
	done
} | tee results/vulkan-sweep.csv
