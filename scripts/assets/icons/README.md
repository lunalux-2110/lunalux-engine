# App icons

`bench.png`, `viewer.png`, `uninstall.png` — one 1024x1024 PNG per shipped
`.app`. `scripts/lib-build.sh`'s `lunalux_build_icns` turns each into that
app's `.icns` at build time via `sips` + `iconutil`, no extra tooling.

**These are generated, not hand-drawn.** The source of truth is the owner's
Icon Composer bundle in the sibling meta repo:

    lunalux-meta/icon/LunaLuxIcon.icon/

A `.icon` bundle is an Xcode input, and this project builds with shell
scripts, so `make-masters.swift` reproduces the composition `icon.json`
describes — a vertical gradient behind the artwork, centred, with a soft
drop shadow — and flattens it to the flat PNGs this directory needs.

To regenerate after editing the artwork:

    swiftc -O scripts/assets/icons/make-masters.swift -o /tmp/mkicon
    ART="../lunalux-meta/icon/LunaLuxIcon.icon/Assets/2110 tv 2.png"
    /tmp/mkicon "$ART" scripts/assets/icons/bench.png     0.02585 0.00909 0.08783 0.66
    /tmp/mkicon "$ART" scripts/assets/icons/viewer.png    0.00600 0.04200 0.09500 0.66
    /tmp/mkicon "$ART" scripts/assets/icons/uninstall.png 0.09500 0.01100 0.02200 0.66

The three share one piece of artwork and differ only in **background
hue** — indigo for Bench (the colour `icon.json` specifies), deep blue for
Viewer, dark red for Uninstall. The red is deliberate: Uninstall is the one
that deletes things, and three identical icons in Applications is a hazard
rather than a style. Changing a colour is editing those numbers.

The trailing `0.66` is the artwork's scale within the tile. `icon.json`
says `0.44`, which is relative to Icon Composer's own bleed canvas; against
the inset rounded square used here that reads as a small mark floating in
dead space, so it was raised to fill the tile the way a Dock icon should.

Hand-drawn replacements are fine too: drop in a square 1024x1024 PNG and
rebuild. Nothing else needs to change.
