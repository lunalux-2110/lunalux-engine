# Linux desktop integration

What a Linux desktop needs for LunaLux to appear with the **same icons** the Mac shows
(LX-05, ADR 0031): launchers, and the artwork at the sizes the icon theme looks for.

| File | What it is |
|---|---|
| `org.lunalux.viewer.desktop` | **LunaLux Viewer** in the app grid. `Exec` is the bare binary, so a click is the same zero-argument launch as a double-clicked `LunaLux Viewer.app`: it opens the configured device's stream, and it asks or explains in a dialog (zenity) rather than failing where nobody can see. |
| `org.lunalux.multiview.desktop` | **LunaLux Multiview** in the app grid (MV-10), the counterpart of `LunaLux Multiview.app`. `Exec` is the bare binary: a click opens the next saved wall that is not already open, as it was left, or makes `Multiview 1`. A second click with every saved wall open makes the next wall (V-05's rule for Viewer windows). |
| `icons/<N>x<N>/org.lunalux.multiview.png` | Multiview's icon: a placeholder until the owner draws one — four of Bench's televisions, two by two (`../icons/make-wall-art.swift`). |
| `icons/<N>x<N>/org.lunalux.viewer.png` | The Viewer's artwork (the cat watching the TV), for the `hicolor` theme. |
| `org.lunalux.bench.desktop` | **LunaLux Bench** in the app grid (LX-06, LX-07). Runs `lunalux-bench-open`. |
| `lunalux-bench-open` | Starts Bench's user service if it is not running, waits for the page and opens it in the browser. Installed beside `lunalux-bench`, which it asks for the page's address. A Bench with no display (started over ssh) is replaced by the service's. The service itself is `../../deb/lunalux-bench.service`; the source build installs a copy pointed at `~/.local/bin`. |
| `icons/<N>x<N>/org.lunalux.bench.png` | Bench's artwork (the TV), for its launcher. |

**Names are the mechanism.** GNOME finds a window's icon by matching the window's
Wayland `app_id` (X11: `WM_CLASS`) to a `.desktop` file of that name. The windows claim
`org.lunalux.viewer` and `org.lunalux.multiview` (`lunalux_view::app::VIEWER_APP_ID`,
`MULTIVIEW_APP_ID`), which are the Mac bundle identifiers too. Rename one and you must
rename the others.

**Who installs them.** `scripts/linux-dev-update.sh` installs these into
`~/.local/share/{applications,icons}` (and `lunalux-bench-open` into `~/.local/bin`). It rewrites `Exec` to the absolute path of the
binary it installed, because a session's `PATH` is not guaranteed to hold `~/.local/bin`.
The `.deb` (LX-06, `scripts/build-deb.sh`) ships them under `/usr/share` with `Exec`
made absolute too (`/usr/bin/...`). A bare name would resolve through the session's
`PATH`, where `~/.local/bin` comes first on a box that also has a source build.

**The icons are generated.** The masters are `../icons/viewer.png`, `../icons/bench.png` and
`../icons/multiview.png`, the same files that become the Mac's `.icns`. After changing one,
regenerate on a Mac:

    for app in viewer bench multiview; do
        for n in 48 128 256 512; do
            sips -z $n $n scripts/assets/icons/$app.png \
                --out scripts/assets/linux/icons/${n}x${n}/org.lunalux.$app.png
        done
    done
