# BMD_Unit_A SDI 1 — measured audio channel map

Run: 20260921-163720 · group 239.21.10.3 · iface en5
Signal: `pattern bars --with-tone --tone-embed --tone-ident --ptp`
(16 channels, channel n = n beeps, one channel at a time, ~28 s a cycle)

Listen to each SDI channel and write down how many beeps you counted.
The beep count IS the stream channel number.

| SDI ch | beeps heard | => stream ch |
| -----: | ----------: | -----------: |
|      1 |             |              |
|      2 |             |              |
|      3 |             |              |
|      4 |             |              |
|      5 |             |              |
|      6 |             |              |
|      7 |             |              |
|      8 |             |              |
|      9 |             |              |
|     10 |             |              |
|     11 |             |              |
|     12 |             |              |
|     13 |             |              |
|     14 |             |              |
|     15 |             |              |
|     16 |             |              |

Standing hypothesis (bench, 2026-09-21): a **+2 offset** — stream ch1
lands on SDI ch3, so SDI n carries stream n-2 and stream 15 and 16 land
where SDI 1 and 2 would be, or nowhere. The box has no mapping setting;
its only audio control is an embedded-channel-count picker.

Confirmed / refuted: **not yet — the ears half is pending.**

Notes:

AUD-01's session ran this script at the bench on 2026-09-21 and verified
everything a machine can verify, which is the half above the pause:

- the PTP follower locked and the SDP declares
  `ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127` with
  `mediaclk:direct=0` (see `pattern.sdp`);
- the essence is the shape this box actually embeds — `L24/48000/16` at
  `ptime:0.125`, the 16ch/125us native shape (2026-09-21);
- both IS-05 patches returned 200 and both receivers came up
  `master_enable=True rtp_enabled=True` on 239.21.10.3:5004 and :5006
  (see `patch.log`).

The session then stopped the run rather than sit on live hardware. What
is left is the part only a person can do: put a monitor on each SDI
channel, count the beeps, and fill in the table. Re-run
`bash scripts/channel-map-check.sh` and take as long as you like — it
holds until Ctrl-C.
