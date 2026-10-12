# R-51 machine evidence — prawnstar, 2026-10-12

Driven over the real binaries (debug builds of this branch), wrapped in
scratch bundles with test bundle ids (`org.lunalux.bench.r51test`,
`org.lunalux.settings.r51test`), on scratch settings: page 7898, node on
loopback, registry at a dead local port, PTP off. The owner's engine
(pid 88382, port 7810) and Settings (pid 89990) were left alone
throughout. Afterwards the scratch bundles were unregistered from Launch
Services (`lsregister -u`; `lsregister -dump` lists no `r51test`) and
their processes were gone.

## Quit LunaLux leaves no icon in the Dock

The engine's terminate path (what *Quit LunaLux* ends in after asking)
was reached with a quit event from `NSRunningApplication.terminate()`:

    engine 20285, owner's Settings: 89990
    terminate sent: true
    after:
      scratch engine and Settings: gone
      owner's Settings: 89990  owner's engine: 88382

The engine took the LunaLux Settings beside it down with it. The owner's
Settings, which has the same bundle identifier as an installed copy, was
not touched, because the engine matches Settings by its bundle path.

## A signal leaves Settings up

`kill -TERM` on the scratch engine (how `dev-update.sh` restarts it):
the engine was gone, port 7898 was free, and LunaLux Settings was still
running. That is the case where its page says "LunaLux is not running"
and offers Start LunaLux. The cover itself was not seen: there was no
screen-recording permission, and none was asked for.

## The window

- Settings started the scratch engine, loaded the page, and kept running
  while the page polled and retitled itself, which fires the new title
  observer.
- `/api/status` answered `machine: r51-scratch`, the name the page puts
  in the title.

Not driven here, because they need a click or a screen: View ▸ Reload,
the file and folder pickers, the window's title text, the bars, and Back.
See the brief's "Owed" list.

## The page (headless Chrome, `scripts/ui-render-check.py`)

    remote-bar   scrolled 4115px · bar at 0px · 'Back the-brain · 10.0.0.155'
                 · Back on top: True, over the cover: True
    OK: every scenario rendered the way the page promises.

Against `main`'s page (`--page`):

    - remote-bar: the scenario did not run (main has no Back button)
    - machines: lab-brat's Open is a A, not a button
    - machines: lab-brat's wall has no button

## The proxy (`tests/network_door.rs`)

`a_walls_page_through_the_engine_carries_settings_bar_and_its_api_does_not`
covers both cases. This machine's wall at `/apps/<port>/` gets a neutral
bar, Back to `/#machines`, and the title "LunaLux Settings — <machine> ·
Multiview 1". Another machine's wall, reached through two engines, gets
the yellow bar, exactly once. The wall's JSON answer comes through
byte for byte.

## Screenshots

`machines-before-main.png` is `main`'s Machines page: Open and the walls
are links. `machines-after.png` is this branch's: they are buttons, and a
wall's name stays on one line. There is no screenshot of the fixed bar:
headless Chrome's `--screenshot` does not show a page scrolled with a
sticky element. Its measured position, above, is the evidence.
