#!/usr/bin/env python3
"""LX-01: wrap a C-01 planar .p16 plane set as a y4m PyroWave can read.

The .p16 layout (spikes/c01/frames) is Y, Cb, Cr, one u16 little-endian per
sample, 10-bit codes in a 16-bit container — which is exactly what y4m
C444p10 means to PyroWaves yuv4mpeg.cpp (unorm_scale = 1023). So the body
is copied verbatim and only a header is added. Repeating the frame N times
gives the bench a file it can loop over.
"""
import sys

src, dst, w, h, reps = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
body = open(src, "rb").read()
expect = w * h * 3 * 2
assert len(body) == expect, f"{src}: {len(body)} bytes, expected {expect}"
with open(dst, "wb") as f:
    f.write(f"YUV4MPEG2 W{w} H{h} F60:1 Ip A1:1 C444p10\n".encode())
    for _ in range(reps):
        f.write(b"FRAME\n")
        f.write(body)
