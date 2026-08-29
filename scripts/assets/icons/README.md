# App icons

`bench.png`, `viewer.png`, `uninstall.png` — one 1024x1024 PNG per shipped
`.app`, each a deliberately plain placeholder (flat color, single
letterform) so the three apps in Applications are distinguishable and
don't look like unfinished software.

`scripts/lib-build.sh`'s `lunalux_build_icns` turns whichever PNG is here
into that app's `.icns` at build time (via `sips` + `iconutil`, no extra
tooling). To replace a placeholder with real artwork, overwrite the PNG
— square, 1024x1024, transparent corners if you want the icon masked to
a rounded square — and rebuild. Nothing else needs to change.
