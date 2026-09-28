# R-43 machine evidence — prawnstar and the-brain, 2026-09-28

Driven over the real binaries, on scratch settings (page 7898, node on
loopback so nothing was advertised, registry at a dead local port, PTP
off), beside each machine's own engine, which was left alone.

## macOS (prawnstar) — the bundles `scripts/lib-build.sh` builds

The scratch bundles carried test bundle ids (`…r43test`) so Launch
Services could not mistake them for the owner's installed engine; Settings
finds its engine by folder, not by id, so nothing else differed.

1. **Settings first, no engine running.** `open` LunaLux Settings.app →
   it started the engine beside it and loaded the page:

       "LunaLux Settings"  type="Foreground"   (the Dock app)
       "LunaLux Bench"     type="UIElement"    (the engine: menu bar, no Dock icon)
       7898 LISTEN  lunalux-bench-app
       WebKit's networking process: 3 connections to 7898

   The owner's engine (pid 67398, port 7810) untouched throughout.
2. **Cmd-Q closes Settings; patterns keep sending.** A pattern row
   started on the scratch engine, then a quit Apple event to Settings (the
   Cmd-Q / Dock Quit path):

       Settings running: no
       engine still answering: {'receiving': [], 'sending': ['Scratch Bars']}
       pattern process: 98652

3. **Opening the engine again opens Settings, not a browser tab**
   (re-open → Open Settings): `lunalux-settings-app --url http://127.0.0.1:7898`.
   Opening Settings a second time: the same process (one instance).
4. **Quitting the engine stops what it hosts** (its terminate path, which
   Quit LunaLux ends in after asking): engine gone, port free, pattern
   gone. Settings stays open. `/api/status` had
   `on_air: {'sending': ['Scratch Bars']}` — what the question names.
5. **SIGTERM to the engine app:** gone within 2 s, and it said
   `lunalux-bench-app: SIGTERM — leaving the NMOS registry and stopping
   the clock, then quitting`.

Not driven here (needs a click): the menu-bar item's own menu and its
"Quit LunaLux?" dialog, the Settings window's menus, a download, and the
Dock icon's look. No screen-recording permission was asked for, so there
is no screenshot; the window was on screen at 1280×892.

## Linux (the-brain) — the launcher as the app grid runs it

`gir1.2-webkit-6.0` installed (WebKitGTK 2.52). The launcher run under
the user manager with a launch token and `WAYLAND_DEBUG=client`:

    /usr/bin/python3 …/lunalux-settings-window http://127.0.0.1:7898
    -> xdg_toplevel.set_app_id("org.lunalux.bench")        (the launcher's id: Dock icon)
    -> xdg_activation_v1.activate("r43-launch-token", …)   (the spinner ends)
    WebKitNetworkProcess: 3 connections to 7898

A second launch exited 0 and the same window stayed (one instance). The
quit question from the script's own code, on the live engine:
`'Sending: Scratch Bars.\nQuitting LunaLux stops all of it.'` — the Mac's
words. `systemctl --user stop` on the scratch engine:
`lunalux-bench: SIGTERM — leaving the NMOS registry and stopping the
clock, then quitting`, pattern stopped, port free.

## Packaging

- `build-deb.sh` + `check-package.sh`: green, all five steps; prerm closes
  the Settings window (a script) and spares a dev copy; a bare box gets
  `gir1.2-webkit-6.0` and `libwebkitgtk-6.0-4` through Depends.
- `package.sh`: the .pkg payload has LunaLux Settings.app
  (`org.lunalux.settings`, LSUIElement false) beside LunaLux Bench.app
  (`org.lunalux.bench`, LSUIElement true); the uninstaller removes both.

## Found on the way

`check-package.sh` stopped the building account's own LunaLux service on
every `.deb` build (`systemctl --user --machine=<me>@` needs no root). It
stopped the-brain's dev engine at 05:22 today and at 22:46 on 2026-09-27
(LX-12's build). Fixed (a stand-in systemctl for the exercise), verified
(MainPID unchanged across a check), and the dev engine restarted — its two
pattern rows came back sending, as it restores them.
