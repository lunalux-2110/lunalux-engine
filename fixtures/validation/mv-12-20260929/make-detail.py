#!/usr/bin/env python3
"""MV-12's high-detail test frame: `make-detail.py detail.png`.

1920x1080 8-bit RGB, four quadrants a codec has to spend bits on:
a zone plate, colour checkers 1 to 8 px, seeded noise, and a diagonal
chirp. Standard library only; the same seed gives the same frame.
"""
import math, random, struct, sys, zlib

W, H = 1920, 1080
random.seed(12)
rows = []
for y in range(H):
    row = bytearray()
    for x in range(W):
        if x < 960 and y < 540:          # zone plate
            r2 = (x - 480) ** 2 + (y - 270) ** 2
            v = 128 + 127 * math.cos(r2 * 0.0006)
            p = (v, v, v)
        elif x >= 960 and y < 540:       # fine checkers, 1..8 px, in colour
            size = 1 + (x - 960) // 120
            on = ((x // size) + (y // size)) % 2
            p = (230, 60, 40) if on else (20, 90, 200)
        elif x < 960:                    # noise
            n = random.randint(0, 255)
            p = (n, random.randint(0, 255), 255 - n)
        else:                            # diagonal lines, a chirp
            v = 128 + 127 * math.sin((x + y) * (0.02 + (x - 960) * 0.0004))
            p = (v, 255 - v, v)
        row += bytes(int(max(0, min(255, c))) for c in p)
    rows.append(b"\x00" + bytes(row))


def chunk(kind, body):
    crc = zlib.crc32(kind + body) & 0xFFFFFFFF
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", crc)


png = (
    b"\x89PNG\r\n\x1a\n"
    + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 2, 0, 0, 0))
    + chunk(b"IDAT", zlib.compress(b"".join(rows), 6))
    + chunk(b"IEND", b"")
)
open(sys.argv[1], "wb").write(png)
