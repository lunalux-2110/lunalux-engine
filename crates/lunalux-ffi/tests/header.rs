//! Two things about this crate that are true by discipline, checked so they
//! stay true.
//!
//! Both are the kind of rule that holds perfectly for the first nineteen
//! functions. The O-01 recon said so about the panic guard in as many
//! words: *"this is mechanical but must be in the brief, because it is the
//! kind of thing that is easy to leave off the twentieth function."* A test
//! is cheaper than remembering.

use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under `src/`, as (path, text).
fn sources() -> Vec<(PathBuf, String)> {
    let dir = crate_dir().join("src");
    let mut found: Vec<(PathBuf, String)> = fs::read_dir(&dir)
        .expect("src/ is readable")
        .map(|entry| entry.expect("a readable directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .map(|path| {
            let text = fs::read_to_string(&path).expect("a readable source file");
            (path, text)
        })
        .collect();
    found.sort();
    assert!(!found.is_empty(), "no sources under {}", dir.display());
    found
}

/// The name in a `pub … extern "C" fn <name>(` line.
fn exported_name(line: &str) -> Option<&str> {
    let after = line.split("extern \"C\" fn ").nth(1)?;
    Some(after.split('(').next()?.trim())
}

/// Every `#[no_mangle]` entry point in this crate, with the file and the
/// line it starts on.
fn entry_points() -> Vec<(PathBuf, usize, String)> {
    let mut found = Vec::new();
    for (path, text) in sources() {
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if line.trim() != "#[no_mangle]" {
                continue;
            }
            let signature = lines
                .get(index + 1)
                .expect("`#[no_mangle]` is never the last line of a file");
            let name = exported_name(signature).unwrap_or_else(|| {
                panic!(
                    "{}:{}: `#[no_mangle]` on something that is not an `extern \"C\" fn`: {signature}",
                    path.display(),
                    index + 2
                )
            });
            found.push((path.clone(), index + 1, name.to_string()));
        }
    }
    assert!(
        found.len() >= 10,
        "suspiciously few entry points: {found:?}"
    );
    found
}

/// The checked-in header describes the exports.
///
/// `include/lunalux.h` is generated and committed so a C consumer needs no
/// Rust tooling to build against it — which means it can go stale, and a
/// stale header is a linker error at best and a layout mismatch at worst.
/// Regenerate with:
///
/// ```text
/// cbindgen --config cbindgen.toml --crate lunalux-ffi --output include/lunalux.h
/// ```
#[test]
fn the_checked_in_header_covers_every_export() {
    let header_path = crate_dir().join("include/lunalux.h");
    let header = fs::read_to_string(&header_path).expect("the header is checked in");

    let missing: Vec<String> = entry_points()
        .into_iter()
        .filter(|(_, _, name)| !header.contains(&format!("{name}(")))
        .map(|(path, line, name)| format!("{name} ({}:{line})", path.display()))
        .collect();
    assert!(
        missing.is_empty(),
        "{} is stale — these exports are not in it: {missing:?}\n\
         regenerate: cbindgen --config cbindgen.toml --crate lunalux-ffi --output include/lunalux.h",
        header_path.display()
    );

    // The return codes are `pub const` on the Rust side and `#define` on
    // the C side, and a consumer that branches on the wrong number branches
    // silently. Check the values, not just the names.
    for (name, value) in [
        ("LL_OK", lunalux_ffi::LL_OK),
        ("LL_AGAIN", lunalux_ffi::LL_AGAIN),
        ("LL_ERR_NULL_ARG", lunalux_ffi::LL_ERR_NULL_ARG),
        ("LL_ERR_SDP", lunalux_ffi::LL_ERR_SDP),
        ("LL_ERR_CONFIG", lunalux_ffi::LL_ERR_CONFIG),
        ("LL_ERR_OPEN", lunalux_ffi::LL_ERR_OPEN),
        ("LL_ERR_PANIC", lunalux_ffi::LL_ERR_PANIC),
    ] {
        let expected = format!("#define {name} {value}");
        assert!(
            header.contains(&expected),
            "{} does not define {name} as {value}",
            header_path.display()
        );
    }
}

/// No entry point may unwind into C.
///
/// Every `extern "C" fn` here either goes through [`crate::guard::catch`]
/// or does nothing that can panic — and "does nothing that can panic" is a
/// claim, so the exemptions are listed by name with the reason, and adding
/// one is a deliberate edit rather than an omission.
#[test]
fn every_entry_point_stops_a_panic() {
    /// Entry points that cannot panic, and why.
    const EXEMPT: &[(&str, &str)] = &[
        (
            "lunalux_last_error",
            "reads a thread-local CString's pointer; no allocation, no user input",
        ),
        (
            "lunalux_string_free",
            "a `CString::from_raw` and a drop — the drop is a deallocation, which aborts rather \
             than unwinds if it fails",
        ),
        (
            "lunalux_video_frame_release",
            "guards the drop itself; the pointer handling around it cannot panic",
        ),
        (
            "lunalux_receiver_free",
            "guards the session stop; the `Box::from_raw` around it cannot panic",
        ),
        (
            "lunalux_engine_free",
            "guards the shutdown; the `Box::from_raw` around it cannot panic",
        ),
        (
            "lunalux_receiver_info",
            "copies a `Copy` struct read off the config at open; no allocation and \
             nothing fallible between the null checks and the write",
        ),
        (
            "lunalux_node_remove",
            "its whole body is the `with_key` call that does the guarding — the guard is \
             one line deeper, not missing",
        ),
        (
            "lunalux_node_leave",
            "the same shape as `lunalux_node_remove`: its whole body is the `with_key` call \
             that does the guarding",
        ),
        (
            "lunalux_node_receiver_closed",
            "the same: `with_key` guards, and the entry point is the null checks around it",
        ),
        (
            "lunalux_node_receiver_report",
            "the same: `with_key` guards, and the receiver's counters are read inside \
             its closure",
        ),
        (
            "lunalux_node_receiver_report_audio",
            "the same: `with_key` guards, and the audio receiver's counters are read \
             inside its closure",
        ),
        (
            "lunalux_node_change_release",
            "guards the drop itself; the pointer handling around it cannot panic",
        ),
        (
            "lunalux_node_detach",
            "guards the drop — which is where the threads are joined — and the \
             `Box::from_raw` around it cannot panic",
        ),
        (
            "lunalux_node_sender_transmitting",
            "its whole body is the `with_key` call that does the guarding — the guard is \
             one line deeper, not missing",
        ),
        (
            "lunalux_node_attach",
            "its whole body is the `lunalux_node_attach_as` call that does the guarding \
             (N-18) — the guard is one line deeper, not missing",
        ),
        (
            "lunalux_audio_receiver_info",
            "copies a `Copy` struct read off the config at open; no allocation and \
             nothing fallible between the null checks and the write",
        ),
        (
            "lunalux_sender_info",
            "copies a `Copy` struct read off the config at open; no allocation and \
             nothing fallible between the null checks and the write",
        ),
        (
            "lunalux_sender_frame_release",
            "guards the drop itself; the pointer handling around it cannot panic",
        ),
        (
            "lunalux_sender_free",
            "guards the session stop; the `Box::from_raw` around it cannot panic",
        ),
    ];

    let mut unguarded = Vec::new();
    for (path, line, name) in entry_points() {
        if EXEMPT.iter().any(|(exempt, _)| *exempt == name) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("a readable source file");
        let body = body_of(&text, &name);
        if !body.contains("guard::catch") {
            unguarded.push(format!("{name} ({}:{line})", path.display()));
        }
    }
    assert!(
        unguarded.is_empty(),
        "these entry points can unwind into C — wrap them in `guard::catch` \
         (or add them to EXEMPT with a reason): {unguarded:?}"
    );
}

/// The text of a function body, from its signature to the next line that
/// starts at column zero with a closing brace.
///
/// Crude on purpose: this is a source-shape check, and a real parser would
/// be a dependency and a maintenance burden for a test that only has to
/// notice a missing call.
fn body_of(text: &str, name: &str) -> String {
    let needle = format!("extern \"C\" fn {name}(");
    let start = text
        .find(&needle)
        .unwrap_or_else(|| panic!("{name} is in this file"));
    let rest = &text[start..];
    match rest.find("\n}\n") {
        Some(end) => rest[..end].to_string(),
        None => rest.to_string(),
    }
}

/// Nothing in `src/` may be `#[no_mangle]` without also being in the
/// header's documented surface — a private export is still an export, and
/// a symbol a consumer can find but not read about is one it will use.
#[test]
fn the_surface_is_the_documented_one() {
    let expected = [
        "lunalux_engine_new",
        // OBS-05: an engine on this machine's PTP clock (ADR 0030 §7), so
        // a consumer can send traceable timestamps without running a
        // follower of its own.
        "lunalux_engine_new_on_host_clock",
        "lunalux_engine_free",
        "lunalux_string_free",
        "lunalux_last_error",
        "lunalux_receiver_open_sdp",
        "lunalux_receiver_info",
        "lunalux_receiver_try_recv_latest",
        "lunalux_video_frame_release",
        "lunalux_receiver_stats",
        "lunalux_receiver_receive_path",
        "lunalux_receiver_free",
        // N-02: the picker's list, which replaced the bare-names
        // `lunalux_interface_names` — a name on its own never told anyone
        // which network it was. Recorded in the brief's SESSION-NOTES.
        "lunalux_interface_list",
        // OBS-08: the interface a new receiver should join on, and whether
        // one is the default route's — so a fresh OBS source is a working
        // configuration, and says so when it is not. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_media_interface",
        "lunalux_interface_has_default_route",
        // N-03: the node half of the door (ADR 0022). Deliberate, and
        // recorded in the brief's SESSION-NOTES, exactly as the assertion
        // below asks.
        "lunalux_node_attach",
        "lunalux_node_detach",
        "lunalux_node_register_receiver",
        "lunalux_node_remove",
        "lunalux_node_receiver_closed",
        "lunalux_node_take_change",
        "lunalux_node_change_release",
        "lunalux_node_presence",
        // O-03: the sender half of the door, for the OBS *output*. The
        // same deliberate widening as N-03's, recorded in that brief's
        // SESSION-NOTES — a second consumer, not a speculative surface.
        "lunalux_sender_describe",
        "lunalux_sender_open",
        "lunalux_sender_info",
        "lunalux_sender_sdp",
        "lunalux_sender_acquire",
        "lunalux_sender_submit",
        "lunalux_sender_frame_release",
        "lunalux_sender_stats",
        "lunalux_sender_free",
        "lunalux_node_register_sender",
        "lunalux_node_sender_transmitting",
        "lunalux_node_take_sender_change",
        // O-04: the audio essence. One entry point, because a continuous
        // sample stream needs a buffer and not a token — the contract is
        // in `crate::audio`, not in the number of calls.
        "lunalux_sender_audio_push",
        // N-08: removed and leaving are two different things to say about
        // a resource (ADR 0022 addendum §3) — an OBS source deleted forgets
        // its route, one put away with its scene collection keeps it.
        // Recorded in the brief's SESSION-NOTES.
        "lunalux_node_leave",
        // OBS-09: the audio *receiver*, O-04's named follow-up, for the OBS
        // source. A pull API beside the video receiver's; the pairing is
        // fed the video frames by the host (`note_video`) so the video
        // receiver is untouched. Recorded in the brief's SESSION-NOTES.
        "lunalux_audio_receiver_open_sdp",
        "lunalux_audio_receiver_info",
        "lunalux_audio_receiver_note_video",
        "lunalux_audio_receiver_read",
        "lunalux_audio_receiver_stats",
        "lunalux_audio_receiver_sync_note",
        "lunalux_audio_receiver_free",
        // OBS-10: the compressed halves. The sender needs no new entry
        // point to *send* ST 2110-22 — a codec is a field on its config —
        // so these are the four things it could not say before: which
        // codecs this machine has, a receiver that opens a compressed
        // stream as well as a raw one, what a receiver is receiving, and
        // the encoder's cost for the last interval (to refuse a rate it
        // cannot sustain). Recorded in the brief's SESSION-NOTES.
        "lunalux_codec_list",
        "lunalux_receiver_open_sdp_with_codecs",
        "lunalux_receiver_essence",
        "lunalux_sender_take_interval",
        // …and a receiver's registration that says what it can decode, so
        // a controller does not route a PyroWave flow to a source with no
        // decoder (nor withhold one from a source that has one).
        "lunalux_node_register_receiver_accepting",
        // OBS-11: the planar door. A host whose pixels are planar already
        // writes them straight into the frame the codec reads — on a Mac,
        // its `IOSurface`s — instead of packing pgroups for the session to
        // unpack. A fill call rather than an acquire/submit pair, so the
        // surface's CPU lock never crosses this boundary. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_sender_fill_planar",
        // R-40: whether a session is on the socket fallback, and why — so
        // the OBS source's status line can say so in red. Structural
        // rather than a match on the receive path's sentence. Recorded in
        // the brief's SESSION-NOTES.
        "lunalux_receiver_capture_fallback",
        // OBS-12: which engine a host linked, and which build hosts the
        // node it attached to — so a panel can show both beside its own
        // version and an operator can see a stale build. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_version",
        "lunalux_node_host_version",
        // N-13: a source says what it is getting — its receiver's counters,
        // read on every tick and reported once a second — so a controller
        // judges no signal from the frames that arrived rather than from
        // the sender's word. A call that takes the receiver handle rather
        // than a stats struct, so `LlReceiverStats` keeps its layout.
        // Recorded in the brief's SESSION-NOTES.
        "lunalux_node_receiver_report",
        // N-14: an audio receiver's own entry point, for a key such as
        // OBS's `<uuid>-audio` — the same shape, over `LlAudioReceiver`
        // rather than `LlReceiver`, since the two are unrelated types.
        // Recorded in the brief's SESSION-NOTES.
        "lunalux_node_receiver_report_audio",
        // N-18: attach saying which build this app is — the OBS plugin's
        // own — so the engine's Machines page shows it. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_node_attach_as",
        // LAT-02: the engine's clock, read — so a host can put a frame's
        // `arrival_ns` on its own clock and say how long the frame took
        // to reach it. Recorded in the brief's SESSION-NOTES.
        "lunalux_engine_now_ns",
        // TOOL-08: a host's run log — opened, written with `stages`
        // records and closed — and whether the machine's settings ask for
        // one, so the OBS plugin follows `bench.logging`. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_log_open",
        "lunalux_log_close",
        "lunalux_log_stages",
        "lunalux_log_wanted",
        // N-29 (ADR 0037): the OBS output's destination box asks the
        // engine for a free group and who has a typed one. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_group_suggest",
        "lunalux_group_check",
        // OBS-22: a sender stopped saying where its flows left off, so the
        // output's restart carries each flow's sequence (and its source
        // port) on and a receiver counts no false loss. Recorded in the
        // brief's SESSION-NOTES.
        "lunalux_sender_finish",
    ];
    let mut actual: Vec<String> = entry_points()
        .into_iter()
        .map(|(_, _, name)| name)
        .collect();
    actual.sort();
    let mut expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
    expected.sort();
    assert_eq!(
        actual, expected,
        "the C surface changed. That is allowed — but it is the plugin's \
         only door into the engine, so it is a deliberate edit here, a \
         regenerated header, and a line in the brief's SESSION-NOTES."
    );
}

/// `include/` is where the header lives, and the path is part of the
/// contract with consumers' build systems.
#[test]
fn the_header_is_where_consumers_look_for_it() {
    let path = crate_dir().join("include/lunalux.h");
    assert!(Path::new(&path).is_file(), "{} is missing", path.display());
}
