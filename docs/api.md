# The automation API

Every LunaLux engine serves one HTTP API, under `/api/v1/`.
LunaLux Settings uses nothing else, so anything Settings does, a script can do.
This page covers what automation usually needs: state, routing, events and the site token.

Routing also works through NMOS.
Every LunaLux sender and receiver is an IS-04 resource with an IS-05 connection API,
so any NMOS controller can route LunaLux without this API.

The API is pre-1.0. It may change between releases; [CHANGELOG.md](../CHANGELOG.md) says when.

## Where it listens

| Address | Who | Token |
|---|---|---|
| `http://127.0.0.1:7810/` | Scripts and apps on the same machine | none |
| `http://<NMOS address>:7810/` | Other machines and automation systems | the site token |

The port is `[bench] port` in the settings file (7810 by default).
The network address is opened only where the machine's NMOS node is on a real network.

On the network address, send the site token in a header:

```
X-LunaLux-Token: bravefox
```

`Authorization: Bearer bravefox` works too.
Without it, or with the wrong word, the answer is `401` with a sentence saying why.
A machine with no token set answers `403`: it cannot be reached from other machines at all.

Some routes are refused from the network on purpose (`403`):
anything that raises a dialog or asks for a password needs a person at the machine.

## Answers

- Reads answer `200` with a JSON document.
- Actions answer `200` with `{"ok": true, "message": "…"}` on success.
- A refusal is `400` with `{"error": "…"}`. The sentence is written for an operator, and names the device's own words when the device refused.

## This machine

| Route | Method | Gives |
|---|---|---|
| `/api/v1/engine` | GET | Who this engine is: `machine`, `address`, `version`, `node_id`, `ptp`, `on_air` (`sending`, `receiving`), `senders`, `receivers`, attached apps, utilization, `site_token_set`, `media_interface_mtu` |
| `/api/v1/status` | GET | The machine bar: `interface`, `on_air`, `headline`, `advice`, whether packet capture is usable |
| `/api/v1/ptp` | GET | The PTP follower: grandmaster, lock, offset, recent lock losses |
| `/api/v1/utilization` | GET | CPU, GPU, memory, per-card bandwidth |
| `/api/v1/machines` | GET | Every LunaLux engine found on the network, each with its `/api/v1/engine` document, and every multicast group in use |

```sh
curl -s http://127.0.0.1:7810/api/v1/engine | jq '.on_air'
```

## Routing

### What there is

`GET /api/v1/connections` lists every NMOS node this engine can see:

```
nodes[]: key, label, reachable
  devices[]: id, name
    sources[]:      id, name, essence, format, destination, sending, signal_in,
                    received_by, kind, media_type, max_udp, large_packets
    destinations[]: id, name, essence, receiving, source, source_node, source_id,
                    signal, media_types, max_udp
```

A node's `key`, a source's `id` and a destination's `id` are what the actions below take.
Nothing is typed by hand; read them from this list.

`kind` is `pattern`, `wall`, `obs`, `viewer` or `third-party`.
`signal_in: false` means the sender is on with nothing going out (a converter with no input).

### Patch

```sh
curl -s -X POST http://127.0.0.1:7810/api/v1/connections/patch \
  -H 'Content-Type: application/json' \
  -d '{"from_node":"<key>","sender":"<source id>","to_node":"<key>","receiver":"<destination id>"}'
```

The sender is switched on if it was off.
Its audio follows to the destination's audio receiver; add `"follow_audio": false` to route the picture alone.
A patch the destination cannot take is refused before anything moves:
a compressed stream to a receiver without the codec, or large packets to a receiver that has not said it takes them.

### Unpatch

```sh
curl -s -X POST http://127.0.0.1:7810/api/v1/connections/unpatch \
  -H 'Content-Type: application/json' \
  -d '{"node":"<key>","receiver":"<destination id>"}'
```

A sender this engine switched on for the route is switched off again, unless something else is receiving it.

### Switch a sender on or off

| Route | Body |
|---|---|
| `POST /api/v1/connections/switch` | `{"node": "<key>", "sender": "<source id>", "on": true}` |
| `POST /api/v1/connections/switch-all` | `{"node": "<key>", "device": "<device id>"}` turns every sender of a device on |

Only IS-05 `master_enable` changes; addresses and formats are untouched.
Off is refused while anything this engine can see is receiving the sender.
Only `POST` switches: a link or a prefetch never can.

## Events

```
GET /api/v1/events?after=<seq>&limit=<n>
```

```json
{"machine": "studio-mac", "newest": 30,
 "events": [{"seq": 30, "at_unix_ms": 1798124613953, "what": "Dropout",
             "stream": "studio-mac · Pattern 1", "cause": "…", "detail": "…"}]}
```

Newest first. Poll with `after` set to the last `seq` you saw.
If `newest` goes back to a small number, the engine restarted.

`what` is one of a fixed set:
Dropout, No picture, Picture back, Two senders on one group, Sender started, Sender stopped,
Route made, Route broken, Re-routed, Description changed, Patched from here, Unpatched from here,
Patch refused, Unpatch refused, PTP step, PTP lost lock, PTP locked, Machine busy.

## The site token

| Route | Method | |
|---|---|---|
| `/api/v1/site-token` | GET | `{"set": true}` or `false`. Never the word itself |
| `/api/v1/site-token` | POST | `{"token": "bravefox"}` sets it, at once |

A token is one word, at least 8 characters, no spaces. It is stored lowercase.
Set the same word on every machine. [SECURITY.md](../SECURITY.md) says what it protects.

## Other machines, through this one

```
/machines/<node id>/<rest>
```

forwards `<rest>` to that machine's engine with this machine's token, and returns its answer unchanged.
So `/machines/<id>/api/v1/engine` is another machine's engine document, asked from here.
Node ids are in `/api/v1/machines`.

## Walls and Viewer

Each wall and LunaLux Viewer serves its own page and API on its own port, on loopback:
walls from 7820 (wall 1) up to 7859, Viewer on 7815.
The engine forwards to them at `/apps/<port>/…`, so another machine reaches a wall at
`/machines/<id>/apps/<port>/…`.

| Route | Method | |
|---|---|---|
| `/api/v1/wall` | GET, PATCH | A wall's layout, tile names, labels, outputs, sound mix |
| `/api/v1/wall/snapshot` | GET | What the wall shows now, as a PNG |
| `/api/v1/viewer`, `/api/v1/viewer/windows` | GET, PATCH, POST, DELETE | Viewer's windows |

## Older paths

The 0.3 paths (`/api/<x>`, without `v1`) still answer in 0.4.
They carry a `Deprecation: true` header and a `Link` to the new path.
They go in the release after 0.4.
