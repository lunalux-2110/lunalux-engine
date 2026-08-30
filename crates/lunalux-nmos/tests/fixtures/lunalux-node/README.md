# Recorded NMOS responses — LunaLux's own node

Captured 2026-08-30 (M6-05) from the node this machine's Bench was hosting
at `http://127.0.0.1:7811`, with plain `curl`.

| File | Endpoint |
|---|---|
| `devices.json` | `GET /x-nmos/node/v1.3/devices` |

One device, and its `controls` list is **empty**. That is not a capture
mistake: M6-02 built the IS-04 read side and left IS-05 to M6-04, and the
node says so rather than advertising a connection API it does not serve
("advertising a `staged`/`active` surface that is not there would be a
worse lie than a 404" — M6-02's SESSION-NOTES).

It is here because it is the shape a controller has to handle honestly: a
node that can be listed, whose senders can be read and patched *onto* other
people's receivers, but which cannot itself be routed to yet. The client
refuses it by name — `NmosError::NoConnectionApi` — instead of PATCHing a
guessed URL and reporting the 404 that comes back.

Re-capture it after M6-04 lands and this file becomes the *before* picture;
the test that reads it should then gain the *after* one beside it.
