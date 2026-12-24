# IS-04-01 on a real NIC — checklist item 6, cleared

2026-08-31, run by the architect session at the owner's request. Same
suite and same commit as the M6-02 run (`4779eed`), so the two are
directly comparable; the only deliberate difference is that the node was
built on **`en5` (10.0.0.100)** rather than loopback.

## Result: `test_19` passes. 26 pass, 6 fail, and every failure is the
## registry we do not have.

| | M6-02 (loopback) | this run (en5) |
|---|---|---|
| Pass | 22 | **26** |
| Fail | 6 | 6 |
| Not run | 46 | 42 |

**`test_19` — "senders list their `interface_bindings`" — now passes.**
It was the one substantive failure left, and it failed only because
loopback has no MAC address for a sender to bind to. On `en5` the node
reports `interface_bindings: ["en5"]` and the check clears. Nothing was
changed to make this pass; it was always an artifact of where the earlier
runs were pointed.

**The six remaining failures are `test_04`, `07`, `08`, `09`, `10` and
`11`** — node, device, source, flow, sender and receiver "not found in
the registry". This node does not register anywhere, by design: M6-06 is
deferred because peer-to-peer discovery is sufficient for this bench
(measured, not assumed). `test_11` is new since M6-02 only because M6-04
gave the node receivers, so a sixth registry check became reachable.
Nothing about the resources is at fault — every schema and integrity test
over the same documents passes.

## One thing worth knowing before re-running this

Both JSON files are kept. `is-04-01-via-loopback.json` is the **same
node** interrogated at `127.0.0.1:7951` instead of its advertised
address, and it fails an extra check — `test_20`, "none of the Node
`api.endpoints` match the current protocol, IP/hostname and port".

That is not a defect and should not be filed as one. The node listens on
every interface but advertises the one address it wants to be reached at;
reaching it by some other route and then complaining that route is not
advertised is the suite doing its job on a question we have already
answered deliberately. Listing `127.0.0.1` in `api.endpoints` would be
the same lie as advertising a loopback node over mDNS, which this project
already refuses to do (M6-04's loopback ruling).

**So: run this suite against the address the node advertises.** If a
future run reports `test_20`, check what `--host` it was given before
changing any code.

## Reproduce

```
git clone --depth 1 https://github.com/AMWA-TV/nmos-testing.git   # 4779eed
cd nmos-testing && python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
cp <this dir>/nmos-testing-UserConfig.py nmostesting/UserConfig.py

LUNALUX_CONFIG=<this dir>/lunalux-config.toml target/release/lunalux-bench &
curl -X POST http://127.0.0.1:7950/api/demo/start \
  -d '{"pattern":"bars","level":100,"width":640,"height":480,"rate":25,
       "moving":false,"group_index":0,"channel":"SDI 1","watch":false}'

.venv/bin/python nmos-test.py suite IS-04-01 --host 10.0.0.100 --port 7951 --version v1.3
```

The suite is not kept on this machine between runs; it is a clone away.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-is0401-real-nic/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-is0401-real-nic/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-is0401-real-nic/`.*
