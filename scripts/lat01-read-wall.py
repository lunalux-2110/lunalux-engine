#!/usr/bin/env python3
"""Read the delay off a `latency-pair` wall snapshot (LAT-01).

    scripts/lat01-read-wall.py wall.png

`lunalux-multiview --snapshot` copies the window exactly as it was shown,
both tiles at one instant. Each tile is a `pattern latency` picture, and
each carries its frame counter twice: as big numerals for a person, and as
a bit-strip for this script. The strip sits just above the bottom tenth of
the picture: 26 equal cells, a white guard cell at each end, and 24 bits of
the counter between them, most significant first.

This reads the strip in the left half of the snapshot (the raw tile) and
the right half (the compressed tile) and prints both counters and their
difference: how many frames the compressed tile was behind the raw one at
the moment of the snapshot. Snapshots from MV-12 to MV-32 had the pair's
difference beneath them, in the bottom three eighths; since MV-32 the pair
is the wall's full height, each picture letterboxed.

It is the machine's reading, and it is one instant. The acceptance is a
person reading the numerals and the bar over a look (LAT-01's brief); this
is what lets that reading be checked, and it is written into the same
evidence folder.

Standard library only: the snapshot is an 8-bit RGB PNG, and decoding one
is a zlib call and five row filters.
"""

import struct
import sys
import zlib

CELLS = 26
BITS = 24
WHITE = 200  # 8-bit, after the wall's colour conversion
MID = 128


def read_png(path):
    """Width, height and rows of RGB bytes."""
    with open(path, "rb") as f:
        data = f.read()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise SystemExit(f"{path}: not a PNG")
    pos = 8
    idat = []
    width = height = None
    while pos < len(data):
        (length,) = struct.unpack(">I", data[pos : pos + 4])
        kind = data[pos + 4 : pos + 8]
        body = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, depth, colour, _, _, interlace = struct.unpack(">IIBBBBB", body)
            if depth != 8 or colour not in (2, 6) or interlace != 0:
                raise SystemExit(
                    f"{path}: expected an 8-bit RGB(A) PNG, as lunalux-multiview --snapshot writes"
                )
            channels = 3 if colour == 2 else 4
        elif kind == b"IDAT":
            idat.append(body)
        elif kind == b"IEND":
            break
    raw = zlib.decompress(b"".join(idat))
    stride = width * channels
    rows = []
    previous = bytearray(stride)
    at = 0
    for _ in range(height):
        kind = raw[at]
        line = bytearray(raw[at + 1 : at + 1 + stride])
        at += 1 + stride
        unfilter(kind, line, previous, channels)
        rows.append(line if channels == 3 else rgb_of_rgba(line))
        previous = line
    return width, height, rows


def unfilter(kind, line, previous, bpp):
    n = len(line)
    if kind == 0:
        return
    if kind == 1:
        for i in range(bpp, n):
            line[i] = (line[i] + line[i - bpp]) & 0xFF
    elif kind == 2:
        for i in range(n):
            line[i] = (line[i] + previous[i]) & 0xFF
    elif kind == 3:
        for i in range(n):
            left = line[i - bpp] if i >= bpp else 0
            line[i] = (line[i] + ((left + previous[i]) >> 1)) & 0xFF
    elif kind == 4:
        for i in range(n):
            a = line[i - bpp] if i >= bpp else 0
            b = previous[i]
            c = previous[i - bpp] if i >= bpp else 0
            p = a + b - c
            pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
            pred = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
            line[i] = (line[i] + pred) & 0xFF
    else:
        raise SystemExit(f"unknown PNG row filter {kind}")


def rgb_of_rgba(line):
    out = bytearray()
    for i in range(0, len(line), 4):
        out += line[i : i + 3]
    return out


def luma(row, x):
    r, g, b = row[3 * x], row[3 * x + 1], row[3 * x + 2]
    return (r + g + b) // 3


def white_runs(row, x0, x1):
    """(start, end) of every run of white pixels in [x0, x1)."""
    runs = []
    start = None
    for x in range(x0, x1):
        on = luma(row, x) >= WHITE
        if on and start is None:
            start = x
        elif not on and start is not None:
            runs.append((start, x))
            start = None
    if start is not None:
        runs.append((start, x1))
    return runs


def decode_row(row, x0, x1):
    """The counter on this row, if this row is a strip: white guard cells
    at both ends, 26 cells between them."""
    runs = white_runs(row, x0, x1)
    if len(runs) < 2:
        return None
    left, right = runs[0], runs[-1]
    span = right[1] - left[0]
    cell = span / CELLS
    if cell < 2:
        return None
    # The strip spans the picture's width (26 cells of width / 26), so it
    # spans most of its tile. A tile's label under the picture can have
    # white runs at both ends and three agreeing rows — big letters such as
    # "OBS" did (LAT-02) — but never most of the tile.
    if span < 0.6 * (x1 - x0):
        return None
    # Both guards must be about one cell wide. A run of white bits beside
    # a guard makes that run wider, so the guard is checked against the
    # cell from its outer edge: at least one cell of white.
    if left[1] - left[0] < 0.7 * cell or right[1] - right[0] < 0.7 * cell:
        return None
    value = 0
    for bit in range(BITS):
        centre = int(left[0] + (bit + 1.5) * cell)
        value = value << 1 | (1 if luma(row, centre) >= MID else 0)
    # The guard cells' own centres must read white too.
    if luma(row, int(left[0] + 0.5 * cell)) < MID or luma(row, int(left[0] + 25.5 * cell)) < MID:
        return None
    return value


def read_tile(rows, x0, x1, bottom=None, top=0):
    """The counter in the tile spanning columns [x0, x1): the value three
    adjacent rows agree on, searched from the bottom up (the strip is near
    the bottom of the picture). Rows [top, bottom) only: the picture, so
    neither the UMD beneath it nor the numerals of a picture searched from
    below its own strip are read as one."""
    height = len(rows) if bottom is None else bottom
    for y in range(height - 2, max(top, 1), -1):
        value = decode_row(rows[y], x0, x1)
        if value is None:
            continue
        if decode_row(rows[y - 1], x0, x1) == value and decode_row(rows[y + 1], x0, x1) == value:
            return value, y
    return None, None


def main():
    if len(sys.argv) != 2 or sys.argv[1] in ("-h", "--help"):
        print(__doc__.strip().split("\n\n")[0])
        sys.exit(0 if len(sys.argv) == 2 else 2)
    path = sys.argv[1]
    width, height, rows = read_png(path)
    half = width // 2
    # Each tile's picture is 16:9, letterboxed in a half-width tile: since
    # MV-32 the wall's full height; from MV-12 to MV-32 the top five
    # eighths, with their difference beneath. Searched in that order, and
    # then the whole height (LAT-01's first snapshots).
    picture = (half * 9) // 16
    raw = coded = None
    for tile_h in (height, height * 5 // 8):
        top = max((tile_h - picture) // 2, 0)
        bottom = min(top + picture, tile_h)
        raw, raw_row = read_tile(rows, 0, half, bottom, top)
        coded, coded_row = read_tile(rows, half, width, bottom, top)
        if raw is not None and coded is not None:
            break
    if raw is None or coded is None:
        raw, raw_row = read_tile(rows, 0, half)
        coded, coded_row = read_tile(rows, half, width)
    if raw is None or coded is None:
        missing = " and ".join(
            name for name, value in (("raw (left)", raw), ("compressed (right)", coded)) if value is None
        )
        print(f"{path}: no strip found in the {missing} tile.")
        print("Is this a latency-pair wall of `pattern latency`, with both tiles showing a picture?")
        sys.exit(1)
    behind = raw - coded
    print(f"snapshot: {path}")
    print(f"raw tile (left):         frame {raw}  (strip at row {raw_row})")
    print(f"compressed tile (right): frame {coded}  (strip at row {coded_row})")
    if behind > 0:
        print(f"the compressed tile is {behind} frame(s) behind the raw one")
    elif behind < 0:
        print(f"the compressed tile is {-behind} frame(s) AHEAD of the raw one — check the tiles are the right way round")
    else:
        print("the two tiles show the same frame")
    print(f"frames_behind={behind}")


if __name__ == "__main__":
    main()
