# N-04 — the registration client, measured

**2026-09-13, implementation session (Opus), branch
`task/N-04-registration-client`.** Every run below is against
**`nmos-cpp`** (the AMWA reference implementation, `rhastie/nmos-cpp`
under colima) — not against any LunaLux registry. That is ADR 0021's
whole point: a node and a registry written by the same people and tested
only against each other drift from the specification together.

Rig: `~/lunalux-nmos-rig`, registry at `localhost:8010`,
`registration_expiry_interval` 12 s.

---

## 1. Conformance: our node appears in a third-party registry

LunaLux Bench started with `[registry] address = "localhost", port = 8010`
and `network.interface = "lo0"`, node on `127.0.0.1:7815`.

Read back through the registry's **Query API**, not our own:

```
node      LunaLux N-04 conformance  105b3e3e-4de6-425d-97d9-5c4c1c0f9900
          href=http://127.0.0.1:7815/  versions=['v1.3']
device    LunaLux  5e6cb143-eb83-4a93-ba30-5d16e0053881
          controls=['urn:x-nmos:control:sr-ctrl/v1.1']
sources   2   Pattern 1, Pattern 2
flows     2   Pattern 1, Pattern 2
senders   2   Pattern 1, Pattern 2   (manifest_href on each)
receivers 2   Viewer 1, Viewer 2
total     10 resources registered
```

Bench's own `/api/status` agreed, which is the operator-facing half:

```
"state": "registered",
"line": "Registered with the configured registry at localhost:8010 (10 resources).",
"active": { "endpoint": "localhost:8010", "source": "configured", "api_version": "v1.3" }
```

## 2. Both ways a node leaves a registry

| exit | what happens | measured |
|---|---|---|
| register | POST node → device → sources → flows → senders → receivers | **0.3–0.8 s**, 10 resources |
| `SIGKILL` | nothing says goodbye; the heartbeat lapses and the registry garbage-collects us | **12.4 s** (expiry interval is 12 s) |
| planned quit | deregistered explicitly before the process goes | **0.3 s** |

The planned-quit number is the one that needed a fix: Bench leaves by
`std::process::exit`, which runs no destructors, so the registrar's `Drop`
never fired and a deliberate quit was indistinguishable to a controller
from a crash. `App::leave_registry` is called on the shutdown route now.

## 3. Failover between two registries

Two more `nmos-cpp` registries (`:8012`, `:8013`), advertised over this
machine's own mDNS daemon with `pri=1` and `pri=5`. Bench given **no**
`[registry]` address, so this is entirely the discovered path.

```
joined 192.168.1.209:8012 in 19.8s — 10 resources
  knows about: ['192.168.1.209:8012 pri=1',
                '192.168.1.209:8013 pri=5',
                '192.168.1.209:8235 pri=10']
  the pri=1 registry was preferred over pri=5
  registry :8012 holds 10 of our resources
== killing the active registry (docker kill) ==
moved to 192.168.1.209:8013 in 5.4s — 10 resources
  registry :8013 holds 10 of our resources
  the full set was re-posted: 10 resources, same as before
  Bench says: Registered with the discovered registry at 192.168.1.209:8013 (10 resources).
```

**5.4 s, inside the 12 s garbage-collection window**, with the whole
resource set re-posted — a registry has no memory of a node it never
heard from.

The `192.168.1.209:8235` entry is *not* ours to claim: it is the N-05
session's LunaLux registry, which happened to be running on this machine
and was discovered over the standard machinery without being configured.
Priorities of 1 and 5 were chosen precisely so the result could not depend
on somebody else's process.

**The 19.8 s to first join is mDNS, not registration.** The
advertisements were created moments before Bench started browsing, so the
first resolve attempt missed and R-24's resolve backoff (1 s, doubling)
carried the cost. Once a registry is resolved, joining it is sub-second —
see §1 and the 5.4 s failover, which includes discovery already settled.
Worth knowing before anyone reads it as registration being slow.

## 4. The two edges that are about *not* being registered

```
== a typed registry that nothing answers at ==
  state: failing-over
  line:  Not registered with the configured registry at 127.0.0.1:1 — still trying.
  fault: no NMOS registry answered at 127.0.0.1:1 — Check that 127.0.0.1:1 is the
         right address for the registry and that this machine's NMOS link can reach
         it. LunaLux keeps working without a registry in the meantime.

== no registry anywhere ==
  state: no-registry
  line:  No NMOS registry. This machine is discoverable directly.
  fault: none — node discovery still running, the node still served
```

A wrong address must not read as `no-registry`; that is the silent no-op
the brief names, and it sends an operator looking anywhere except at what
they typed. Asserted explicitly.

---

## Two behaviours of the reference registry worth keeping

**Resource ids are validated against RFC 4122 strictly.** Not merely the
hyphenated shape — the version nibble must be 1–5 and the variant nibble
8–b. A placeholder like `11111111-2222-3333-4444-555555555555` is refused
with `schema validation failed at root - no subschema has succeeded`,
which names no field and does not mention the id. Half an hour went into
bisecting that; it is recorded here so nobody repeats it.
`lunalux-nmos-node`'s generator already stamps both nibbles and its own
tests pin the pattern, so LunaLux was never affected — but it is why
`RegistrationError::Rejected` keeps the registry's `debug` text verbatim
instead of swallowing it.

```
rfc4122 v4          8a9dbdab-4715-4088-8e52-2452335e1aa8 -> 201
bad variant nibble  11111111-2222-3333-4444-555555555555 -> 400
good variant, dummy 11111111-2222-4333-8444-555555555555 -> 201
bad version nibble  11111111-2222-0333-8444-555555555555 -> 400
```

**A heartbeat for a node the registry does not hold answers 404.** That is
*forgotten*, not *gone* — the ordinary consequence of a registry
restarting — and the right answer is to re-register the full set with the
same registry rather than failing over away from a perfectly good one.
`RegistrationApi::heartbeat` returns `Ok(false)` for it rather than an
error, so it cannot be mistaken for a reason to leave.

## The service type the brief did not know about

`nmos-cpp` advertises its Registration API under **both**
`_nmos-registration._tcp` and `_nmos-register._tcp`:

```
Registered advertisement for: nmos-cpp_registration_172-18-0-5_8010._nmos-registration._tcp.local.
Registered advertisement for: nmos-cpp_registration_172-18-0-5_8010._nmos-register._tcp.local.
```

RFC 6763 caps a DNS-SD service name at fifteen characters and
`nmos-registration` is seventeen, so IS-04 renamed it at v1.3. A node
browsing only the long spelling — which is what this brief and ADR 0021
both name — is invisible to a v1.3-only registry. `RegistryBrowser`
browses both and deduplicates by address, because one registry answering
to two names is one registry, not a spare to fail over to.

macOS's `mDNSResponder` accepts the over-long spelling in practice
(measured, both registering and browsing), so this is about what a
*registry* chooses to advertise, not what this machine can ask for.
