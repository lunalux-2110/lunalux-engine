//! Why a tool has no clock, in a sentence it can print.

use std::path::PathBuf;
use std::time::Duration;

/// Everything that can stop a reader getting the host's PTP time.
///
/// Each one answers the question a person is actually asking — *why has
/// my sender not got a clock?* — so a tool can print it and stop, rather
/// than falling back to something it did not say out loud.
#[derive(Debug, thiserror::Error)]
pub enum ClockError {
    /// No region file. PTP is off on this host, which is the ordinary
    /// state of a machine nobody has turned it on for.
    #[error(
        "this machine's PTP service is not running (no clock at {}) — turn PTP on in \
         LunaLux Bench's Settings",
        path.display()
    )]
    NotRunning {
        /// Where the region would have been.
        path: PathBuf,
    },

    /// The file is there and nothing is publishing into it: the service
    /// crashed, or the region outlived a reboot.
    #[error(
        "this machine's PTP service has stopped — {} has not been written for {:.1}s",
        path.display(),
        age.as_secs_f64()
    )]
    Stale {
        /// The region that stopped being written.
        path: PathBuf,
        /// How long since its last heartbeat. Zero when the heartbeat is
        /// in the *future*, which means the region outlived a reboot.
        age: Duration,
    },

    /// A region written by a LunaLux that does not agree with this one.
    /// Cannot happen through the shipped path — the version is in the
    /// filename — but a hand-placed file can do it.
    #[error("{} is a version {found} PTP clock; this LunaLux reads version {expected}", path.display())]
    UnsupportedVersion {
        /// The region that could not be read.
        path: PathBuf,
        /// The version it declares.
        found: u32,
        /// The version this build understands.
        expected: u32,
    },

    /// Wrong magic, or the wrong length. Not our region at all.
    #[error("{} is not a LunaLux PTP clock region ({why})", path.display())]
    Malformed {
        /// The file that was mapped.
        path: PathBuf,
        /// What was wrong with it.
        why: &'static str,
    },

    /// The sequence lock never settled: a writer died in the middle of an
    /// update and left it odd forever.
    #[error(
        "{}'s sequence lock never settled — the PTP service died mid-update",
        path.display()
    )]
    Corrupt {
        /// The region that could not be read consistently.
        path: PathBuf,
    },

    /// The ordinary filesystem reasons: no permission, no such directory,
    /// a full disk while creating.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path being opened or created.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: std::io::Error,
    },

    /// Another PTP service on this machine already holds the region's
    /// lock. **This is ADR 0030 §1 enforced rather than assumed**: a
    /// second follower would present a second PTP port to the network.
    #[error(
        "another LunaLux PTP service is already publishing to {} (pid {}) — one follower per \
         machine (ADR 0030)",
        path.display(),
        match writer_pid { Some(pid) => pid.to_string(), None => "unknown".to_string() }
    )]
    AlreadyPublishing {
        /// The region the other service holds.
        path: PathBuf,
        /// Which process holds it, when the region says.
        writer_pid: Option<u32>,
    },
}

impl ClockError {
    /// The region this error is about.
    pub fn path(&self) -> &std::path::Path {
        match self {
            ClockError::NotRunning { path }
            | ClockError::Stale { path, .. }
            | ClockError::UnsupportedVersion { path, .. }
            | ClockError::Malformed { path, .. }
            | ClockError::Corrupt { path }
            | ClockError::Io { path, .. }
            | ClockError::AlreadyPublishing { path, .. } => path,
        }
    }

    /// Whether this is the everyday "nobody has turned PTP on" answer
    /// rather than something wrong.
    ///
    /// A tool tells those apart because they deserve different words: one
    /// is a setting, the other is a fault.
    pub fn is_off(&self) -> bool {
        matches!(self, ClockError::NotRunning { .. })
    }
}
