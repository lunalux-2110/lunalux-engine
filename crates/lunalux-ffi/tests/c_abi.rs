//! The C ABI, driven end to end over a real socket.
//!
//! This is the O-01 spike's `obs_loop` kept as a test: a LunaLux sender
//! packetizes self-describing frames onto the loopback interface, a
//! receiver opened **through the C ABI, from the sender's own SDP**
//! reassembles them, and the bytes are read back out through the
//! `(data, len)` window C is given and checked against what went in. The
//! spike proved the seam and was thrown away; this is what remains, and it
//! is the thing that would notice if the seam stopped working.
//!
//! Everything here runs in about a second on `lo0`. No hardware, and well
//! inside the project's bench-run cap.
//!
//! The tests are written the way a C consumer writes: handles held as raw
//! pointers, out-params, return codes checked, every acquired frame
//! released. That is deliberate — a test that used the Rust types directly
//! would not be testing the boundary.

use std::ffi::{c_char, CStr, CString};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_ffi::*;
use lunalux_ports::free_ports;
use lunalux_sdp::model::Rational;
use lunalux_stream::{Delivery, Engine, SenderConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

/// Sets the stop flag when dropped, so a panic inside `thread::scope` still
/// stops the producer: the scope joins every thread before it re-raises a
/// panic, and a producer nobody stops is a test that never ends (TEST-07:
/// `c_abi_audio` held a gate for 17 minutes at 102 % CPU that way).
struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Small enough to be quick, large enough to cross several packets per
/// frame and exercise reassembly rather than a single-datagram special
/// case.
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

/// How long a test waits for the stream to get going before giving up. A
/// second is many frames at any rate this uses; the tests stop as soon as
/// they have what they need, so this is a ceiling, not a duration.
const PATIENCE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

/// Self-describing frame content: the sequence number in the first eight
/// bytes, every byte after it a non-zero tag derived from it. A frame that
/// arrived through an untouched pool buffer cannot pass by accident.
fn fill_frame(buf: &mut [u8], number: u64) {
    let tag = (number % 251) as u8 + 1;
    buf.fill(tag);
    buf[..8].copy_from_slice(&number.to_le_bytes());
}

/// The inverse. Returns the frame's own claim about which frame it is,
/// having checked every remaining byte against it.
fn verify_frame(data: &[u8]) -> Result<u64, String> {
    let number = u64::from_le_bytes(data[..8].try_into().expect("frames are larger than 8 B"));
    let tag = (number % 251) as u8 + 1;
    match data[8..].iter().position(|b| *b != tag) {
        None => Ok(number),
        Some(offset) => Err(format!(
            "frame {number}: byte {} is {:#04x}, expected {tag:#04x}",
            offset + 8,
            data[offset + 8]
        )),
    }
}

/// A sender on loopback, and the SDP that describes it.
///
/// Held together because the RTCP sink must outlive the run: on a unicast
/// loopback destination a closed port answers with ICMP port unreachable,
/// which the sender's connected socket reports as a send error on its next
/// report.
struct Source {
    engine: Engine,
    sender: lunalux_stream::Sender,
    sdp: CString,
    _rtcp_sink: Option<UdpSocket>,
}

fn start_source(rate: Rational) -> Source {
    let port = free_ports(2);
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        rate,
    )
    .expect("a 4:2:2 10-bit progressive stream is sendable")
    .with_name("c-abi-loopback");

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    // The sender emits nothing until a frame is submitted, which is what
    // lets the receiver be opened from its SDP and be listening before the
    // first packet exists.
    let sender = engine.add_sender(config).expect("sender starts");
    let sdp = sender.sdp();
    let rtcp_sink = sender
        .rtcp_port()
        .map(|p| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, p)).expect("port is free"));

    Source {
        engine,
        sender,
        sdp: CString::new(sdp).expect("an SDP has no interior NUL"),
        _rtcp_sink: rtcp_sink,
    }
}

/// Feed a sender until told to stop, never costing it a frame.
fn produce(sender: &lunalux_stream::Sender, stop: &AtomicBool) {
    let mut number = 0u64;
    while !stop.load(Ordering::Acquire) {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        fill_frame(&mut buf, number);
        if sender.submit(buf) == Delivery::NoConsumer {
            break;
        }
        number += 1;
    }
}

/// This thread's last error as a `String`, which is what a C caller would
/// print.
fn last_error() -> String {
    // SAFETY: the pointer is this thread's error slot, valid until the next
    // call on this thread — and nothing is called between here and the copy.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// Open a receiver the way C does, returning the code and the handle.
fn open(engine: *mut LlEngine, sdp: &CStr, iface: Option<&CStr>) -> (i32, *mut LlReceiver) {
    let mut receiver: *mut LlReceiver = ptr::null_mut();
    let iface_ptr = iface.map_or(ptr::null(), CStr::as_ptr);
    // SAFETY: `engine` is live for the call, `sdp`/`iface` are
    // NUL-terminated, and `receiver` is writable storage for one pointer.
    let code = unsafe { lunalux_receiver_open_sdp(engine, sdp.as_ptr(), iface_ptr, &mut receiver) };
    (code, receiver)
}

// ---------------------------------------------------------------------
// The seam itself
// ---------------------------------------------------------------------

/// The whole path, as the spike ran it: our sender, our receiver opened
/// across the C ABI from the sender's own declaration, and the bytes read
/// back through the pointer C is handed.
///
/// Four things are asserted, and they are worth keeping apart:
///
/// - **Bytes.** What arrives through `LlVideoFrame::data` is exactly what
///   was submitted, proved by the frames themselves.
/// - **The declaration.** The receiver is configured from the sender's own
///   SDP, across the ABI, so a mistake in either is a mistake in what the
///   test sees. No hand-written SDP stands between them.
/// - **The window.** `data`, `len` and `row_bytes` describe the same buffer
///   `LlStreamInfo` predicted before a frame existed.
/// - **The pool.** Every acquired token is released, and the session's
///   `frames_dropped_no_buffer` stays zero — which is how a leaked token
///   would show itself.
#[test]
fn frames_cross_the_c_abi_and_arrive_intact() {
    let mut source = start_source(Rational::new(60, 1));
    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "engine: {}", last_error());

    let (code, receiver) = open(engine, &source.sdp, None);
    assert_eq!(code, LL_OK, "open: {}", last_error());
    assert!(!receiver.is_null());

    let mut info = LlStreamInfo {
        width: 0,
        height: 0,
        fps_num: 0,
        fps_den: 0,
        frame_bytes: 0,
        colorimetry: LlColorimetry::Unspecified,
        interlaced: 0,
        compressed: -1,
    };
    // SAFETY: a live handle and writable storage for one `LlStreamInfo`.
    assert_eq!(unsafe { lunalux_receiver_info(receiver, &mut info) }, LL_OK);
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!((info.fps_num, info.fps_den), (60, 1));
    assert_eq!(info.compressed, 0, "an uncompressed stream says so");
    assert_eq!(
        info.colorimetry,
        LlColorimetry::Bt709,
        "the sender declared BT.709 and the ABI must carry that, not a default"
    );
    assert_eq!(info.interlaced, 0);

    // Whatever the receive path turns out to be, it has to be reportable:
    // this is the string a plugin puts in its host's log, and the only way
    // anyone learns which Darwin path was selected inside another process.
    // SAFETY: a live handle.
    let path = unsafe { lunalux_receiver_receive_path(receiver) };
    assert!(!path.is_null(), "receive path: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let path_text = unsafe { CStr::from_ptr(path) }
        .to_string_lossy()
        .into_owned();
    assert!(!path_text.is_empty());
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(path) };
    println!("receive path: {path_text}");

    // R-40: the fallback, asked for structurally, agrees with the sentence.
    // A BPF session has none; a fallback's reason is the one the receive
    // path's own note carries.
    // SAFETY: a live handle.
    let fallback = unsafe { lunalux_receiver_capture_fallback(receiver) };
    // This session names no interface, so on Darwin it *is* a fallback (a
    // tap must be bound to one) — which is what keeps the branch below
    // tested rather than hoped for.
    if cfg!(target_os = "macos") {
        assert!(!fallback.is_null(), "{path_text}");
    }
    if fallback.is_null() {
        assert!(
            !path_text.contains("BPF unavailable:"),
            "a fallback the structural answer missed: {path_text}"
        );
    } else {
        // SAFETY: the string this library just returned, not yet freed.
        let reason = unsafe { CStr::from_ptr(fallback) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: freeing the string this library returned, exactly once.
        unsafe { lunalux_string_free(fallback) };
        assert!(!path_text.starts_with("BPF tap"), "{path_text}");
        assert!(path_text.contains(&reason), "{path_text} / {reason}");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let mut complete = 0u32;
    let mut damaged = 0u32;

    thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        scope.spawn(|| produce(&source.sender, &producer_stop));

        let deadline = Instant::now() + PATIENCE;
        while complete < 8 && Instant::now() < deadline {
            let mut frame = empty_frame();
            let mut skipped = usize::MAX;
            // SAFETY: a live handle, and writable storage for the frame and
            // the skip count.
            let code =
                unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, &mut skipped) };
            if code == LL_AGAIN {
                assert!(frame.data.is_null(), "LL_AGAIN must leave no stale pointer");
                assert!(frame.token.is_null());
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            assert_eq!(code, LL_OK, "try_recv_latest: {}", last_error());
            assert_ne!(skipped, usize::MAX, "skipped must always be written");

            assert!(!frame.data.is_null());
            assert!(!frame.token.is_null());
            assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
            assert_eq!(
                frame.len, info.frame_bytes,
                "the frame is the size the stream info promised"
            );
            assert_eq!(frame.len, frame.row_bytes * HEIGHT as usize);

            if frame.incomplete != 0 {
                // Damage is delivered flagged, never silently dropped and
                // never silently passed off as whole. Count it and move on;
                // a partly-filled frame is not expected to verify.
                assert!(frame.missing_packets > 0, "damage must say how much");
                damaged += 1;
            } else {
                assert_eq!(frame.missing_packets, 0);
                // SAFETY: `data`/`len` describe a live pooled buffer until
                // this frame is released, which happens below.
                let pixels = unsafe { std::slice::from_raw_parts(frame.data, frame.len) };
                verify_frame(pixels).expect("a complete frame is the frame that was sent");
                complete += 1;
            }
            // SAFETY: the frame this library just filled, released exactly
            // once.
            unsafe { lunalux_video_frame_release(&mut frame) };
            assert!(frame.token.is_null(), "release clears the frame");
            assert!(frame.data.is_null());
        }
        stop.store(true, Ordering::Release);
    });

    assert!(
        complete >= 8,
        "only {complete} complete frames arrived in {PATIENCE:?} ({damaged} damaged)"
    );

    let mut stats = LlReceiverStats::default();
    // SAFETY: a live handle and writable storage for one stats struct.
    assert_eq!(
        unsafe { lunalux_receiver_stats(receiver, &mut stats) },
        LL_OK
    );
    assert!(stats.packets_placed > 0);
    assert!(stats.frames_completed >= u64::from(complete));
    assert_eq!(
        stats.frames_dropped_no_buffer, 0,
        "a pool that ran dry means a token was never released"
    );

    // SAFETY: handles from this library, each freed exactly once, and not
    // used afterwards.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_engine_free(engine);
    }
    source.engine.shutdown();
}

/// Newest-wins, and it says what it dropped.
///
/// A host whose tick is slower than the stream must get the *current*
/// picture, not a backlog that is stale by definition — and it must be able
/// to see that it is behind, because that number is the difference between
/// "the network is fine" and "my tick is too slow".
#[test]
fn newest_wins_reports_what_it_skipped() {
    let mut source = start_source(Rational::new(60, 1));
    let engine = lunalux_engine_new();
    let (code, receiver) = open(engine, &source.sdp, None);
    assert_eq!(code, LL_OK, "open: {}", last_error());

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let mut saw_a_skip = false;
    // The index of the last frame taken. `None` until the first one, so the
    // opening tick — which has no previous index to advance from — is not
    // mistaken for a jump.
    let mut previous: Option<u64> = None;

    thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        scope.spawn(|| produce(&source.sender, &producer_stop));

        let deadline = Instant::now() + PATIENCE;
        while !saw_a_skip && Instant::now() < deadline {
            // A tick far slower than the stream: the queue fills, and the
            // next take must collapse it.
            thread::sleep(Duration::from_millis(60));
            let mut frame = empty_frame();
            let mut skipped = 0usize;
            // SAFETY: a live handle and writable out-params.
            let code =
                unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, &mut skipped) };
            if code == LL_AGAIN {
                continue;
            }
            assert_eq!(code, LL_OK, "try_recv_latest: {}", last_error());
            if skipped > 0 {
                if let Some(newest_index) = previous {
                    saw_a_skip = true;
                    // The exact claim, and the one that does not depend on
                    // timing: collapsing N older frames must advance the frame
                    // index by at least N + 1. Anything less would mean
                    // `skipped` counted frames the caller was then handed
                    // anyway, which is the one way this number could lie.
                    assert!(
                        frame.index > newest_index + skipped as u64,
                        "reported {skipped} skipped but the index went {newest_index} -> {}",
                        frame.index
                    );
                }
            }
            previous = Some(frame.index);
            // SAFETY: released exactly once.
            unsafe { lunalux_video_frame_release(&mut frame) };
        }
        stop.store(true, Ordering::Release);
    });

    assert!(
        saw_a_skip,
        "a 16 ms stream against a 60 ms tick never reported a skipped frame"
    );

    // SAFETY: each handle freed exactly once.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_engine_free(engine);
    }
    source.engine.shutdown();
}

// ---------------------------------------------------------------------
// Failing the way an operator can act on
// ---------------------------------------------------------------------

/// A bad SDP is a *message*, not a crash and not a bare code.
///
/// This is the operator experience the recon asked for: somebody pastes the
/// wrong thing into a text box, and what they get back has to tell them
/// what was wrong with it.
#[test]
fn a_bad_sdp_fails_with_a_readable_message() {
    let engine = lunalux_engine_new();

    // Not an SDP at all.
    let junk = CString::new("this is not an SDP").unwrap();
    let (code, receiver) = open(engine, &junk, None);
    assert_eq!(code, LL_ERR_SDP, "junk must be refused as an SDP");
    assert!(receiver.is_null(), "a refused open leaves no handle");
    let message = last_error();
    assert!(!message.is_empty(), "a refusal must say why");

    // A well-formed SDP that describes audio: parses, but is not something
    // a video receiver can take — a different failure, and it must read as
    // one.
    let audio = CString::new(concat!(
        "v=0\r\n",
        "o=- 1 1 IN IP4 192.0.2.1\r\n",
        "s=audio only\r\n",
        "c=IN IP4 239.100.0.9/64\r\n",
        "t=0 0\r\n",
        "m=audio 5004 RTP/AVP 97\r\n",
        "a=rtpmap:97 L24/48000/2\r\n",
    ))
    .unwrap();
    let (code, receiver) = open(engine, &audio, None);
    assert_eq!(code, LL_ERR_CONFIG, "audio is not a video stream");
    assert!(receiver.is_null());
    let message = last_error();
    assert!(
        message.contains("audio") || message.contains("video"),
        "the message must name the essence at fault: {message}"
    );

    // SAFETY: freed exactly once, not used afterwards.
    unsafe { lunalux_engine_free(engine) };
}

/// An interface that does not exist fails at open, by name, rather than
/// producing a receiver that silently never sees a packet.
#[test]
fn an_unknown_interface_fails_by_name() {
    let source = start_source(Rational::new(60, 1));
    let engine = lunalux_engine_new();
    let iface = CString::new("nosuchif99").unwrap();

    let (code, receiver) = open(engine, &source.sdp, Some(&iface));
    assert_eq!(code, LL_ERR_OPEN, "a missing interface is an open failure");
    assert!(receiver.is_null());
    let message = last_error();
    assert!(
        message.contains("nosuchif99"),
        "the message must name the interface the operator typed: {message}"
    );

    // SAFETY: freed exactly once.
    unsafe { lunalux_engine_free(engine) };
}

/// ADR 0035 decision 5's receiver half, at the C ABI: a jumbo stream is
/// refused before a socket is even attempted, on a named interface this
/// machine cannot know the MTU of — judged by the standard default, 1460,
/// exactly as a machine that has said nothing itself is.
#[test]
fn a_jumbo_stream_is_refused_without_a_jumbo_capable_interface() {
    let engine = lunalux_engine_new();
    let jumbo = CString::new(concat!(
        "v=0\r\n",
        "o=- 1 1 IN IP4 127.0.0.1\r\n",
        "s=jumbo\r\n",
        "t=0 0\r\n",
        "m=video 6004 RTP/AVP 96\r\n",
        "c=IN IP4 127.0.0.1\r\n",
        "a=rtpmap:96 raw/90000\r\n",
        "a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; ",
        "exactframerate=60; MAXUDP=8020\r\n",
    ))
    .unwrap();
    let iface = CString::new("definitely-not-a-real-lunalux-test-interface").unwrap();

    let (code, receiver) = open(engine, &jumbo, Some(&iface));
    assert_eq!(
        code, LL_ERR_CONFIG,
        "a jumbo stream this machine cannot take is a configuration refusal, not an open one"
    );
    assert!(receiver.is_null());
    let message = last_error();
    assert!(message.contains("MAXUDP"), "{message}");
    assert!(message.contains("8020"), "{message}");

    // SAFETY: freed exactly once.
    unsafe { lunalux_engine_free(engine) };
}

/// The picker's list: every interface on the machine, each with enough
/// beside its name for a person to tell which network it is (N-02).
#[test]
fn interfaces_are_listed_with_enough_to_choose_by() {
    let listing = lunalux_interface_list();
    assert!(!listing.is_null(), "interfaces: {}", last_error());
    // SAFETY: the string this library just returned.
    let text = unsafe { CStr::from_ptr(listing) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freed exactly once.
    unsafe { lunalux_string_free(listing) };

    let mut loopback = None;
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            fields.len(),
            6,
            "six tab-separated fields per interface: {line:?}"
        );
        let [name, usable, addresses, mtu, link, note] = fields[..] else {
            unreachable!("the length is asserted above");
        };
        assert!(!name.is_empty(), "no blank names: {line:?}");
        assert!(
            usable == "0" || usable == "1",
            "usable is a flag, not {usable:?}"
        );
        assert!(
            ["up", "no-link", "down"].contains(&link),
            "link state is one of three words, not {link:?}"
        );
        assert!(
            mtu.is_empty() || mtu.parse::<u32>().is_ok(),
            "MTU is a number or nothing: {mtu:?}"
        );
        for address in addresses.split(',').filter(|a| !a.is_empty()) {
            assert!(
                address.parse::<std::net::Ipv4Addr>().is_ok(),
                "not an address: {address:?}"
            );
        }
        // The note is the display half of the same facts, so an address
        // the structured field reports has to be in it too — otherwise a
        // picker showing the note is showing something else.
        for address in addresses.split(',').filter(|a| !a.is_empty()) {
            assert!(
                note.contains(address),
                "{note:?} does not mention {address}"
            );
        }
        if name == "lo0" || name == "lo" {
            loopback = Some((usable.to_string(), addresses.to_string(), note.to_string()));
        }
    }

    let (usable, addresses, note) = loopback.expect("every host has a loopback");
    assert!(
        addresses.split(',').any(|a| a == "127.0.0.1"),
        "the loopback's address is listed: {addresses:?}"
    );
    assert!(note.contains("127.0.0.1"), "{note}");
    // Darwin's `lo0` carries multicast and is how the loopback tests run;
    // Linux's `lo` does not. Either is a correct answer — what matters is
    // that the flag and the sentence agree with each other.
    assert_eq!(
        usable == "1",
        !note.contains("no multicast"),
        "the flag and the note disagree about {note:?}"
    );
}

/// An interface with no address is still offered — and is visibly not a
/// media choice, which is the whole point of showing it (N-02).
#[test]
fn an_addressless_interface_is_listed_and_marked_unusable() {
    // Built from the same enumeration the ABI serialises, because no
    // machine is guaranteed to have an addressless NIC to look at: what is
    // pinned here is that the two agree about every interface this host
    // *does* have.
    let interfaces = lunalux_net::list_interfaces().expect("getifaddrs");
    let listing = lunalux_interface_list();
    assert!(!listing.is_null(), "interfaces: {}", last_error());
    // SAFETY: the string this library just returned.
    let text = unsafe { CStr::from_ptr(listing) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freed exactly once.
    unsafe { lunalux_string_free(listing) };

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        interfaces.len(),
        "every interface is listed, addressed or not"
    );
    for (interface, line) in interfaces.iter().zip(lines) {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields[0], interface.name);
        if interface.ipv4.is_empty() {
            assert_eq!(
                fields[1], "0",
                "{}: an addressless NIC cannot carry media",
                interface.name
            );
            assert!(
                fields[5].contains("no IPv4 address"),
                "{}: and the note has to say why: {:?}",
                interface.name,
                fields[5]
            );
        }
    }
}

// ---------------------------------------------------------------------
// The ownership contract, tested the way C gets it wrong
// ---------------------------------------------------------------------

/// Null arguments are refused and named, never dereferenced.
#[test]
fn null_arguments_are_refused_not_dereferenced() {
    let sdp = CString::new("v=0\r\n").unwrap();
    let mut receiver: *mut LlReceiver = ptr::null_mut();

    // SAFETY: every call below passes a null where the ABI documents null
    // as refusable, which is precisely what is being tested.
    unsafe {
        assert_eq!(
            lunalux_receiver_open_sdp(ptr::null_mut(), sdp.as_ptr(), ptr::null(), &mut receiver),
            LL_ERR_NULL_ARG
        );
        assert!(receiver.is_null(), "a refused open must clear `out`");
        assert!(last_error().contains("engine"));

        let engine = lunalux_engine_new();
        assert_eq!(
            lunalux_receiver_open_sdp(engine, ptr::null(), ptr::null(), &mut receiver),
            LL_ERR_NULL_ARG
        );
        assert!(last_error().contains("sdp"));
        assert_eq!(
            lunalux_receiver_open_sdp(engine, sdp.as_ptr(), ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );

        let mut frame = empty_frame();
        assert_eq!(
            lunalux_receiver_try_recv_latest(ptr::null_mut(), &mut frame, ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_receiver_stats(ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_receiver_info(ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert!(lunalux_receiver_receive_path(ptr::null()).is_null());
        assert!(lunalux_receiver_capture_fallback(ptr::null()).is_null());

        // The frees are no-ops on null: a C consumer's cleanup path runs
        // whether or not the thing was ever created.
        lunalux_receiver_free(ptr::null_mut());
        lunalux_video_frame_release(ptr::null_mut());
        lunalux_string_free(ptr::null_mut());
        lunalux_engine_free(ptr::null_mut());
        lunalux_engine_free(engine);
    }
}

/// Releasing a frame twice is a no-op, not a double free.
///
/// The obvious C mistake, and the one that would be a silent heap
/// corruption rather than a visible failure. Release clears the token, so
/// the second call has nothing to do.
#[test]
fn releasing_a_frame_twice_is_a_no_op() {
    let mut source = start_source(Rational::new(60, 1));
    let engine = lunalux_engine_new();
    let (code, receiver) = open(engine, &source.sdp, None);
    assert_eq!(code, LL_OK, "open: {}", last_error());

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        scope.spawn(|| produce(&source.sender, &producer_stop));

        let mut frame = empty_frame();
        let deadline = Instant::now() + PATIENCE;
        loop {
            // SAFETY: a live handle and writable storage for the frame.
            let code =
                unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, ptr::null_mut()) };
            if code == LL_OK {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no frame arrived in {PATIENCE:?}"
            );
            thread::sleep(Duration::from_millis(2));
        }

        // SAFETY: the first release is the real one; the second is the
        // mistake under test, and must find a cleared frame.
        unsafe {
            lunalux_video_frame_release(&mut frame);
            lunalux_video_frame_release(&mut frame);
            lunalux_video_frame_release(&mut frame);
        }
        stop.store(true, Ordering::Release);
    });

    // SAFETY: each freed exactly once.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_engine_free(engine);
    }
    source.engine.shutdown();
}

/// A frame outlives the receiver it came from, and the receiver outlives
/// the engine handle.
///
/// C has no borrow checker, so the order a host frees things in must not be
/// a correctness question. A host that tears down on an error path, or from
/// a different thread than it created on, will get this order wrong sooner
/// or later; here it is harmless.
#[test]
fn handles_may_be_freed_in_any_order() {
    let mut source = start_source(Rational::new(60, 1));
    let engine = lunalux_engine_new();
    let (code, receiver) = open(engine, &source.sdp, None);
    assert_eq!(code, LL_OK, "open: {}", last_error());

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let mut frame = empty_frame();

    thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        scope.spawn(|| produce(&source.sender, &producer_stop));
        let deadline = Instant::now() + PATIENCE;
        loop {
            // SAFETY: a live handle and writable storage.
            let code =
                unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, ptr::null_mut()) };
            if code == LL_OK {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no frame arrived in {PATIENCE:?}"
            );
            thread::sleep(Duration::from_millis(2));
        }
        stop.store(true, Ordering::Release);
    });

    // Backwards: the engine handle goes first, then the receiver, and only
    // then the frame that is still being read.
    // SAFETY: each handle freed exactly once and not used afterwards; the
    // frame's buffer is kept alive by its token until the release below,
    // which is the contract this test exists to hold us to.
    unsafe {
        lunalux_engine_free(engine);
        lunalux_receiver_free(receiver);

        let pixels = std::slice::from_raw_parts(frame.data, frame.len);
        assert_eq!(pixels.len(), frame.row_bytes * HEIGHT as usize);
        // Reading it is the point: this would be a use-after-free if the
        // pool had gone with the engine.
        assert!(pixels.iter().any(|b| *b != 0));

        lunalux_video_frame_release(&mut frame);
    }
    source.engine.shutdown();
}

/// The zeroed frame a C caller declares on its stack, spelled once.
fn empty_frame() -> LlVideoFrame {
    LlVideoFrame {
        data: ptr::null(),
        len: 0,
        width: 0,
        height: 0,
        row_bytes: 0,
        rtp_time: 0,
        arrival_ns: 0,
        incomplete: 0,
        missing_packets: 0,
        index: 0,
        token: ptr::null_mut(),
    }
}

/// `lunalux_last_error` is never null, even before anything has failed —
/// so `printf("%s", lunalux_last_error())` is always safe.
#[test]
fn last_error_is_never_null() {
    let ptr: *const c_char = lunalux_last_error();
    assert!(!ptr.is_null());
    // SAFETY: documented never-null, and valid until the next call on this
    // thread.
    assert!(unsafe { CStr::from_ptr(ptr) }.to_bytes().is_empty());
}

/// **OBS-05: an engine on the host's PTP clock** (ADR 0030 §7).
///
/// On a machine with no PTP service — which is every machine nobody has
/// switched it on for, including this test's — it returns null with a
/// sentence, and the caller falls back to the system clock and says so.
/// What it must never do is open a PTP port of its own (ADR 0030 §1).
#[test]
fn an_engine_on_the_host_clock_refuses_when_no_service_is_running() {
    // The region this reads, pointed somewhere that certainly has none.
    let empty = std::env::temp_dir().join(format!(
        "lunalux-obs05-no-clock-{}/ptp-clock.v1",
        std::process::id()
    ));
    // SAFETY (edition 2021): this test process, before any thread reads it.
    std::env::set_var("LUNALUX_PTP_CLOCK", &empty);

    let engine = lunalux_engine_new_on_host_clock();
    assert!(
        engine.is_null(),
        "an engine claimed a PTP clock on a machine with no service"
    );
    let said = last_error();
    assert!(!said.is_empty(), "a refusal with no sentence in it");
    assert!(
        said.contains("not running") || said.contains("PTP"),
        "the refusal does not name the missing service: {said}"
    );

    // And the ordinary constructor still works, which is the fallback a
    // consumer is expected to take.
    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "{}", last_error());
    // SAFETY: a live handle from `lunalux_engine_new`, freed once.
    unsafe { lunalux_engine_free(engine) };

    std::env::remove_var("LUNALUX_PTP_CLOCK");
}
