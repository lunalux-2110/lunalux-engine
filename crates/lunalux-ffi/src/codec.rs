//! Finding a codec (OBS-10): the one question both compressed halves of
//! this ABI ask before they can open anything.
//!
//! The engine ships no codec (ADR 0015); a host names one, and the plugin
//! is loaded out of a directory at open time through
//! `lunalux-codec-host`'s real loader — `dlopen`, `describe`, validate —
//! exactly as the wall's `--codec` and the pattern tool's `--codec` do.
//! Nothing here is a second loader, and nothing is cached: a plugin
//! installed while the host is running is found by the next open, and a
//! `CodecPlugin` keeps its own library mapped for as long as any session
//! made from it lives, so there is no registry to keep alive beside it.
//!
//! Every refusal is a sentence that names the directory it looked in and
//! what *did* load there, because "no codec" is almost always "the plugin
//! is somewhere else" and the operator reading the sentence is the one who
//! can fix that.

use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};

use lunalux_codec_host::{CodecPlugin, CodecRegistry, LoadNote};

use crate::error::{clear_error, set_error, LL_ERR_CODEC, LL_ERR_CONFIG, LL_ERR_PANIC};
use crate::guard;
use crate::receiver::into_c_string;

/// What the plugin is wanted for — which decides both how it is looked up
/// and which capability it must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wanted {
    /// A sender: named by an operator, so a codec id (`pyrowave`) or a
    /// media subtype is accepted.
    Encode,
    /// A receiver: named by a stream description, so only the media
    /// subtype its `a=rtpmap` declares means anything.
    Decode,
}

/// Read an optional directory argument. Null or empty is the user's own
/// codec directory.
///
/// # Safety
///
/// `dir` must be null or a NUL-terminated C string.
pub(crate) unsafe fn directory(dir: *const c_char) -> Result<Option<PathBuf>, (i32, String)> {
    if dir.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller contract — NUL-terminated, borrowed for this call.
    let text = unsafe { CStr::from_ptr(dir) }.to_str().map_err(|_| {
        (
            LL_ERR_CONFIG,
            "the codec directory is not valid UTF-8".to_string(),
        )
    })?;
    let text = text.trim();
    Ok((!text.is_empty()).then(|| PathBuf::from(text)))
}

/// The directory a load will read, spelled for a sentence.
fn where_(dir: Option<&Path>) -> String {
    match dir
        .map(Path::to_path_buf)
        .or_else(CodecRegistry::default_directory)
    {
        Some(path) => path.display().to_string(),
        None => "no codec directory (this user has no home directory)".to_string(),
    }
}

/// Load `dir` (or the default) and find the plugin `name` answers to.
pub(crate) fn resolve(
    name: &str,
    dir: Option<&Path>,
    wanted: Wanted,
) -> Result<CodecPlugin, (i32, String)> {
    let registry = CodecRegistry::load(dir).map_err(|e| (LL_ERR_CODEC, e.to_string()))?;
    let found = match wanted {
        Wanted::Encode => registry
            .find_by_id(name)
            .or_else(|| registry.find_by_subtype(name)),
        Wanted::Decode => registry.find_by_subtype(name),
    };
    let Some(plugin) = found else {
        return Err((
            LL_ERR_CODEC,
            format!(
                "no codec plugin for `{name}` in {}. {} A plugin is a {} file in that \
                 directory — lunalux-codec-pyrowave's README says where to get one.",
                where_(dir),
                loaded(&registry),
                lunalux_codec_host::PLUGIN_EXTENSION
            ),
        ));
    };
    let info = plugin.info();
    let able = match wanted {
        Wanted::Encode => info.can_encode(),
        Wanted::Decode => info.can_decode(),
    };
    if !able {
        return Err((
            LL_ERR_CODEC,
            format!(
                "the codec plugin for `{name}` ({info}) cannot {} — it was built for the \
                 other direction only",
                match wanted {
                    Wanted::Encode => "encode",
                    Wanted::Decode => "decode",
                }
            ),
        ));
    }
    Ok(plugin.clone())
}

/// What a load found, as the second half of a refusal.
fn loaded(registry: &CodecRegistry) -> String {
    let plugins: Vec<String> = registry
        .plugins()
        .iter()
        .map(|p| p.info().codec_id.clone())
        .collect();
    let skipped: Vec<String> = registry
        .notes()
        .iter()
        .filter_map(|note| match note {
            LoadNote::Skipped { path, reason } => {
                Some(format!("{} was not loaded: {reason}", path.display()))
            }
            LoadNote::Loaded { .. } => None,
        })
        .collect();
    let mut out = match plugins.len() {
        0 => "Nothing loaded there.".to_string(),
        _ => format!("Loaded there: {}.", plugins.join(", ")),
    };
    for line in skipped {
        out.push(' ');
        out.push_str(&line);
        out.push('.');
    }
    out
}

/// Every codec plugin in `codec_dir` (null or empty: the user's own codec
/// directory), one per line — what a settings panel fills a codec picker
/// from, and what a source says when it cannot decode a stream.
///
/// Each line is six tab-separated fields:
///
/// | # | field | example | meaning |
/// |---|-------|---------|---------|
/// | 1 | kind | `codec` | `codec` for a plugin that loaded, `skipped` for a file that did not |
/// | 2 | id | `pyrowave` | the codec id — the string a sender names it by |
/// | 3 | subtype | `pyrowave` | the SDP media subtype, without `video/` |
/// | 4 | encodes | `1` | `1` if it can encode (a sender can use it) |
/// | 5 | decodes | `1` | `1` if it can decode (a receiver can use it) |
/// | 6 | note | `PyroWave (pyrowave) 0.3.0 — video/pyrowave` | as a person reads it |
///
/// A `skipped` line has fields 2–5 empty and carries in field 6 the path
/// and why it did not load. **The empty string is a real answer** — no
/// plugins and nothing skipped — and is not an error; a directory that
/// does not exist is a `skipped` line saying so.
///
/// Returns a string to free with `lunalux_string_free`, or null if the
/// directory exists and could not be read (reason in
/// `lunalux_last_error()`).
///
/// # Safety
///
/// `codec_dir` must be null or a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_codec_list(codec_dir: *const c_char) -> *mut c_char {
    // SAFETY: the caller contract above.
    let dir = match unsafe { directory(codec_dir) } {
        Ok(dir) => dir,
        Err((code, message)) => {
            set_error(code, message);
            return std::ptr::null_mut();
        }
    };
    let listed = guard::catch(|| {
        CodecRegistry::load(dir.as_deref()).map(|registry| {
            let mut lines: Vec<String> = registry
                .plugins()
                .iter()
                .map(|plugin| {
                    let info = plugin.info();
                    format!(
                        "codec\t{}\t{}\t{}\t{}\t{}",
                        one_field(&info.codec_id),
                        one_field(&info.media_subtype),
                        u8::from(info.can_encode()),
                        u8::from(info.can_decode()),
                        one_field(&info.to_string()),
                    )
                })
                .collect();
            lines.extend(registry.notes().iter().filter_map(|note| match note {
                LoadNote::Skipped { path, reason } => Some(format!(
                    "skipped\t\t\t\t\t{}",
                    one_field(&format!("{}: {reason}", path.display()))
                )),
                LoadNote::Loaded { .. } => None,
            }));
            lines.join("\n")
        })
    });
    match listed {
        Ok(Ok(text)) => {
            clear_error();
            into_c_string(text)
        }
        Ok(Err(error)) => {
            set_error(LL_ERR_CODEC, error.to_string());
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// A plugin's strings come from outside this library, and a tab or a
/// newline in one would shift every field after it.
fn one_field(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}
