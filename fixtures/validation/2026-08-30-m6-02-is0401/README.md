# AMWA IS-04-01 Node API conformance — M6-02, 2026-08-30

The acceptance gate for M6-02: the industry conformance suite, run against
LunaLux Bench's hosted NMOS node. Conformance is a *measurement* here, the
same way loss is — "it works with the one box we own" is not a result.

## What was run

- **Suite**: [AMWA nmos-testing](https://github.com/AMWA-TV/nmos-testing)
  at commit `4779eed`, IS-04-01, against IS-04 **v1.3**.
- **Under test**: `lunalux-bench` (release) hosting `lunalux-nmos-node` on
  `http://127.0.0.1:7811`, with one live sender — a Demo running
  `lunalux-pattern` at 640x480@25 to `239.21.10.1:5004`.
- **Machine**: ARM Mac, macOS 15 (Darwin 25.6.0), Python 3.9.6.
- `lunalux-config.toml` is the settings the node was built from
  (deliberately `lo0`, so the run put no traffic on the bench network) and
  `nmos-testing-UserConfig.py` is the suite's configuration, both kept so
  the run can be repeated exactly.

Reproduce:

```
LUNALUX_CONFIG=<this dir>/lunalux-config.toml target/release/lunalux-bench
curl -X POST http://127.0.0.1:7899/api/demo/start \
  -d '{"pattern":"bars","level":100,"width":640,"height":480,"rate":25,
       "moving":false,"group_index":0,"channel":"SDI 1","watch":false}'
python nmos-test.py suite IS-04-01 --host 127.0.0.1 --port 7811 --version v1.3
```

## Result: 74 tests — 22 pass, 6 fail, 46 not run

Every automatic schema-validation test passes (`auto_node_1`–`auto_node_16`):
each documented path answers, the responses validate against IS-04 v1.3's own
schemas, the `Content-Type` and CORS headers are right, and an unknown path
gives a 404 in the error shape the specification defines. So do all eight
resource-integrity tests: unique UUIDs, devices referring to their senders,
clocks lining up with sources, grain rates dividing correctly, source and
flow formats matching, the manifest served as `application/sdp`, and the
node signalling the protocol and address it is actually reachable on.

**The six failures are two causes, and both are known scope boundaries.**

- `test_04`, `test_07`, `test_08`, `test_09`, `test_10` — "not found in the
  registry". This node does not register with a registry; that is **M6-06**,
  and advertising itself over mDNS is **M6-03**. Both are explicitly out of
  M6-02's scope. Nothing is wrong with the resources themselves: the same
  documents pass every schema test above.
- `test_19` — "Sender does not list any `interface_bindings`". An artefact
  of hosting the node on **loopback** for this run. IS-04 identifies an
  interface by its MAC address, loopback has none, so the node honestly
  advertises no interfaces and its sender is bound to none. On a machine
  with a real media interface configured the node advertises it and the
  sender binds to it — covered by unit tests in `lunalux-nmos-node` and
  `lunalux-bench::node`, but **not yet measured by this suite on a real
  NIC**. See M6-02's SESSION-NOTES.

The 46 that did not run are 25 disabled (registry and authorization tests
switched off — this version has no auth by design, a stated v1 non-goal),
15 "could not test" (all but one because the node has no **receivers**,
which is M6-04's subject), 3 not applicable (setup/teardown), 2 not
implemented (BCP-002-01 grouping tags and BCP-002-02 asset tags, neither
claimed) and 1 manual (`test_22`, resource ids across a reboot — verified
by hand instead: the node and its sender kept their UUIDs across a real
process restart, and by a ten-restart unit test).

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-02-is0401/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-02-is0401/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-m6-02-is0401/`.*
