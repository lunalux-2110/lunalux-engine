# LX-04 — DNS-SD on Linux: the-brain as a first-class NMOS node

Run on **the-brain** (Ubuntu 26.04, avahi-daemon 0.8) against the bench,
2026-09-22, from a clean clone of `task/LX-04-linux-dnssd` at `a5660b6`
built by `scripts/linux-dev-update.sh`.

Two NICs, and the distinction the run turns on:

| | interface | address | what it is |
|---|---|---|---|
| media | `ens6` | 10.0.0.155 | the 2110 island — no default route |
| management | `eno1` | 192.168.1.210 | the office LAN |

## What each file shows

| file | what it is |
|---|---|
| `01-the-brain-environment.txt` | the box, the avahi packages, the library that got linked, and the proof that `DNSServiceGetAddrInfo` is not among its exported symbols |
| `02-the-brain-discovery.json` | **the-brain's own discovery listing**, NMOS link on `ens6` |
| `03-lab-brat-discovery.json` | **a Mac's listing of the same network at the same moment** — the-brain seen from Bonjour |
| `04-the-brain-node-self.json` | the IS-04 node document the-brain served |
| `05-the-brain-node-senders.json` | its two senders, as a controller reads them |
| `06-out-of-band-the-brain.json` | the same box with the NMOS link moved to `eno1` |
| `07-out-of-band-lab-brat.json` | the Mac's listing at that moment — the-brain correctly gone |
| `08-the-missing-package.txt` | the clean-clone build, the `setup` report both ways, the refusal, and the escape hatch |

## The acceptance, in the files

**the-brain registers over avahi and appears in NMOS discovery alongside
the Macs and both converters** — `03`, read on lab-brat (macOS, Bonjour),
with no address typed anywhere:

```
LunaLux (10.0.0.155)     the-brain.local:17841   api v1.3  senders=2 receivers=2
LunaLux (10.0.0.99)      lab-brat.local:7811     api v1.3  senders=2 receivers=3   <- that machine
bmd_nmos_10-0-0-2:8090   BMD-Unit-A.local:8090   api v1.3  senders=9 receivers=9
bmd_nmos_10-0-0-3:8090   BMD-Unit-B.local:8090   api v1.3  senders=9 receivers=9
```

**the-brain also discovers them** — `02`, the same four rows read on the
Linux box, itself marked as itself.

**A controller sees its senders and receivers by name without being told
its address.** The `senders=2 receivers=2` in `03` is not a guess: lab-brat
browsed, resolved `the-brain.local:17841` off the daemon, and read the Node
API there. `05` is what it read.

**The advertise interface is settable, separate from media.** In `06` the
NMOS link is `eno1` while video stays on `ens6`: the box advertises
`LunaLux (192.168.1.210)` on the management network and browses only
there, finding nothing else NMOS on the office LAN. In `07`, taken at the
same moment, lab-brat no longer sees it at all — the narrowing ADR 0020
asks for, holding on Avahi exactly as it does on Bonjour.

**A clean-clone build links avahi, and the named error fires without the
package** — `08`.

## What Avahi does differently, all four measured here

1. `DNSServiceGetAddrInfo` **does not exist** — absent from the header and
   from `libdns_sd.so`'s exports (`01`), so declaring it would fail at the
   link line. `resolve_address` queries the `A` record instead.
2. **The local-only interface index is refused** (`kDNSServiceErr_Unsupported`
   to both register and browse), so it is refused up front and in those
   words rather than reported as the platform having no discovery.
3. **A name conflict is returned synchronously** as
   `kDNSServiceErr_NameConflict`, where Bonjour returns success and renames
   in its callback. LunaLux does the renaming on that backend, in Bonjour's
   own `Name (2)` spelling.
4. **A daemon that is not answering reads as `kDNSServiceErr_Unknown`**, not
   `kDNSServiceErr_ServiceNotRunning`, so both now point at `avahi-daemon`.

Everything else — browse, resolve, TXT watch, `DNSServiceUpdateRecord`
pushing a `ver_*` change, and R-30's per-interface narrowing — behaves as
it does on Bonjour.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/lx-04-linux-dnssd-20260922-092018/`.*
