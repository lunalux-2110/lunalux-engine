//! The mapping, and the three calls std does not have.
//!
//! All of this crate's `unsafe` lives here, in a self-contained module
//! using the FFI pattern `lunalux-net/src/sys.rs` and
//! `lunalux-timebase/src/sys/darwin.rs` established (conventions.md: an
//! established pattern in a new place needs the SAFETY comments and no
//! ADR — and the decision to cross processes by shared memory is ADR
//! 0030 §6's, already taken).

use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use crate::region::{ClockRegion, REGION_LEN};

/// A `MAP_SHARED` mapping of the region file.
///
/// The pages outlive the `File` they came from — and outlive an `unlink`
/// of the path, which is what makes "the service quits, its readers coast
/// rather than crash" true rather than hoped for.
pub(crate) struct Mapping {
    ptr: *mut libc::c_void,
    /// Kept so the writer's `flock` lives exactly as long as its mapping.
    /// A reader keeps it for nothing but tidiness.
    file: File,
}

// SAFETY: the mapping is a fixed address for its whole life (never
// remapped, never resized) and every access to it goes through the
// atomics in `ClockRegion`. That is the same reasoning that makes an
// `&'static AtomicU64` `Send + Sync`; the only extra fact is that the
// memory is shared with another *process*, which changes nothing for
// Rust's aliasing rules because nothing here ever takes a `&mut`.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Maps `file`'s first page.
    ///
    /// `write` decides `PROT_WRITE`: a reader maps read-only so the
    /// kernel, not a code review, is what stops a consumer writing to the
    /// machine's clock.
    pub(crate) fn open(file: File, write: bool) -> std::io::Result<Mapping> {
        let prot = if write {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        // SAFETY: a null hint lets the kernel choose the address; the
        // length is this crate's constant and the file has been sized to
        // at least it by the caller (a reader checks, a writer sets it),
        // so no access through the returned pointer can fall off the end
        // of the object and raise SIGBUS.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                REGION_LEN,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Mapping { ptr, file })
    }

    /// The region, as Rust sees it.
    pub(crate) fn region(&self) -> &ClockRegion {
        // SAFETY: `mmap` returns a page-aligned address, which satisfies
        // `ClockRegion`'s alignment (asserted at or under 8 by a test in
        // `region.rs`); `REGION_LEN` is larger than the struct (also
        // asserted); and the memory stays valid until `Drop` runs, which
        // cannot happen while this borrow is alive. Another process
        // writing the same pages is exactly what the atomics are for.
        unsafe { &*(self.ptr as *const ClockRegion) }
    }

    /// The file the mapping came from, so a writer can hold its lock.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`REGION_LEN` are exactly what `mmap` returned and
        // was asked for, and no `&ClockRegion` derived from them can be
        // alive here — `region()` borrows `self`.
        unsafe {
            libc::munmap(self.ptr, REGION_LEN);
        }
    }
}

/// Takes an exclusive, non-blocking advisory lock on `file`.
///
/// `Ok(true)` when it was taken, `Ok(false)` when another process holds
/// it — which is [`crate::ClockError::AlreadyPublishing`], and is how
/// ADR 0030 §1's "one follower per host" stops being a convention.
///
/// The lock is released when every descriptor for the open file is
/// closed, so holding the `File` inside the [`Mapping`] is what keeps it.
pub(crate) fn lock_exclusive(file: &File) -> std::io::Result<bool> {
    // SAFETY: an ordinary libc call on a descriptor this process owns and
    // keeps alive for the duration; `flock` has no memory effects.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EWOULDBLOCK) => Ok(false),
        _ => Err(err),
    }
}

/// Creates `path`'s parent directory, `0700`.
///
/// Per user, deliberately: a clock another user could write is a clock
/// that can lie to your sender.
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
    {
        Ok(()) => Ok(()),
        // `recursive` already tolerates an existing directory; this is
        // only for the race where two services create it at once.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}
