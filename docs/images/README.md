# Screenshots

PNG, at most 400 KB each. The README and the docs link them from here.

| File | Shows | State |
|---|---|---|
| `wall-2x2.png` | A 2×2 LunaLux Multiview wall: four live test patterns (bars, grid, gradient, latency counter), labels on | Taken. The wall's own snapshot (`GET /api/v1/wall/snapshot`), scaled to 1920 wide |
| `settings-connections.png` | LunaLux Settings, **NMOS** page, **Connections**: two pattern rows on the left, a Viewer window on the right, one patched | **Wanted** |
| `viewer.png` | A LunaLux Viewer window showing a pattern, its name and address on the window | **Wanted** |

## How to take the two that are wanted

They need the machine's media network up, so the Connections list has real sources.
A window capture also needs Screen Recording permission for the app that runs `screencapture`.

1. Start LunaLux. In Settings, on **Test Pattern Sender**, start two rows.
2. Open LunaLux Viewer. Patch one pattern to its window from **NMOS → Connections**.
3. Find each window's number, then capture it without its shadow:

   ```sh
   screencapture -o -l <window-number> docs/images/settings-connections.png
   screencapture -o -l <window-number> docs/images/viewer.png
   ```

   `screencapture -o -w docs/images/viewer.png` lets you click the window instead.
4. Shrink each to 1920 wide: `sips -Z 1920 <file>`.
5. Replace the `<!-- screenshot: … -->` comment in the top-level README with the image link.
