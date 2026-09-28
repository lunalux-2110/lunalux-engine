//! `dlopen`, `dlsym`, `dlclose` — the three calls a plugin host is.
//!
//! # The unsafe here
//!
//! Loading arbitrary code into the process is as unsafe as a program gets,
//! and no amount of Rust makes it otherwise. What this module can do is
//! make the *lifetime* rules airtight, and it does exactly one thing for
//! that: **a library is never unloaded while anything that came out of it
//! is still alive.** Every plugin, every encoder instance and every
//! decoder instance holds an `Arc` to the `Library`, so `dlclose` happens
//! when the last of them drops and not before. A dangling function pointer
//! into an unmapped page is the one failure mode here that would be
//! impossible to debug, and it is structurally excluded rather than
//! avoided by care.
//!
//! Plugins are opened `RTLD_NOW | RTLD_LOCAL`: every symbol resolved
//! before the call returns, so a plugin with a missing dependency fails at
//! load where it can be named, not mid-frame; and its symbols kept out of
//! the global namespace, so two plugins cannot collide with each other or
//! shadow the host.

use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use crate::error::CodecError;

/// An open dynamic library. Closes on drop.
#[derive(Debug)]
pub(crate) struct Library {
    handle: NonNull<std::ffi::c_void>,
    path: PathBuf,
}

// SAFETY: a `dlopen` handle is just a token for the loader; `dlsym` and
// `dlclose` are thread-safe on every platform this project targets, and
// nothing here mutates through the handle.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    /// Open `path`, resolving every symbol now.
    pub(crate) fn open(path: &Path) -> Result<Self, CodecError> {
        let c_path =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| CodecError::Open {
                path: path.to_path_buf(),
                reason: "the path contains a NUL byte".to_string(),
            })?;
        // SAFETY: a valid NUL-terminated path; the flags are the documented
        // constants. Returns null on failure, which is checked.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        match NonNull::new(handle) {
            Some(handle) => Ok(Self {
                handle,
                path: path.to_path_buf(),
            }),
            None => Err(CodecError::Open {
                path: path.to_path_buf(),
                reason: last_dl_error(),
            }),
        }
    }

    /// Look up one symbol, or `None` if the library does not export it.
    ///
    /// # Safety
    ///
    /// The caller must know the symbol's real type: nothing here checks
    /// that the pointer returned is a function of the shape it will be
    /// transmuted to. This is the reason `lunalux_codec_describe_v1` is
    /// the only symbol this host ever looks up — one signature to be right
    /// about, checked against a committed header by a real C compiler.
    pub(crate) unsafe fn symbol(&self, name: &[u8]) -> Option<NonNull<std::ffi::c_void>> {
        debug_assert_eq!(name.last(), Some(&0), "symbol names are NUL-terminated");
        let name = CStr::from_bytes_with_nul(name).ok()?;
        // SAFETY: a live handle and a NUL-terminated name.
        let symbol = unsafe { libc::dlsym(self.handle.as_ptr(), name.as_ptr()) };
        NonNull::new(symbol)
    }

    /// Where this library was loaded from.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: opened by `dlopen` above and closed exactly once. Every
        // instance created through this library holds an `Arc` to it, so
        // by construction nothing from it is alive at this point. Under
        // the GPU lock: unloading a plugin runs its destructors, which may
        // unload a GPU driver another thread is starting up in (LX-12).
        let _gpu = crate::gpu_start_up();
        unsafe { libc::dlclose(self.handle.as_ptr()) };
    }
}

/// `dlerror()` as an owned string, or a stand-in when it says nothing.
fn last_dl_error() -> String {
    // SAFETY: `dlerror` returns a pointer to a static buffer or null.
    let raw = unsafe { libc::dlerror() };
    if raw.is_null() {
        return "the loader gave no reason".to_string();
    }
    // SAFETY: non-null, NUL-terminated, and read before any other call on
    // this thread could overwrite the loader's buffer.
    unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_something_that_is_not_a_library_fails_with_the_loaders_reason() {
        let path = std::env::temp_dir().join("lunalux-not-a-dylib.txt");
        std::fs::write(&path, b"this is not a mach-o").expect("writes");
        let err = Library::open(&path).unwrap_err();
        let CodecError::Open { reason, .. } = &err else {
            panic!("expected an open failure, got {err}");
        };
        assert!(!reason.is_empty(), "the loader's own words reach the error");
        assert!(err.to_string().contains("lunalux-not-a-dylib.txt"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn opening_a_path_that_is_not_there_names_the_path() {
        let err = Library::open(Path::new("/nonexistent/codec.dylib")).unwrap_err();
        assert!(
            err.to_string().contains("/nonexistent/codec.dylib"),
            "{err}"
        );
    }
}
