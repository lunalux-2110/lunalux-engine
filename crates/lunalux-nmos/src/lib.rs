//! NMOS: IS-04 discovery and IS-05 connection management.
//!
//! Control-plane crate (async is appropriate here per ADR 0001's rider;
//! this half is blocking because it serves a poll loop, not a runtime).
//! Goal doc: `../lunalux-meta/goals/lunalux-nmos.md`.
//!
//! # What exists today
//!
//! The **client** half — the controller side: list a device's senders, read
//! and change whether they are transmitting, fetch what they are sending;
//! list a device's receivers and patch one onto a stream. It was written
//! for LunaLux Bench (M2-08) and LunaLux Pattern's hardware demo (M4-05)
//! and lives here rather than in a tool on purpose: it is exactly the
//! client half of M6's scope, so M6 inherits a client already proven
//! against real hardware instead of starting cold.
//!
//! The **registration** half — putting LunaLux's own node on a registry
//! and keeping it there ([`registration`], N-04). It is the node's client
//! of somebody else's Registration API, which is why it lives beside the
//! controller client rather than in `lunalux-nmos-node`: both halves of
//! this crate are things LunaLux says *to* another machine. Answering
//! IS-04/IS-05 for our own resources is `lunalux-nmos-node`'s job.
//!
//! ```no_run
//! use lunalux_nmos::NmosClient;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let device = NmosClient::connect("192.0.2.10", 8090);
//! let sender = device.find_video_sender("SDI 1")?;
//! if !device.active(&sender)?.transmitting {
//!     device.set_transmitting(&sender, true)?;
//! }
//! println!("{} is sending {}", sender.display_name(), device.stream_format(&sender)?.label());
//! # Ok(())
//! # }
//! ```
//!
//! Patching a receiver onto a non-NMOS sender's own SDP — `lunalux-pattern`,
//! or anything else that writes a transport file instead of registering:
//!
//! ```no_run
//! use lunalux_nmos::{NmosClient, StreamSource};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let device = NmosClient::connect("192.0.2.10", 8090);
//! let receiver = device.find_video_receiver("SDI 1")?;
//! let sdp = std::fs::read_to_string("pattern.sdp")?;
//! device.patch_receiver(&receiver, StreamSource::Sdp(&sdp), true)?;
//! # Ok(())
//! # }
//! ```
//!
//! Errors are written for the person at the bench: [`NmosError`] says what
//! is wrong in one sentence and [`NmosError::what_to_do`] says what to do
//! about it.

mod client;

pub mod discovery;
pub mod dnssd;
pub mod error;
pub mod health;
pub mod http;
pub mod model;
pub mod registration;

pub use client::{Activation, NmosClient, StreamSource, DEFAULT_NODE_API, DEFAULT_TIMEOUT};
pub use discovery::{
    ApiVersion, DiscoveredNode, NodeBrowser, NodeCounters, NODE_SERVICE, REGISTER_SERVICE,
    REGISTRATION_SERVICE,
};
pub use dnssd::{DnsSdError, Txt};
pub use error::{Explained, NmosError};
pub use health::{look, NodeCondition};
pub use http::{HttpResponse, HttpTransport, Method, TcpTransport, TransportError};
pub use model::{
    AudioStream, ConnectionApi, ConnectionState, Control, Destination, Device, Essence, GroupHint,
    Receiver, ReceiverState, Sender, SentStream, StreamFormat, GROUP_HINT_TAG, MAX_UDP_CAP,
    STANDARD_UDP_SIZE_LIMIT, SUPPORTED_CONNECTION_VERSIONS,
};
pub use registration::{
    Registrar, RegistrarConfig, RegistrationApi, RegistrationError, RegistrationState,
    RegistrationStatus, RegistryAddress, RegistryBrowser, RegistrySource, ResourceKind,
    ResourceSet, Resources,
};
