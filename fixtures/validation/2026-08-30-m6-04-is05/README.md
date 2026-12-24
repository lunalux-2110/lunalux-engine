# AMWA IS-05-01 and IS-04-01 conformance — M6-04, 2026-08-30

M6-04's acceptance gate: the industry suite run against LunaLux Bench's
hosted node, now that it has receivers and a Connection API. Conformance is
a *measurement*, the same way loss is — the same standard M6-02 set.

## What was run

- **Suite**: [AMWA nmos-testing](https://github.com/AMWA-TV/nmos-testing)
  at commit `4779eed` — the same commit M6-02 used, so the two IS-04-01
  results are comparable.
- **Under test**: `lunalux-bench` (release) hosting `lunalux-nmos-node` on
  `http://127.0.0.1:7911`, with one live sender (a Demo running
  `lunalux-pattern` at 640x480@25 to `239.21.10.1:5004`) and the four
  standing viewer receivers.
- **Machine**: ARM Mac, macOS 15 (Darwin 25.6.0), Python 3.9.6.
- `lunalux-config.toml` is the settings the node was built from
  (deliberately `lo0`, so the run put no traffic on the bench network) and
  `nmos-testing-UserConfig.py` is the suite's configuration.

Reproduce:

```
target/release/lunalux-bench --config <this dir>/lunalux-config.toml
curl -X POST http://127.0.0.1:7910/api/demo/start -d '{"pattern":"bars",
  "level":100,"width":640,"height":480,"rate":25,"moving":false,
  "group_index":0,"channel":"SDI 1","watch":false}'
python nmos-test.py suite IS-05-01 --host 127.0.0.1 --port 7911 --version v1.1
python nmos-test.py suite IS-04-01 --host 127.0.0.1 --port 7911 --version v1.3
```

## IS-05-01: 81 tests — 36 pass, **0 fail**, 26 could not test, 12 n/a, 7 disabled

Every test that applies to a receiver passes: the base paths, the schema of
every document, `constraints`, `staged`, `active`, `transporttype`, the bulk
endpoint, immediate activation, relative and absolute scheduled activation,
the refusal of a patch that does not make sense, and the rule that an active
document never contains `auto`.

**The 26 that could not test are all sender tests**, every one of them, and
that is a scope decision rather than a gap. `single/senders/` is an honest
empty list: LunaLux's senders are started and stopped by the thing
generating their pictures — the Demo panel, a pattern process — not by a
controller staging transport parameters. A sender listed there would be one
a controller could PATCH and see nothing happen. They stay fully usable from
IS-04, where a controller reads `manifest_href` and gets the transport file,
which is exactly how M6-05's cross-node patch works.

The 12 not-applicable are the suite's own superseded tests ("replaced by
'auto' test") plus setup/teardown; the 7 disabled are authorization, an
explicit v1 non-goal.

### Four things the suite corrected, all now fixed

Worth recording, because each was a place the specification says something
this implementation had assumed otherwise:

1. **`/active` keeps the activation mode.** The first run failed
   `test_26`/`28`/`30` because this node cleared `mode` and `requested_time`
   in the active document, reasoning that they described an intention rather
   than a fact. The suite's `_check_perform_activation` requires
   `active.activation.mode` to equal the mode used and, for a scheduled
   activation, `requested_time` to equal the time asked for: `/active` is the
   record of *how* a receiver came to be doing what it is doing, which a
   controller reconciling a scheduled cut reads back.
2. **IS-05's transport type is the URN *base*.** `transporttype` answers
   `urn:x-nmos:transport:rtp`, not IS-04's `urn:x-nmos:transport:rtp.mcast`.
   The schema is explicit — "with any subclassifications or versions
   removed" — and `.mcast` is not in its enum. The two specifications name
   the same transport at different depths on purpose: IS-04 says *how* the
   stream travels, IS-05 says *which family of transport parameters* the
   constraints are about, and multicast and unicast RTP share those.
3. **`GET /x-nmos` must list `connection/` as well as `node/`.** A
   controller walking down from the root would otherwise conclude this
   machine does no connection management.
4. **An active document must have no `auto` in it before the first
   activation either.** A receiver nobody has ever routed to is not
   receiving, and is still perfectly clear about which interface and port it
   would use.

## IS-04-01: 74 tests — 25 pass, 7 fail, 12 not implemented, 25 disabled, 1 could not test, 1 manual

M6-02's run was 22 pass / 6 fail / 46 not run. Receivers existing retires
most of that "not run" list.

**The 7 failures are the same two causes M6-02 recorded, and both stand.**

| Test | Why it stands |
|---|---|
| 04, 07, 08, 09, 10, **11** | "Not found in the registry" — this node does not register with one, which is **M6-06**. `test_11` is the receiver, and is new only because there was no receiver to look for before. Every one of these documents passes its schema test above. |
| 19 | "Sender does not list any `interface_bindings`" — an artefact of hosting on **loopback** for this run. IS-04 identifies an interface by its MAC, loopback has none, so the node advertises no interfaces and the sender binds to none. **Still not measured on a real NIC**; see M6-02's SESSION-NOTES and M6-04's. |

`test_19_01` ("could not test — Node 'interfaces' is empty") is the same
loopback cause.

**`test_13`, `test_14` and `auto_node_10` were failures in the first run of
this session and are now correct.** They exercise IS-04's legacy
`PUT .../receivers/{id}/target`, the pre-IS-05 way of pointing a receiver,
which only became reachable once this node had receivers at all. It now
answers **501** — which the specification allows, and which the suite records
as "Node indicated that basic connection management is not supported" — with
a debug line naming the `sr-ctrl/v1.1` control to use instead. Implementing
it properly would be a second door onto IS-05's machinery with none of its
staging: no way to stage a change, schedule one, or read back what happened.

The remaining 10 "not implemented" are capabilities this node does not
claim: BCP-004-01 receiver `constraint_sets` (7), BCP-002-01 grouping tags,
BCP-002-02 asset tags, and receiver `caps` versions. `test_22` (ids across a
reboot) is manual and is covered instead by the ten-restart unit test in
`lunalux-bench::node`. The 25 disabled are registry and authorization tests.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-04-is05/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-04-is05/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-04-is05/`.*
