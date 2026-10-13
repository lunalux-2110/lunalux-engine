//! A sender's group, suggested and checked by the machine (ADR 0037,
//! N-29) — for a host whose sender has a destination box of its own: the
//! OBS output.
//!
//! The owner, bench day 3: *"if I create an output in OBS the natural next
//! question for the operator is on what group am I sending."* The engine
//! answers it from the whole network — every LunaLux node's senders, every
//! other IS-04 device's (the converters), the groups the site reserved —
//! through the machine's node service on loopback
//! (`lunalux_node_service::groups`). The host asks; it never has to know
//! which port the engine is on, or what a network is.
//!
//! Neither call needs an attachment: a question about the network is not a
//! resource. Both block for at most a couple of seconds — call them from
//! the host's settings path, never its video thread.

use std::ffi::{c_char, CStr};
use std::net::SocketAddrV4;

use crate::error::{clear_error, set_error, LL_ERR_CONFIG, LL_ERR_NULL_ARG, LL_ERR_OPEN, LL_OK};
use crate::guard;

/// [`lunalux_group_check`]: somebody on the network already has the group,
/// the site reserved it, or the engine has not read the network yet (it
/// has only just started). The sentence says which, and names who. Not an error: two
/// senders on one group is legal and deliberate (ADR 0037) — the host asks
/// the operator whether they mean it.
pub const LL_GROUP_TAKEN: i32 = 2;

/// The first free group of the site's pool for a new sender called
/// `sender` — the label it registers under — as this machine's engine
/// offers it: `239.21.10.3:5004`, written into `out` as a NUL-terminated
/// string.
///
/// Returns [`LL_OK`]; or [`LL_ERR_OPEN`] when there is no answer to give —
/// LunaLux is not running on this machine, or the pool is used up — with
/// the sentence to show written into `out` and kept for
/// `lunalux_last_error()`.
///
/// # Safety
///
/// `sender` must be null (no name) or a NUL-terminated C string. `out`
/// must point to `out_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn lunalux_group_suggest(
    sender: *const c_char,
    out: *mut c_char,
    out_len: usize,
) -> i32 {
    if out.is_null() || out_len == 0 {
        return set_error(LL_ERR_NULL_ARG, "out must point to some bytes");
    }
    // SAFETY: the caller contract: null or NUL-terminated.
    let sender = unsafe { text(sender) };
    // SAFETY: the caller contract: `out_len` writable bytes at `out`.
    let out = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), out_len) };
    let asked = guard::catch(move || {
        lunalux_node_service::groups::suggest(crate::node::settings_port(), &sender, 1).and_then(
            |offered| {
                offered
                    .groups
                    .first()
                    .copied()
                    .ok_or_else(|| "The engine offered no group.".to_string())
            },
        )
    });
    match asked {
        Ok(Ok(group)) => {
            write_c_text(&group.to_string(), out);
            clear_error();
            LL_OK
        }
        Ok(Err(why)) => {
            write_c_text(&why, out);
            set_error(LL_ERR_OPEN, why)
        }
        Err(message) => set_error(crate::error::LL_ERR_PANIC, message),
    }
}

/// What the network says about `group` (`239.21.10.3:5004`) for the sender
/// called `sender`: a sender is never in its own way, and its own sound
/// beside it is the same source.
///
/// Returns [`LL_OK`] when the group is free, [`LL_GROUP_TAKEN`] when
/// somebody has it, the site reserved it or the network could not be read
/// yet, [`LL_ERR_CONFIG`] when `group`
/// is not a group and port, and [`LL_ERR_OPEN`] when it could not be
/// asked (LunaLux is not running here). Each writes one short sentence for
/// a person into `sentence` — `239.21.12.1 is in use by the-brain ·
/// Pattern 1.`
///
/// # Safety
///
/// `group` must be a NUL-terminated C string; `sender` null or one.
/// `sentence` must be null (no sentence wanted) or point to `sentence_len`
/// writable bytes.
#[no_mangle]
pub unsafe extern "C" fn lunalux_group_check(
    group: *const c_char,
    sender: *const c_char,
    sentence: *mut c_char,
    sentence_len: usize,
) -> i32 {
    if group.is_null() {
        return set_error(LL_ERR_NULL_ARG, "group must not be null");
    }
    // SAFETY: the caller contract for both strings.
    let (group, sender) = unsafe { (text(group), text(sender)) };
    let mut out: &mut [u8] = if sentence.is_null() {
        &mut []
    } else {
        // SAFETY: the caller contract: `sentence_len` writable bytes.
        unsafe { std::slice::from_raw_parts_mut(sentence.cast::<u8>(), sentence_len) }
    };
    let Ok(wanted) = group.trim().parse::<SocketAddrV4>() else {
        let why = format!("\"{group}\" is not a group and port, like 239.21.10.1:5004.");
        write_c_text(&why, &mut out);
        return set_error(LL_ERR_CONFIG, why);
    };
    let asked = guard::catch(move || {
        lunalux_node_service::groups::check(crate::node::settings_port(), wanted, &sender)
    });
    match asked {
        Ok(Ok(check)) => {
            write_c_text(&check.sentence(), &mut out);
            clear_error();
            if check.is_free() {
                LL_OK
            } else {
                LL_GROUP_TAKEN
            }
        }
        Ok(Err(why)) => {
            write_c_text(&why, &mut out);
            set_error(LL_ERR_OPEN, why)
        }
        Err(message) => set_error(crate::error::LL_ERR_PANIC, message),
    }
}

/// A C string as owned text; null, or not UTF-8, as empty.
///
/// # Safety
///
/// `text` must be null or NUL-terminated.
unsafe fn text(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: checked non-null; NUL termination is the caller's contract.
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .unwrap_or_default()
        .to_string()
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
