//! Classic pcap reading and fixture-replay helpers, shared by LunaLux's dev
//! tools and tests.
//!
//! **This is a dev/tool concern, not engine-core** — it exists because
//! `lunalux-probe`, `lunalux-viewer-dev`, and `lunalux-stream`'s own test
//! suite each grew a copy of the same ~250 lines (M2-02's rule: "a third
//! caller makes it a shared crate"; M3-01 became that third caller). No
//! engine crate below `lunalux-stream` may depend on this one, and nothing
//! here is on a hot path — it reads whole files into memory and exists to
//! turn them into `PacketSource` implementations for a session to run
//! against.
//!
//! - [`reader`] — the classic pcap container format only: magics,
//!   timestamps, typed errors. The one parser `grep -r "0xA1B2C3D4"` finds.
//! - [`capture`] — wires [`reader`] to `lunalux_net::unwrap_ethernet` (the
//!   Ethernet/VLAN/IPv4/UDP unwrap, which lives in `lunalux-net` because the
//!   BPF receive path needs the same logic — see that crate's `link`
//!   module) to answer "give me this stream's UDP payloads".
//! - [`replay`] — [`replay::PcapReplaySource`]: a `PacketSource` that paces
//!   off the capture's own timestamps and can loop a short fixture into a
//!   continuous RTP timeline.
//! - [`fixed_step`] (feature `mock`) — [`fixed_step::ReplaySource`]: a
//!   `PacketSource` for tests that want a manually-advanced clock instead
//!   of real-time pacing.

pub mod capture;
pub mod reader;
pub mod replay;

#[cfg(feature = "mock")]
pub mod fixed_step;

pub use capture::{destinations, read_udp_stream, Capture, CapturedPacket, Destination};
pub use reader::{PcapError, PcapReader, PcapRecord};
pub use replay::{Loop, Pacing, PcapReplaySource};

#[cfg(feature = "mock")]
pub use fixed_step::ReplaySource;
