# MV-32 — a tile of a 2x2 wall made a difference tile, and back

A command-line 2x2 wall on lab-brat (`MV-32 quad`), changed by the PATCH
its settings page sends. `run.sh` is the script.

| | lab-brat's Connections lists |
|---|---|
| `{"tile_kinds":{"4":"difference"}}`, 6 s on | Tile 1, 2, 3, **Tile 4 · A, Tile 4 · B** (`difference-6s.txt`) |
| `{"tile_kinds":{"4":"picture"}}`, 6 s on | Tile 1, 2, 3, 4 (`picture-6s.txt`) |
| `{"tile_kinds":{"4":"grey"}}` | refused: `tile_kinds.4` is "picture" or "difference" (`refused.json`) |

1 s after the change Connections still listed the old receivers
(`difference-1s.txt`): the engine's view catching up, not the wall. The
PATCH's own answer shows the tiles as they were a moment before; the
page's next poll shows the change. `page-tile-4-difference.png` is the
settings page with tile 4 a difference tile.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-32-tile-kinds-20261013-045935/`.*
