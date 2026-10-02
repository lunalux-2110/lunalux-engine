//! A host's run log (TOOL-08): the file the CLI tools' `--log` writes,
//! opened by a C host for its own process.
//!
//! Bench's Timing page draws where each frame's time goes from `stages`
//! records in run logs. The wall writes them; the OBS plugin could only
//! give a budget at the end of a run, because nothing on this side of the
//! boundary opened a log. These four entry points are that door, and no
//! wider:
//!
//! ```c
//! if (lunalux_log_wanted()) {                  /* the machine's setting */
//!         char path[1024];
//!         if (lunalux_log_open("obs", path, sizeof(path)) == LL_OK)
//!                 blog(LOG_INFO, "logging this run to %s", path);
//! }
//!
//! const char *names[] = {"canvas", "output", "handover", "queue", "slot"};
//! const double ms[] = {0.4, 27.1, 0.7, 0.3, 15.2};
//! lunalux_log_stages("LunaLux Output", 16.667, names, ms, 5);  /* once a second */
//!
//! lunalux_log_close();                         /* at unload */
//! ```
//!
//! **Off unless the host asks**, and off is free: with no log open,
//! `lunalux_log_stages` is one relaxed load and returns. The stage names
//! are the one vocabulary [`lunalux_log::stages`] documents.
//!
//! One log per process, like every tool's: opening again closes the file
//! being written and starts a new one.

use std::ffi::{c_char, CStr};

use crate::error::{clear_error, set_error, LL_ERR_CONFIG, LL_ERR_NULL_ARG, LL_ERR_OPEN, LL_OK};
use crate::guard;

/// The most stages one record may carry. The vocabulary has eleven; this
/// bounds what a confused caller can make the library copy.
const MAX_STAGES: usize = 32;

/// Whether this machine's settings ask for run logs (`bench.logging`, the
/// switch in LunaLux Settings): 1 if they do, 0 if they do not or cannot be
/// read.
///
/// The settings file is read on every call, so a host that asks every few
/// seconds follows an operator's switch without a restart. Read it off any
/// media thread: it is a small file, but it is a file.
#[no_mangle]
pub extern "C" fn lunalux_log_wanted() -> i32 {
    let wanted = guard::catch(|| {
        lunalux_config::Config::open(None)
            .map(|loaded| loaded.config.bench_logging(None))
            .unwrap_or(false)
    });
    clear_error();
    i32::from(wanted.unwrap_or(false))
}

/// Open a run log for this process and turn logging on.
///
/// The file is `<results>/logs/<tool>/<tool>-<stamp>.jsonl`, where
/// `<results>` is the results location this machine's settings name —
/// the folder Bench's Timing page lists — with the header every tool's
/// log opens with (build, machine, interfaces). The last five of a tool's
/// files are kept. `tool` is the host's name for itself, and the file's
/// folder and prefix: lowercase letters, digits and `-`, at most 32.
///
/// Writes the file's path to `path_out`, NUL-terminated, when it is not
/// null; a buffer too short gets as much of the path as fits. Returns
/// [`LL_OK`]; [`LL_ERR_NULL_ARG`] for a null `tool`; [`LL_ERR_CONFIG`] for a
/// tool name that cannot be a folder; [`LL_ERR_OPEN`] when the file could
/// not be created, with the reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `tool` must be null or a NUL-terminated C string. `path_out` must be
/// null or point to `path_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn lunalux_log_open(
    tool: *const c_char,
    path_out: *mut c_char,
    path_len: usize,
) -> i32 {
    if tool.is_null() {
        return set_error(LL_ERR_NULL_ARG, "tool must not be null");
    }
    // SAFETY: checked non-null; the caller guarantees NUL termination.
    let tool = match unsafe { CStr::from_ptr(tool) }.to_str() {
        Ok(tool) if is_tool_name(tool) => tool.to_string(),
        _ => {
            return set_error(
                LL_ERR_CONFIG,
                "a log's tool name is lowercase letters, digits and -, at most 32",
            )
        }
    };
    let opened = guard::catch(move || {
        let loaded = lunalux_config::Config::open(None).ok();
        let config = loaded
            .as_ref()
            .map(|loaded| loaded.config.clone())
            .unwrap_or_default();
        let results = config.results_dir(None);
        let options =
            lunalux_log::LogOptions::new(lunalux_log::log_dir(&results), tool, lunalux_log::BUILD)
                .setting("results", results.display().to_string())
                .maybe_setting(
                    "settings_file",
                    loaded.map(|loaded| loaded.path.display().to_string()),
                )
                .setting("opened_by", "lunalux_log_open");
        lunalux_log::start(options).map_err(|e| e.to_string())
    });
    match opened {
        Ok(Ok(path)) => {
            if !path_out.is_null() && path_len > 0 {
                // SAFETY: the caller contract — `path_len` writable bytes.
                let out = unsafe { std::slice::from_raw_parts_mut(path_out.cast(), path_len) };
                write_c_text(&path.display().to_string(), out);
            }
            clear_error();
            LL_OK
        }
        Ok(Err(why)) => set_error(LL_ERR_OPEN, why),
        Err(message) => set_error(crate::error::LL_ERR_PANIC, message),
    }
}

/// Finish the run log and turn logging off. Waits briefly for the last
/// records to reach the disk, so the file is whole when the host exits.
/// A no-op when no log is open.
#[no_mangle]
pub extern "C" fn lunalux_log_close() {
    let _ = guard::catch(lunalux_log::stop);
    clear_error();
}

/// Write one `stages` record: where `subject`'s frames spent the last
/// window, `n` stages in the order a frame passes through them, each a mean
/// in milliseconds per frame.
///
/// `names[i]` is stage `i`'s name, from the vocabulary in
/// `lunalux_log::stages` (`receive`, `canvas`, `slot`, …), and `ms[i]` its
/// mean. A stage whose mean is not a finite number is left out, as a stage
/// nothing went through is. `frame_ms` is the stream's frame period, or 0
/// when unknown.
///
/// **With no log open this returns [`LL_OK`] at the cost of one relaxed
/// load**, before looking at its arguments: a host calls it once a second
/// whether or not anyone is logging. With a log open it returns
/// [`LL_ERR_NULL_ARG`] for a null pointer, or [`LL_ERR_CONFIG`] for more than
/// 32 stages or a name that is not a stage name (lowercase letters, digits
/// and `_`, starting with a letter, and none of the record's own fields).
/// Nothing is written then.
///
/// # Safety
///
/// With a log open: `subject` must be null or a NUL-terminated C string;
/// `names` and `ms` must be null or point to `n` entries each, every name
/// null or a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_log_stages(
    subject: *const c_char,
    frame_ms: f64,
    names: *const *const c_char,
    ms: *const f64,
    n: usize,
) -> i32 {
    if !lunalux_log::is_on() {
        return LL_OK;
    }
    if subject.is_null() {
        return set_error(LL_ERR_NULL_ARG, "subject must not be null");
    }
    if n > 0 && (names.is_null() || ms.is_null()) {
        return set_error(LL_ERR_NULL_ARG, "names and ms must not be null");
    }
    if n > MAX_STAGES {
        return set_error(
            LL_ERR_CONFIG,
            format!("a stages record holds at most {MAX_STAGES} stages, not {n}"),
        );
    }
    // SAFETY: checked non-null; the caller guarantees NUL termination.
    let Ok(subject) = unsafe { CStr::from_ptr(subject) }.to_str() else {
        return set_error(LL_ERR_CONFIG, "subject is not UTF-8");
    };
    let (names, ms) = if n == 0 {
        (&[][..], &[][..])
    } else {
        // SAFETY: both checked non-null, and the caller guarantees `n`
        // entries each.
        unsafe {
            (
                std::slice::from_raw_parts(names, n),
                std::slice::from_raw_parts(ms, n),
            )
        }
    };
    let mut stages = Vec::with_capacity(n);
    for (&name, &mean) in names.iter().zip(ms) {
        if name.is_null() {
            return set_error(LL_ERR_NULL_ARG, "a stage name must not be null");
        }
        // SAFETY: checked non-null; the caller guarantees NUL termination.
        let name = match unsafe { CStr::from_ptr(name) }.to_str() {
            Ok(name) if lunalux_log::is_stage_name(name) => name,
            other => {
                return set_error(
                    LL_ERR_CONFIG,
                    format!(
                        "{:?} is not a stage name: lowercase letters, digits and _, starting \
                         with a letter, and not one of the record's own fields",
                        other.unwrap_or("(not UTF-8)")
                    ),
                )
            }
        };
        if mean.is_finite() {
            stages.push((name, mean));
        }
    }
    let frame_ms = (frame_ms.is_finite() && frame_ms > 0.0).then_some(frame_ms);
    match guard::catch(|| lunalux_log::stages(subject, frame_ms, &stages)) {
        Ok(()) => {
            clear_error();
            LL_OK
        }
        Err(message) => set_error(crate::error::LL_ERR_PANIC, message),
    }
}

/// A tool name that is safe as a folder and a file prefix on every
/// platform.
fn is_tool_name(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= 32
        && tool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `text` into `out` as a NUL-terminated C string, cut at a character
/// boundary when it does not fit.
fn write_c_text(text: &str, out: &mut [u8]) {
    let Some(room) = out.len().checked_sub(1) else {
        return;
    };
    let mut end = text.len().min(room);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    out[..end].copy_from_slice(&text.as_bytes()[..end]);
    out[end] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_that_does_not_fit_is_cut_at_a_character_and_terminated() {
        let mut out = [0xffu8; 6];
        write_c_text("/tmp/é/log", &mut out);
        assert_eq!(&out, b"/tmp/\0");
        let mut out = [0xffu8; 8];
        write_c_text("/tmp/é/log", &mut out);
        assert_eq!(&out, "/tmp/é\0".as_bytes());
        let mut empty: [u8; 0] = [];
        write_c_text("x", &mut empty);
    }

    #[test]
    fn a_tool_name_is_a_folder_name_on_every_platform() {
        for good in ["obs", "lunalux-obs", "obs2"] {
            assert!(is_tool_name(good), "{good}");
        }
        for bad in [
            "",
            "OBS",
            "../obs",
            "o/bs",
            "o bs",
            "obs.log",
            &"x".repeat(33),
        ] {
            assert!(!is_tool_name(bad), "{bad:?}");
        }
    }
}
