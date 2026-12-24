# MV-32 — a difference tile fed by two senders of one source, loopback

`scripts/mv32-two-senders.sh --bpp 1 --seconds 25` on prawnstar, with
another session's build running (load average 40). Wall 1 free-running, so
its two outputs' RTP timestamps differ: every live verdict is **matched by
picture**, PSNR Y 31–35 dB (`wall2.log`).

A flickered to NO SIGNAL throughout: raw 1080p60 over loopback lost
1,613,666 of 2,064,857 packets in wall 2 (its last stats lines). That is
loopback on a loaded machine, not the tile: the same tile on lab-brat over
the network lost nothing (`mv-32-lab-brat-20261013-045115`).

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-32-two-senders-20261013-044708/`.*
