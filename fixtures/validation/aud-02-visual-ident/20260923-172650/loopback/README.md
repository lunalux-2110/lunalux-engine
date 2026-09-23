# AUD-02 — the numeral off the wire, on prawnstar's loopback

Not a bench run. This is the visual channel ident sent by the real
`lunalux-pattern` binary and received by the real `lunalux-probe`
binary over `lo0`, so the numeral in these PNGs is what a converter
would be handed — not what a unit test rendered into a buffer.

    lunalux-pattern bars --size 1280x720 --rate 60 --iface lo0 \
        --dest 239.99.2.2:5004 --multicast-loop \
        --with-tone --tone-embed --tone-ident --duration 26
    lunalux-probe live p.sdp --iface lo0 --duration 20 \
        --png-every 20 --png-dir png

`--tone-embed` is the bench shape: 16 channels at 125 us, the only carve
the Blackmagic converter actually embeds.

## What is in the pictures

The PNG filenames are the *probe's* own frame counter. The sender's
frame number is burnt into the identity plate as `F########`, and that
is the number the ident's clock is a function of.

| file                 | sender frame | shows                     |
| -------------------- | -----------: | ------------------------- |
| `frame_00000060.png` |          573 | channel **6**, lit        |
| `frame_00000680.png` |         1193 | channel **10**, lit       |
| `frame_00000500.png` |         1013 | channel 9, between blinks |

Each was predicted from the ident's schedule before being looked at, and
each matched: the numeral that is up, and whether it is lit, are what
the audio slot clock says at that frame's sample position.

`frame_00000500.png` is included deliberately — a dark plate in the
middle of a count is the blink, not a fault.

## What the run itself says

From `probe.log`, the last line of the 20 s join:

- video: 987 frames ok, **0 damaged**, 0 lost packets, 0 resyncs
- audio: 131652 packets delivered, **0 lost**, 0 parse errors
- **A/V skew +0.199 ms**, in tolerance (±1.0 ms), measured via RTCP
  sender reports

That skew figure is the one that matters here: the numeral and the beeps
are claimed to be the same instant, and this is the receiver's own
measurement of how far apart the two essences actually arrived.
