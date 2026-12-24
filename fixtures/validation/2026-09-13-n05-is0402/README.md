# N-05 — conformance evidence for LunaLux's own IS-04 registry

**2026-09-13, dev Mac (prawnstar).** The registry built by N-05
(`crates/lunalux-nmos-registry`, hosted by Bench) measured two ways, both
against software this project did not write — ADR 0021's requirement that
a registry of ours be proved by *someone else's* node rather than by our
own.

## What was running

    lunalux-bench --iface en0 --port 7899 --node-port 7898 --registry-port 8235

so the registry served `192.168.1.209:8235` on `en0` and nowhere else
(ADR 0020 §4), advertised there and nowhere else.

## 1. A third-party node registered and was served

`rhastie/nmos-cpp` running as a **node** (not the rig's own virtnode, so
nothing N-04 was using moved), pointed at this registry — see
`thirdparty-node.json`. It registered a node, a device, 10 sources, 10
flows, 10 senders and 10 receivers; all read back correctly through the
Query API, filters and paging included.

Stopping the container, with a 12-second expiry:

    t=0s    docker stop
    t=1..10 nodes=1 senders=11
    t=11s   nodes=0 senders=0        ← garbage collected with everything under it
    GET /x-nmos/query/v1.3/nodes/{id} → 404

Restarting it re-registered under the same API without duplication, and a
repeat POST of an unchanged node answered 200 with the node count still 1.

## 2. AMWA NMOS Testing — IS-04-02 (Registry), v1.3

`is-04-02-result.json`, from `amwa/nmos-testing` run against
`192.168.1.209:8235` for both the Registration and Query APIs. **96
results: 59 pass, 6 fail, 3 optional features not implemented, 4 could
not test, 16 disabled, 7 not applicable, 1 manual.** Stable across three
consecutive runs.

Every substantive registry test passes, including all nine pagination
tests, the 400/409 refusals, heartbeat health, and both garbage-collection
tests (27 and 28).

The six failures, none of them a defect in the registry:

| Test | Why |
|---|---|
| `test_01`, `test_02` (mDNS) | The testing tool runs in a Docker container under colima and cannot hear the host's multicast DNS. Verified independently with `dns-sd` on the host — see `dns-sd.txt`: all three service types present on `en0`, port 8235, `pri=10 api_ver=v1.3 api_proto=http api_auth=false`, which is exactly what the test checks for. |
| `test_23_1`, `test_29`, `test_29_1`, `test_31` | Query **WebSocket subscriptions**, scoped out of N-05 in writing. The REST Query API answers; `POST /subscriptions` answers 501. |

`test_24`, `test_24_1`, `test_25` are RQL and ancestry queries, which
IS-04 marks optional and which the tool reports as "Not Implemented"
rather than as failures. `test_22*` and `test_32` are N/A because this
registry serves one API version. The 16 disabled tests are IS-10
authorization, a stated non-goal.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-n05-is0402/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-n05-is0402/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-n05-is0402/`.*
