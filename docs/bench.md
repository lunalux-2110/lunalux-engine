# The test bench

Every performance figure in these docs was measured on the machines below.
The test evidence, the scripts and some code comments call them by their host names.
This page says what each name is.

| Name | Hardware | Network | Usual role |
|---|---|---|---|
| `prawnstar` | MacBook Air, Apple M4, fanless | CalDigit Connect 10G (Aquantia AQC113) over Thunderbolt | Development; walls; sender for short runs |
| `lab-brat` | Mac mini, Apple M1, with a fan | Built-in 10 GbE (Aquantia) | Always on: long soaks, receiving, PTP |
| `the-brain` | Ubuntu, x86-64 desktop, 8 cores / 16 threads, NVIDIA RTX A6000 | Intel X540 10 GbE | Linux: walls, sending, PyroWave on Vulkan, the Linux test gate |
| Unit A, Unit B | Two Blackmagic 2110 IP Converter 3x3G | 10 GbE | SDI ⇄ ST 2110, both directions; SDI sources on every input; NMOS devices |
| the switch | A 10 GbE switch with jumbo frames on | MTU 9000 between LunaLux machines; the converters stay at 1500 | The media network |

Each computer also has a separate management network (Wi-Fi or a 1 GbE port).
Package installs, SSH and the internet go over that, never over the media network.

## Older names in the evidence

| Name | What it was |
|---|---|
| `prawnstar`, before 2026-11-29 | A MacBook Air, Apple M2 (Mac14,2), on a Thunderbolt 10 GbE adapter. Its runs are labelled M2 or Air |
| `shrimpbrat` | A Mac with Apple M4, used in September 2026 for receive-and-send tests |

## Reading a figure

- "1080p60 raw" is ST 2110-20, 4:2:2 10-bit, about 2.6 Gb/s and 257,000 standard-size packets a second.
- "Lost" counts packets that never arrived. "Late" counts packets the sender put on the wire after their slot.
- Each run's evidence records the machine, build and settings, so a figure can be traced to what produced it.
- Short runs (45 seconds) diagnose; soaks (30 minutes to days) certify.
