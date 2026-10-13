//! The node half of the C ABI: put this app's sources on the machine's
//! NMOS node, and hear what a controller asks of them.
//!
//! The receiver half of this crate is about *pixels* and is entirely
//! local. This half is about **being findable**: an application registers
//! what it has under a stable key, this machine's node advertises it, a
//! controller anywhere on the plant sees it and can route a stream to it,
//! and the activation comes back here. ADR 0022 and
//! `research/nmos-shared-node.md` are the design; `lunalux-node-service` is
//! the implementation, and this is the door C reaches it through.
//!
//! # The three rules a consumer must know
//!
//! 1. **Nothing here blocks.** Every call writes down what the app wants
//!    and returns; two background threads talk to the service. With no
//!    service running there is no NMOS presence and *no error* — the app
//!    keeps working from its own manual configuration, which is permanent
//!    and first-class in this project (N-01 §6).
//! 2. **The key is identity; the label is not.** The same `key` is the same
//!    NMOS resource with the same UUID across renames, restarts and
//!    crashes. For OBS that key is `obs_source_get_uuid`, which is stable
//!    across both and saved in the scene collection.
//! 3. **A change is a desired state, not an event.** Act on it by
//!    reconciling — show this, stop showing that — and a message lost to a
//!    dropped connection cannot leave the app doing the wrong thing. Every
//!    [`LL_OK`] from [`lunalux_node_take_change`] owes exactly one
//!    [`lunalux_node_change_release`], the same contract a video frame has.
//!
//! ```c
//! LlNode *node = lunalux_node_attach("lunalux-obs", instance_id, 0);
//!
//! /* On create, and again on every rename: same key, new label. */
//! lunalux_node_register_receiver(node, obs_source_get_uuid(source),
//!                                obs_source_get_name(source),
//!                                "A LunaLux source in OBS", "en7");
//!
//! for (;;) {                                  /* the host's tick */
//!         LlNodeChange change;
//!         if (lunalux_node_take_change(node, key, &change) == LL_OK) {
//!                 if (change.receiving && change.sdp)
//!                         open_this_stream(change.sdp);
//!                 lunalux_node_change_release(&change);
//!         }
//! }
//!
//! /* Every tick, while it shows something (N-13); NULL when it shows nothing. */
//! lunalux_node_receiver_report(node, key, receiver);
//! /* An audio receiver's own key reports the same way (N-14). */
//! lunalux_node_receiver_report_audio(node, audio_key, audio_receiver);
//!
//! lunalux_node_remove(node, key);   /* the operator deleted it: route forgotten */
//! lunalux_node_leave(node, key);    /* put away, to come back: route kept */
//! lunalux_node_detach(node);        /* on unload: everything left, routes kept */
//! ```

use std::ffi::{c_char, c_void, CStr, CString};

use lunalux_node_service::{Build, Client};

use crate::engine::{into_token, null_arg};
use crate::error::{clear_error, set_error, LL_AGAIN, LL_ERR_PANIC, LL_OK};
use crate::guard;

/// An opaque attachment handle, as C sees it.
///
/// Not `repr(C)`, for the same reason `LlEngine` is not: C holds the
/// pointer and hands it back.
pub struct LlNode {
    client: Client,
}

/// What a controller has asked of one of this app's receivers.
///
/// A **desired state**: what this resource should be doing now, not a log
/// of what changed. Its strings are owned by [`token`](Self::token) and are
/// valid until [`lunalux_node_change_release`].
#[repr(C)]
#[derive(Debug)]
pub struct LlNodeChange {
    /// The key this app registered the resource under. Never null on an
    /// [`LL_OK`] return.
    pub key: *const c_char,
    /// The label the node is advertising it by — this app's own name for
    /// it, as it last registered it.
    pub label: *const c_char,
    /// Non-zero if a controller has switched this **receiver** on. Read
    /// it for a change from [`lunalux_node_take_change`]; it is always
    /// zero on a sender's change, which says the same thing in
    /// [`transmitting`](Self::transmitting).
    pub receiving: i32,
    /// Non-zero if a controller has switched this **sender** on — the one
    /// field of a change from [`lunalux_node_take_sender_change`] that an
    /// app has to act on. Always zero on a receiver's change.
    ///
    /// One struct for both kinds because a change is the same thing either
    /// way — what a controller now wants of one resource — and two nearly
    /// identical structs with two nearly identical release calls would be
    /// two chances to release the wrong one.
    pub transmitting: i32,
    /// The stream to show, when a controller sent one. **Null is not a
    /// failure**: it means transport parameters were staged with no stream
    /// description, which is enough to join a group and not enough to
    /// decode a picture. An app that cannot show it says so with
    /// [`lunalux_node_receiver_closed`].
    pub sdp: *const c_char,
    /// The group this receiver has settled on, or null — for a sentence to
    /// a person, not for joining: the SDP is what a receiver is opened
    /// from.
    pub group: *const c_char,
    /// The port that goes with `group`; zero when there is none.
    pub port: u16,
    /// Opaque; hand it back to [`lunalux_node_change_release`] exactly
    /// once.
    pub token: *mut c_void,
}

impl LlNodeChange {
    /// The all-null value, so a caller that ignores the return code cannot
    /// read a stale pointer.
    fn empty() -> Self {
        Self {
            key: std::ptr::null(),
            label: std::ptr::null(),
            receiving: 0,
            transmitting: 0,
            sdp: std::ptr::null(),
            group: std::ptr::null(),
            port: 0,
            token: std::ptr::null_mut(),
        }
    }
}

/// The strings behind one [`LlNodeChange`], kept alive for exactly as long
/// as C holds the change.
struct ChangeStrings {
    key: CString,
    label: CString,
    sdp: Option<CString>,
    group: Option<CString>,
}

/// Attach this application to the machine's NMOS node service.
///
/// `app` names the application and is part of resource identity — the
/// service derives the namespace this app's keys live in from it, so
/// changing it between releases renames every resource. `instance` tells
/// two runs apart; a process id will do. `port` is the loopback port the
/// service is on, or **0 to read this machine's settings**, which is what
/// every real consumer passes.
///
/// The app tells the service which build it is as this library's own
/// (`lunalux_version()`); a host with a build of its own says so with
/// [`lunalux_node_attach_as`] instead (N-18).
///
/// Returns null only if the attachment could not be started at all (a
/// panic, or a string that is not UTF-8). **It does not return null because
/// nothing is listening**: with no service on this machine the app simply
/// has no NMOS presence, which [`lunalux_node_presence`] says in a sentence
/// and which is not an error.
///
/// # Safety
///
/// `app` and `instance` must be null or NUL-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_attach(
    app: *const c_char,
    instance: *const c_char,
    port: u16,
) -> *mut LlNode {
    // SAFETY: the caller contract, passed on unchanged; a null version is
    // the library's own.
    unsafe { lunalux_node_attach_as(app, instance, std::ptr::null(), port) }
}

/// [`lunalux_node_attach`], saying which build this app is (N-18) — the
/// OBS plugin's own `git describe` — so the engine's Machines page can
/// show it. `version` null or empty is this library's build, which is what
/// [`lunalux_node_attach`] sends.
///
/// The library's build is told as well, whatever `version` says: it is
/// what the engine compares with its own to call an app stale, since an
/// app's own build (from its own repository) never matches the engine's.
///
/// # Safety
///
/// `app`, `instance` and `version` must be null or NUL-terminated C
/// strings.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_attach_as(
    app: *const c_char,
    instance: *const c_char,
    version: *const c_char,
    port: u16,
) -> *mut LlNode {
    // SAFETY: the caller contract — all three are null or NUL-terminated,
    // and the borrows end inside this call.
    let app = match unsafe { text_or(app, "lunalux-app") } {
        Ok(text) => text,
        Err(code) => {
            set_error(code, "the application name is not valid UTF-8");
            return std::ptr::null_mut();
        }
    };
    let instance = unsafe { text_or(instance, "-") }.unwrap_or_else(|_| "-".to_string());
    // A version that is not UTF-8 is not worth refusing an attachment
    // over: it reads as the library's, like null.
    let version = unsafe { text_or(version, "") }.unwrap_or_default();
    let mut build = Build::of_library(lunalux_log::BUILD);
    if !version.trim().is_empty() {
        build.version = Some(version.trim().to_string());
    }

    let made = guard::catch(|| {
        let port = if port == 0 { settings_port() } else { port };
        Box::into_raw(Box::new(LlNode {
            client: Client::attach_as(&app, &instance, build, port),
        }))
    });
    match made {
        Ok(handle) => {
            clear_error();
            handle
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Give the lease back and stop this app's threads.
///
/// The app's resources come off the node immediately rather than waiting
/// out a lease, **as leaving** (ADR 0022 addendum §3): their identities
/// *and* whatever a controller had them doing are kept, so the same keys
/// next launch are the same NMOS resources, routed where they were. A
/// [`lunalux_node_remove`] not yet sent is sent first. Null is a no-op.
///
/// # Safety
///
/// `node` must be a pointer from [`lunalux_node_attach`] that has not
/// already been detached, and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_detach(node: *mut LlNode) {
    if node.is_null() {
        return;
    }
    // SAFETY: the caller contract above — this is the pointer
    // `lunalux_node_attach` boxed, handed back exactly once. Dropping the
    // `Client` detaches and joins its threads, which is what must happen
    // before a host unloads the module this code lives in.
    let owned = unsafe { Box::from_raw(node) };
    let _ = guard::catch(move || drop(owned));
    clear_error();
}

/// Register one of this app's receivers with the machine's node, or update
/// the one already under `key`.
///
/// Call it on create **and on every rename**: the same key keeps the
/// resource's identity and restamps its label, which is what makes a source
/// renamed in the host follow its own name onto the network.
///
/// `interface` names the interface the stream arrives on, or null for
/// wherever this machine's node is. An interface the node does not
/// advertise is not claimed — the resource registers without a binding, and
/// [`lunalux_node_presence`] carries the sentence saying why.
///
/// # Safety
///
/// `node` must be a live handle. `key` and `label` must be NUL-terminated C
/// strings; `description` and `interface` must be null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_register_receiver(
    node: *const LlNode,
    key: *const c_char,
    label: *const c_char,
    description: *const c_char,
    interface: *const c_char,
) -> i32 {
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    // SAFETY: the caller contract — a live handle and NUL-terminated (or
    // null) strings; every borrow ends before this returns.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };
    let label = unsafe { text_or(label, "") }.unwrap_or_default();
    let description = unsafe { text_or(description, "") }.unwrap_or_default();
    let interface = unsafe { text_or(interface, "") }.unwrap_or_default();

    let done = guard::catch(|| {
        client.register_receiver(
            &key,
            &label,
            &description,
            (!interface.is_empty()).then_some(interface.as_str()),
        );
    });
    finish(done)
}

/// [`lunalux_node_register_receiver`], saying what the receiver can be
/// given (OBS-10).
///
/// `media_types` is a comma-separated list of IANA media types —
/// `"video/raw,video/pyrowave"` — advertised as IS-04's `caps.media_types`,
/// which is what a controller routes by. List a codec's type only when this
/// receiver will really decode it: a claim nothing honours is a route that
/// shows nothing. Null or empty advertises `video/raw` alone, exactly as
/// [`lunalux_node_register_receiver`] does.
///
/// # Safety
///
/// As [`lunalux_node_register_receiver`]; `media_types` must be null or a
/// NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_register_receiver_accepting(
    node: *const LlNode,
    key: *const c_char,
    label: *const c_char,
    description: *const c_char,
    interface: *const c_char,
    media_types: *const c_char,
) -> i32 {
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    // SAFETY: the caller contract — a live handle and NUL-terminated (or
    // null) strings; every borrow ends before this returns.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };
    let label = unsafe { text_or(label, "") }.unwrap_or_default();
    let description = unsafe { text_or(description, "") }.unwrap_or_default();
    let interface = unsafe { text_or(interface, "") }.unwrap_or_default();
    let listed = match unsafe { text_or(media_types, "") } {
        Ok(listed) => listed,
        Err(code) => return set_error(code, "the media types are not valid UTF-8"),
    };

    let done = guard::catch(|| {
        let types: Vec<&str> = listed
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        client.register_receiver_accepting(
            &key,
            &label,
            &description,
            (!interface.is_empty()).then_some(interface.as_str()),
            &types,
        );
    });
    finish(done)
}

/// Register one of this app's senders with the machine's node, or update
/// the one already under `key`.
///
/// The sender half of [`lunalux_node_register_receiver`], with one field
/// it does not have and cannot do without: `sdp` is the transport file a
/// controller reads to route *from* this sender, and the node refuses a
/// sender that has none. It is the description of what this sender
/// **would** send — `lunalux_sender_describe` writes exactly that — which
/// is what lets an application be routable before it is transmitting.
///
/// `controllable` non-zero asks the node to accept IS-05 activations for
/// it, which is what makes a controller's "enable" start the transmission.
/// An app that registers one must act on every change
/// [`lunalux_node_take_sender_change`] hands it; an app that starts and
/// stops its own sender by hand should pass zero, because a control a
/// controller can press and watch do nothing is worse than an honest
/// refusal.
///
/// # Safety
///
/// `node` must be a live handle. `key` and `sdp` must be NUL-terminated C
/// strings; `label`, `description` and `interface` must be null or
/// NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_register_sender(
    node: *const LlNode,
    key: *const c_char,
    label: *const c_char,
    description: *const c_char,
    sdp: *const c_char,
    interface: *const c_char,
    controllable: i32,
) -> i32 {
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    if sdp.is_null() {
        return null_arg("sdp");
    }
    // SAFETY: the caller contract — a live handle and NUL-terminated (or
    // null) strings; every borrow ends before this returns.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };
    let sdp = match unsafe { text_or(sdp, "") } {
        Ok(sdp) if !sdp.is_empty() => sdp,
        Ok(_) => return null_arg("sdp"),
        Err(code) => return set_error(code, "the stream description is not valid UTF-8"),
    };
    let label = unsafe { text_or(label, "") }.unwrap_or_default();
    let description = unsafe { text_or(description, "") }.unwrap_or_default();
    let interface = unsafe { text_or(interface, "") }.unwrap_or_default();

    let done = guard::catch(|| {
        client.register_sender(
            &key,
            &label,
            &description,
            &sdp,
            (!interface.is_empty()).then_some(interface.as_str()),
            controllable != 0,
        );
    });
    finish(done)
}

/// Report whether a sender is really on the wire.
///
/// The sender-side twin of [`lunalux_node_receiver_closed`], and it carries
/// both answers: `on` non-zero for a sender that has started — including
/// one a person started in the app rather than from a controller — and zero
/// for one that stopped or would not start. Either way a controller reading
/// the node a moment later sees what is actually happening rather than what
/// an activation claimed.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_sender_transmitting(
    node: *const LlNode,
    key: *const c_char,
    on: i32,
) -> i32 {
    // SAFETY: the caller contract, checked and borrowed inside `with_key`.
    unsafe {
        with_key(node, key, |client, key| {
            client.sender_transmitting(key, on != 0)
        })
    }
}

/// Stop advertising the resource registered under `key`, because it is
/// **gone** — the operator deleted it, or set it by hand.
///
/// What a controller had it doing is forgotten: the same key registered
/// again comes back unrouted. The node keeps its identity, so it comes back
/// as the same resource with the UUID a controller already has. For a
/// resource the app is only putting away, use [`lunalux_node_leave`].
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_remove(node: *const LlNode, key: *const c_char) -> i32 {
    // SAFETY: the caller contract, checked and borrowed as above.
    unsafe { with_key(node, key, |client, key| client.remove(key)) }
}

/// Stop advertising the resource registered under `key` **for now** — the
/// app is putting it away and expects to bring it back (OBS closing a scene
/// collection it may open again).
///
/// It comes off the node like [`lunalux_node_remove`], but what a controller
/// had it doing is kept: the same key registered again — by this process or
/// the app's next launch — is routed where it was (ADR 0022 addendum §3).
/// [`lunalux_node_detach`] treats everything still registered this way, so
/// an app that is quitting need not call this for each resource.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_leave(node: *const LlNode, key: *const c_char) -> i32 {
    // SAFETY: the caller contract, checked and borrowed as above.
    unsafe { with_key(node, key, |client, key| client.leave(key)) }
}

/// Report that a receiver is not receiving after all — the app could not
/// show what it was patched to.
///
/// The node puts the receiver back to inactive, so a controller reading it
/// a moment later sees the truth rather than an activation that claimed to
/// have worked.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_receiver_closed(
    node: *const LlNode,
    key: *const c_char,
) -> i32 {
    // SAFETY: the caller contract, checked and borrowed as above.
    unsafe { with_key(node, key, |client, key| client.receiver_closed(key)) }
}

/// Say what the receiver registered under `key` is getting (N-13): the
/// counters of `receiver`, the session showing it — or, with `receiver`
/// null, that it is receiving nothing at all.
///
/// Call it on every tick; it only reads the session's counters and writes
/// them down. Once a second the client reports every receiver together,
/// and a controller then judges **no signal** from what arrived rather than
/// from the sender's word — a source patched to a live sender that gets
/// nothing (a network fault) reads no signal instead of "receiving".
/// Never blocks; a Bench too old to take reports ignores them.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string;
/// `receiver` must be null or a live receiver handle, borrowed only for
/// this call.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_receiver_report(
    node: *const LlNode,
    key: *const c_char,
    receiver: *const crate::receiver::LlReceiver,
) -> i32 {
    // SAFETY: the caller contract — a live handle and a NUL-terminated
    // string, checked for null inside `with_key`; `receiver` null or live,
    // and only read for the length of this call.
    unsafe {
        with_key(node, key, |client, key| {
            let counters = receiver.as_ref().map(|receiver| receiver.counters());
            client.receiver_counters(key, counters);
        })
    }
}

/// Report what one of this app's *audio* receivers is getting (N-14): the
/// audio twin of [`lunalux_node_receiver_report`], for a receiver key such
/// as OBS's `<uuid>-audio` (N-10). Call it on every tick, with `receiver`
/// null the moment it shows nothing at all.
///
/// There is no video-style frame on this path, so "last frame" becomes
/// "last packet": [`crate::audio_receiver::LlAudioReceiver::counters`]
/// carries packets delivered where a video receiver would carry frames,
/// and the same 2 s no-signal rule applies unchanged.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string;
/// `receiver` must be null or a live audio receiver handle, borrowed only
/// for this call.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_receiver_report_audio(
    node: *const LlNode,
    key: *const c_char,
    receiver: *const crate::audio_receiver::LlAudioReceiver,
) -> i32 {
    // SAFETY: the caller contract — a live handle and a NUL-terminated
    // string, checked for null inside `with_key`; `receiver` null or live,
    // and only read for the length of this call.
    unsafe {
        with_key(node, key, |client, key| {
            let counters = receiver.as_ref().map(|receiver| receiver.counters());
            client.receiver_counters(key, counters);
        })
    }
}

/// Take what a controller is now asking of the resource under `key`.
///
/// [`LL_OK`] fills `out` and owes exactly one
/// [`lunalux_node_change_release`]. [`LL_AGAIN`] means nothing has been
/// asked since the last call and is the ordinary case on almost every tick
/// — not an error. Never blocks, so a host's video thread may call it every
/// frame.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string;
/// `out` must point to writable storage for one [`LlNodeChange`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_take_change(
    node: *const LlNode,
    key: *const c_char,
    out: *mut LlNodeChange,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // Cleared first, so a caller that ignores the return code cannot read a
    // pointer left by an earlier call.
    // SAFETY: checked non-null immediately above.
    unsafe { *out = LlNodeChange::empty() };
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    // SAFETY: the caller contract — a live handle and a NUL-terminated
    // string, borrowed only for this call.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };

    let taken = guard::catch(|| client.take_change(&key));
    let change = match taken {
        Ok(Some(change)) => change,
        Ok(None) => {
            clear_error();
            return LL_AGAIN;
        }
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };

    // A NUL inside a label or an SDP would truncate rather than fail: the
    // text came off a controller's wire, and half a label beats no
    // activation.
    let strings = ChangeStrings {
        key: c_string(&key),
        label: c_string(&change.label),
        sdp: change.sdp.as_deref().map(c_string),
        group: change
            .destination
            .as_ref()
            .map(|(group, _)| c_string(group)),
    };
    let filled = LlNodeChange {
        key: strings.key.as_ptr(),
        label: strings.label.as_ptr(),
        receiving: i32::from(change.receiving),
        transmitting: 0,
        sdp: strings
            .sdp
            .as_ref()
            .map_or(std::ptr::null(), |sdp| sdp.as_ptr()),
        group: strings
            .group
            .as_ref()
            .map_or(std::ptr::null(), |group| group.as_ptr()),
        port: change.destination.map_or(0, |(_, port)| port),
        token: into_token(strings),
    };
    clear_error();
    // SAFETY: `out` was checked non-null at the top of this function.
    unsafe { *out = filled };
    LL_OK
}

/// Take what a controller is now asking of the **sender** under `key`.
///
/// The sender half of [`lunalux_node_take_change`], with the same
/// contract: [`LL_OK`] fills `out` and owes exactly one
/// [`lunalux_node_change_release`], [`LL_AGAIN`] means nothing has been
/// asked since the last call, and it never blocks.
///
/// Read [`LlNodeChange::transmitting`], not `receiving`: a sender's change
/// says whether it should be on the wire. `sdp` is always null — a sender
/// is described by the transport file the app registered it with, not by
/// one a controller sends — and `group`/`port` are that same description's
/// destination, for a sentence to a person.
///
/// # Safety
///
/// `node` must be a live handle; `key` must be a NUL-terminated C string;
/// `out` must point to writable storage for one [`LlNodeChange`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_take_sender_change(
    node: *const LlNode,
    key: *const c_char,
    out: *mut LlNodeChange,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // Cleared first, so a caller that ignores the return code cannot read a
    // pointer left by an earlier call.
    // SAFETY: checked non-null immediately above.
    unsafe { *out = LlNodeChange::empty() };
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    // SAFETY: the caller contract — a live handle and a NUL-terminated
    // string, borrowed only for this call.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };

    let taken = guard::catch(|| client.take_sender_change(&key));
    let change = match taken {
        Ok(Some(change)) => change,
        Ok(None) => {
            clear_error();
            return LL_AGAIN;
        }
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };

    let strings = ChangeStrings {
        key: c_string(&key),
        label: c_string(&change.label),
        sdp: None,
        group: change
            .destination
            .as_ref()
            .map(|(group, _)| c_string(group)),
    };
    let filled = LlNodeChange {
        key: strings.key.as_ptr(),
        label: strings.label.as_ptr(),
        receiving: 0,
        transmitting: i32::from(change.transmitting),
        sdp: std::ptr::null(),
        group: strings
            .group
            .as_ref()
            .map_or(std::ptr::null(), |group| group.as_ptr()),
        port: change.destination.map_or(0, |(_, port)| port),
        token: into_token(strings),
    };
    clear_error();
    // SAFETY: `out` was checked non-null at the top of this function.
    unsafe { *out = filled };
    LL_OK
}

/// Release a change's strings.
///
/// Idempotent against a zeroed change (a null token is a no-op), so the
/// natural C shape — release on every path out of a tick — is safe even
/// when the tick took nothing.
///
/// # Safety
///
/// `change` must be null, or point to an [`LlNodeChange`] filled by
/// [`lunalux_node_take_change`] and not already released. None of its
/// strings may be read afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_change_release(change: *mut LlNodeChange) {
    if change.is_null() {
        return;
    }
    // SAFETY: checked non-null; the caller guarantees this is a change this
    // library filled.
    let token = unsafe { (*change).token };
    if token.is_null() {
        return;
    }
    // Cleared before the drop, so a double release is a no-op rather than a
    // double free: the second call sees a null token and returns.
    // SAFETY: as above.
    unsafe { *change = LlNodeChange::empty() };
    let _ = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_node_take_change`, handed back exactly once — the clear
        // above makes "exactly once" true even if C calls twice.
        drop(unsafe { Box::from_raw(token.cast::<ChangeStrings>()) });
    });
}

/// Whether this app has an NMOS presence on this machine, and the sentence
/// to show a person about it.
///
/// Returns an owned string to free with `lunalux_string_free`, never null
/// except after a panic, and writes non-zero to `attached` (when it is not
/// null) if this app is registered with a node right now. The sentence is
/// short lines of plain language, ready to put in a properties panel: what
/// is true, what still works, and what to do about it.
///
/// # Safety
///
/// `node` must be a live handle. `attached` must be null or point to
/// writable storage for one `int32_t`.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_presence(
    node: *const LlNode,
    attached: *mut i32,
) -> *mut c_char {
    if !attached.is_null() {
        // SAFETY: checked non-null; the caller guarantees it is writable.
        unsafe { *attached = 0 };
    }
    if node.is_null() {
        null_arg("node");
        return std::ptr::null_mut();
    }
    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let client = unsafe { &(*node).client };
    match guard::catch(|| client.presence()) {
        Ok(presence) => {
            if !attached.is_null() {
                // SAFETY: checked non-null above.
                unsafe { *attached = i32::from(presence.attached) };
            }
            clear_error();
            c_string(&presence.note).into_raw()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Which build hosts this machine's node — LunaLux Bench today — as its
/// attach reply said it (OBS-12), and which loopback port it is on.
///
/// Returns an owned string to free with `lunalux_string_free`, or null
/// when that is not known: this app is not attached right now, or the
/// host is older than the `version` line and did not say. Null is not an
/// error — [`lunalux_node_presence`]'s `attached` tells the two apart.
/// Writes the port this app dials to `port` (when it is not null) either
/// way, so a host can say where it looked.
///
/// # Safety
///
/// `node` must be a live handle. `port` must be null or point to writable
/// storage for one `uint16_t`.
#[no_mangle]
pub unsafe extern "C" fn lunalux_node_host_version(
    node: *const LlNode,
    port: *mut u16,
) -> *mut c_char {
    if node.is_null() {
        null_arg("node");
        return std::ptr::null_mut();
    }
    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let client = unsafe { &(*node).client };
    match guard::catch(|| (client.port(), client.presence().host_version)) {
        Ok((dialled, version)) => {
            if !port.is_null() {
                // SAFETY: checked non-null; the caller guarantees it is
                // writable.
                unsafe { *port = dialled };
            }
            clear_error();
            version.map_or(std::ptr::null_mut(), |v| c_string(&v).into_raw())
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

// ------------------------------------------------------------------ helpers

/// The loopback port this machine's node service is on, from the settings
/// both processes share.
///
/// Read rather than compiled in because it is an operator's choice
/// (`interfaces/configuration.md`), and read *here* rather than asked of
/// the consumer because a plugin has no business knowing which port a tool
/// on this machine serves. When the day comes that a daemon hosts the
/// service instead of Bench, this is the line that changes and the C
/// surface does not.
pub(crate) fn settings_port() -> u16 {
    let config = lunalux_config::Config::open(None)
        .map(|loaded| loaded.config)
        .unwrap_or_default();
    config.bench_port(None)
}

/// Runs `what` with a checked key, for the two entry points that take
/// nothing else.
///
/// # Safety
///
/// As the callers': `node` a live handle, `key` null or NUL-terminated.
unsafe fn with_key(
    node: *const LlNode,
    key: *const c_char,
    what: impl FnOnce(&Client, &str),
) -> i32 {
    if node.is_null() {
        return null_arg("node");
    }
    if key.is_null() {
        return null_arg("key");
    }
    // SAFETY: the caller contract, checked immediately above.
    let client = unsafe { &(*node).client };
    let key = match unsafe { text_or(key, "") } {
        Ok(key) if !key.is_empty() => key,
        Ok(_) => return null_arg("key"),
        Err(code) => return set_error(code, "the resource key is not valid UTF-8"),
    };
    finish(guard::catch(|| what(client, &key)))
}

/// `LL_OK`, or the panic that stopped it.
fn finish(done: Result<(), String>) -> i32 {
    match done {
        Ok(()) => {
            clear_error();
            LL_OK
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// A borrowed C string as Rust text, with a stand-in for null.
///
/// # Safety
///
/// `text` must be null or a NUL-terminated C string that outlives the call.
unsafe fn text_or(text: *const c_char, absent: &str) -> Result<String, i32> {
    if text.is_null() {
        return Ok(absent.to_string());
    }
    // SAFETY: the caller contract above.
    match unsafe { CStr::from_ptr(text) }.to_str() {
        Ok(text) => Ok(text.to_string()),
        Err(_) => Err(crate::error::LL_ERR_CONFIG),
    }
}

/// Rust text as a C string, keeping everything up to any interior NUL
/// rather than losing the whole string over one.
fn c_string(text: &str) -> CString {
    let kept = match text.find('\0') {
        Some(nul) => &text[..nul],
        None => text,
    };
    CString::new(kept).unwrap_or_default()
}
