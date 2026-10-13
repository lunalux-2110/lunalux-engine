# App icons

`settings.png`, `viewer.png`, `multiview.png`, `sender.png`, `uninstall.png` —
one 1024x1024 PNG per shipped `.app` (`settings.png` is LunaLux.app's too). `scripts/lib-build.sh`'s `lunalux_build_icns` turns each into that
app's `.icns` at build time via `sips` + `iconutil`, no extra tooling.

**These are generated, not hand-drawn.** The source of truth is the owner's
Icon Composer artwork in the sibling meta repo — one bundle per app:

| App | Bundle |
|---|---|
| Settings (and LunaLux) | `lunalux-meta/icon/LunaLuxIcon.icon` (a television) |
| Viewer | `lunalux-meta/icon/LunaLuxViewIcon.icon` (a cat watching it) |
| Uninstall | `lunalux-meta/icon/LunaLuxUninstall.icon` (it, in a recycling bin) |
| Multiview | *none yet* — a placeholder (MV-10): four of the televisions, two by two |
| Sender | *none yet* — a placeholder (R-41): colour bars, what it sends |

A `.icon` bundle is an Xcode input, and this project builds with shell
scripts, so `make-masters.swift` reproduces the composition each
`icon.json` describes — a vertical gradient behind the artwork, centred,
with a soft drop shadow — and flattens it to the flat PNGs this directory
needs.

To regenerate after editing any of the artwork:

    swiftc -O scripts/assets/icons/make-masters.swift -o /tmp/mkicon
    ICON=../lunalux-meta/icon
    /tmp/mkicon "$ICON/LunaLuxIcon.icon/Assets/2110 tv 2.png" \
        scripts/assets/icons/settings.png  0.02585 0.00909 0.08783 0.66
    /tmp/mkicon "$ICON/LunaLuxViewIcon.icon/Assets/2110 view.png" \
        scripts/assets/icons/viewer.png    0.02585 0.00909 0.08783 0.69
    /tmp/mkicon "$ICON/LunaLuxUninstall.icon/Assets/2110 Trash 2.png" \
        scripts/assets/icons/uninstall.png 0.02585 0.00909 0.08783 0.72

Multiview has no artwork of its own yet. Its placeholder is the
television tiled two by two by `make-wall-art.swift`, then flattened like
the others:

    swiftc -O scripts/assets/icons/make-wall-art.swift -o /tmp/mkwall
    /tmp/mkwall "$ICON/LunaLuxIcon.icon/Assets/2110 tv 2.png" /tmp/wall-art.png
    /tmp/mkicon /tmp/wall-art.png scripts/assets/icons/multiview.png \
        0.02585 0.00909 0.08783 0.56

When the owner draws the real one, flatten it the way the others are and
drop the result in as `multiview.png`; nothing else changes.

Sender has none yet either (the owner is designing it). Its placeholder is
SMPTE colour bars from `make-bars-art.swift`, flattened like the others:

    swiftc -O scripts/assets/icons/make-bars-art.swift -o /tmp/mkbars
    /tmp/mkbars /tmp/bars-art.png
    /tmp/mkicon /tmp/bars-art.png scripts/assets/icons/sender.png \
        0.02585 0.00909 0.08783 0.60

When the owner's arrives, it replaces `sender.png` (and the Linux sizes,
`../linux/README.md`); nothing else changes.

The colour is the shared `fill` from all three `icon.json` files: the three
are a family, distinguished by their artwork rather than by tinting. (An
earlier version of this file varied the background hue per app, because
there was only one piece of artwork to go around. That is no longer true
and the tinting is gone.)

The trailing number is the artwork's scale within the tile. Each
`icon.json` states its own (0.44, 0.46, 0.48), relative to Icon Composer's
bleed canvas; against the inset rounded square used here those read as a
small mark floating in dead space, so each is multiplied by 1.5 to fill
the tile the way a Dock icon should. Keep that ratio if the artwork
changes.

Hand-drawn replacements are fine too: drop in a square 1024x1024 PNG and
rebuild. Nothing else needs to change.
