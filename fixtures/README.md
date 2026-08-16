# Fixtures

Captured test data — the project's ground truth for interop testing.

Lands at M1's planned hardware session (see ADR 0005): pcap captures from the
Blackmagic 2110 IP Converter with sidecar files.

Naming: `<device>_<format>_<note>.pcap` + `<same>.md` (capture setup: device
config, network path, date) + `<same>.sdp` (the SDP the device published).

Empty until then — nothing synthetic goes here; synthetic vectors live in each
crate's tests.
