//! The publishing half: the machine's one PTP service.

use std::fs::OpenOptions;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::error::ClockError;
use crate::map::{create_private_dir, lock_exclusive, Mapping};
use crate::region::{PublishedClock, REGION_LEN};

/// The machine's PTP clock, from the side that writes it.
///
/// Creating one **claims the host's PTP clock**: it takes an exclusive
/// `flock` on the region, so a second service on the same machine refuses
/// to start rather than presenting a second PTP port to the network
/// (ADR 0030 §1). Dropping one retires the region and unlinks it, which
/// is the whole of "PTP is off": there is no flag for a reader to
/// misinterpret, only a file that is there or is not.
pub struct ClockWriter {
    map: Mapping,
    path: PathBuf,
    domain: u8,
    pid: u32,
}

impl ClockWriter {
    /// Claims this machine's clock at the standard path
    /// ([`crate::region_path`]).
    pub fn create(domain: u8) -> Result<ClockWriter, ClockError> {
        ClockWriter::create_at(&crate::region_path(), domain)
    }

    /// Claims a clock at an explicit path — the seam a test uses so two
    /// processes can share a region without touching the developer's own.
    pub fn create_at(path: &Path, domain: u8) -> Result<ClockWriter, ClockError> {
        let io = |source| ClockError::Io {
            path: path.to_path_buf(),
            source,
        };
        create_private_dir(path).map_err(io)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(io)?;

        // Before sizing or mapping anything: if another service holds
        // this, we are the second follower on this machine and must not
        // exist.
        if !lock_exclusive(&file).map_err(io)? {
            // Read the incumbent's pid out of its own region, so the
            // refusal names the process rather than just the fact.
            let writer_pid = Mapping::open(file, false)
                .ok()
                .and_then(|map| map.region().read())
                .map(|clock| clock.writer_pid)
                .filter(|pid| *pid != 0);
            return Err(ClockError::AlreadyPublishing {
                path: path.to_path_buf(),
                writer_pid,
            });
        }

        // Sized before mapping, so no access can fall off the end of the
        // object. A file left behind by a crashed service is already this
        // long, and `set_len` is happy to leave it there.
        file.set_len(REGION_LEN as u64).map_err(io)?;
        let map = Mapping::open(file, true).map_err(io)?;
        let pid = std::process::id();
        map.region().initialise(domain, pid);
        Ok(ClockWriter {
            map,
            path: path.to_path_buf(),
            domain,
            pid,
        })
    }

    /// Where this clock lives, for a diagnostics surface to print.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publishes one reading.
    ///
    /// The domain and the publishing pid are stamped from this writer
    /// rather than taken from `clock`, because they are facts about the
    /// service and a caller that had to remember them is a caller that
    /// will one day forget.
    pub fn publish(&self, clock: &PublishedClock) {
        self.map.region().publish(&PublishedClock {
            domain: self.domain,
            writer_pid: self.pid,
            ..*clock
        });
    }

    /// Refreshes the heartbeat alone — *the service is alive*.
    ///
    /// Called from the service's own loop rather than only when a PTP
    /// sample arrives, so that a follower which has lost its grandmaster
    /// still reads as running. Whether the *clock* is good is lock state's
    /// job, and it is a different question.
    pub fn beat(&self, raw_ns: u64) {
        self.map.region().beat(raw_ns);
    }

    /// Reads back what this writer published — how the service answers
    /// the control channel without mapping its own region twice.
    pub fn published(&self) -> Option<PublishedClock> {
        self.map.region().read()
    }
}

impl Drop for ClockWriter {
    fn drop(&mut self) {
        // Retire first: a reader that already holds the mapping sees the
        // clock go away even though its pages outlive the unlink.
        self.map.region().retire();
        // Unlink only if the path still names *our* region. A service
        // that was replaced while this one was shutting down must not
        // delete its successor's clock.
        let ours = self.map.file().metadata().ok();
        let theirs = std::fs::metadata(&self.path).ok();
        let same = match (ours, theirs) {
            (Some(a), Some(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        };
        if same {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
