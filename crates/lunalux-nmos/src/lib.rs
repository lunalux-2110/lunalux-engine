//! NMOS: IS-04 discovery and IS-05 connection management.
//!
//! Control-plane crate (async is appropriate here per ADR 0001's rider;
//! this half is blocking because it serves a poll loop, not a runtime).
//! Goal doc: `../lunalux-meta/goals/lunalux-nmos.md`.
//!
//! # What exists today
//!
//! The **client** half — the controller side: list a device's senders, read
//! and change whether they are transmitting, fetch what they are sending.
//! It was written for LunaLux Bench (M2-08) and lives here rather than in
//! the tool on purpose: it is exactly the client half of M6's scope, so M6
//! inherits a client already proven against real hardware instead of
//! starting cold.
//!
//! The **node** half — registering LunaLux's own senders and receivers with
//! a registry and answering IS-05 for them — is M6 and not written yet.
//!
//! ```no_run
//! use lunalux_nmos::NmosClient;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let device = NmosClient::connect("10.0.0.2", 8090);
//! let sender = device.find_video_sender("SDI 1")?;
//! if !device.active(&sender)?.transmitting {
//!     device.set_transmitting(&sender, true)?;
//! }
//! println!("{} is sending {}", sender.display_name(), device.stream_format(&sender)?.label());
//! # Ok(())
//! # }
//! ```
//!
//! Errors are written for the person at the bench: [`NmosError`] says what
//! is wrong in one sentence and [`NmosError::what_to_do`] says what to do
//! about it.

mod client;

pub mod error;
pub mod http;
pub mod model;

pub use client::{NmosClient, DEFAULT_TIMEOUT};
pub use error::{Explained, NmosError};
pub use http::{HttpResponse, HttpTransport, Method, TcpTransport, TransportError};
pub use model::{ConnectionState, Destination, Essence, Sender, StreamFormat};
