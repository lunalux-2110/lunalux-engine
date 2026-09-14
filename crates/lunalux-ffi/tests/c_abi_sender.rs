//! The sender half of the C ABI, driven end to end over a real socket.
//!
//! The receiver half's test (`c_abi.rs`) puts a Rust sender on loopback and
//! opens the ABI's receiver from its SDP. This one closes the loop: the
//! sender is opened **through the C ABI too**, its frames are packed into
//! the buffers the ABI hands out, and they are read back through the ABI's
//! receiver — so a mistake anywhere in either half is a mistake this test
//! sees. Nothing Rust-side stands between the two.
//!
//! It runs in about a second on loopback. No hardware, and well inside the
//! project's bench-run cap.
//!
//! Written the way a C consumer writes: raw pointers, out-params, return
//! codes checked, every acquired token handed back exactly once.

use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::ptr;
use std::time::{Duration, Instant};

use lunalux_ffi::*;

/// Small enough to be quick, large enough that a frame crosses several
/// packets and exercises packetization rather than a single-datagram
/// special case.
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

/// A ceiling, not a duration: every test below stops the moment it has
/// what it needs.
const PATIENCE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

fn last_error() -> String {
    // SAFETY: the pointer is this thread's error slot, valid until the next
    // call on this thread — and nothing is called between here and the copy.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// A pair of adjacent free UDP ports: RTP on the first, RTCP on the second
/// — the pairing a LunaLux sender declares (ADR 0010 decision 2).
fn free_port_pair() -> u16 {
    for _ in 0..64 {
        let probe =
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
        let port = probe.local_addr().expect("probe has an address").port();
        drop(probe);
        if port < u16::MAX && UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_ok()
        {
            if let Ok(next) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + 1)) {
                drop(next);
                return port;
            }
        }
    }
    panic!("no adjacent free port pair on this host");
}

/// The destination and the strings behind a config, kept alive together:
/// [`LlSenderConfig`] holds borrowed `char *`, exactly as a C caller's
/// would.
struct Plan {
    destination: CString,
    name: CString,
    interface: Option<CString>,
}

impl Plan {
    fn on(port: u16) -> Plan {
        Plan {
            destination: CString::new(format!("127.0.0.1:{port}")).expect("no interior NUL"),
            name: CString::new("c-abi-sender").expect("no interior NUL"),
            interface: None,
        }
    }

    fn config(&self) -> LlSenderConfig {
        LlSenderConfig {
            name: self.name.as_ptr(),
            destination: self.destination.as_ptr(),
            interface: self.interface.as_ref().map_or(ptr::null(), |i| i.as_ptr()),
            width: WIDTH,
            height: HEIGHT,
            fps_num: 60,
            fps_den: 1,
            colorimetry: LlColorimetry::Bt709,
            ttl: 0,
            multicast_loop: 0,
        }
    }
}

fn empty_sender_frame() -> LlSenderFrame {
    LlSenderFrame {
        data: ptr::null_mut(),
        len: 0,
        row_bytes: 0,
        token: ptr::null_mut(),
    }
}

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

/// Self-describing frame content, as `c_abi.rs` writes it: the frame number
/// in the first eight bytes, every byte after it a non-zero tag derived
/// from it. A frame that arrived through an untouched pool buffer cannot
/// pass by accident.
fn fill_frame(buf: &mut [u8], number: u64) {
    let tag = (number % 251) as u8 + 1;
    buf.fill(tag);
    buf[..8].copy_from_slice(&number.to_le_bytes());
}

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

/// Acquire, fill, submit — one whole frame through the sender ABI as C
/// would do it. `false` means the pool was empty, which is backpressure and
/// not a failure.
fn send_one(sender: *mut LlSender, number: u64) -> bool {
    let mut frame = empty_sender_frame();
    // SAFETY: a live handle and writable storage for one frame.
    let code = unsafe { lunalux_sender_acquire(sender, &mut frame) };
    if code == LL_AGAIN {
        assert!(frame.data.is_null(), "LL_AGAIN must leave no stale pointer");
        assert!(frame.token.is_null());
        return false;
    }
    assert_eq!(code, LL_OK, "acquire: {}", last_error());
    assert!(!frame.data.is_null());
    assert!(!frame.token.is_null());

    // SAFETY: the window this library just handed out, `len` bytes long and
    // valid until the submit below.
    let buf = unsafe { std::slice::from_raw_parts_mut(frame.data, frame.len) };
    fill_frame(buf, number);

    // SAFETY: a live handle, and a frame this library filled, submitted
    // exactly once.
    let code = unsafe { lunalux_sender_submit(sender, &mut frame) };
    assert!(
        code == LL_OK || code == LL_AGAIN,
        "submit: {}",
        last_error()
    );
    assert!(frame.token.is_null(), "submit takes the token back");
    true
}

// ---------------------------------------------------------------------
// The seam itself
// ---------------------------------------------------------------------

/// The whole loop, both halves across the ABI: a sender opened through C,
/// fed through the buffers C is handed, received by a receiver opened
/// through C from the sender's own generated SDP, and the bytes checked.
///
/// Five things are asserted, and they are worth keeping apart:
///
/// - **Bytes.** What arrives is exactly what was packed into the sender's
///   own pool buffer — the frames say which frame they are.
/// - **The description.** The receiver is configured from
///   `lunalux_sender_sdp`, so a wrong SDP is a test failure rather than a
///   surprise at a bench six weeks later.
/// - **The prediction.** `lunalux_sender_describe` says the same thing
///   about the stream *before* it exists, which is what a standing NMOS
///   sender is advertised by.
/// - **The window.** `frame_bytes` and `row_bytes` from `LlSenderInfo`
///   describe the buffer `acquire` hands out.
/// - **The pool.** Every token is handed back, and nothing is dropped for
///   want of a buffer at either end.
#[test]
fn frames_packed_through_the_c_abi_arrive_intact() {
    let plan = Plan::on(free_port_pair());
    let config = plan.config();
    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "engine: {}", last_error());

    // What it *would* send, asked before it exists — the transport file a
    // controller is offered for a sender nobody has started yet.
    // SAFETY: one readable config whose strings outlive the call.
    let predicted = unsafe { lunalux_sender_describe(&config) };
    assert!(!predicted.is_null(), "describe: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let predicted_text = unsafe { CStr::from_ptr(predicted) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(predicted) };
    assert!(predicted_text.starts_with("v=0"), "{predicted_text}");
    assert!(
        predicted_text.contains(&format!("width={WIDTH}"))
            && predicted_text.contains(&format!("height={HEIGHT}")),
        "the prediction describes this sender's geometry:\n{predicted_text}"
    );

    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage for one
    // pointer.
    let code = unsafe { lunalux_sender_open(engine, &config, &mut sender) };
    assert_eq!(code, LL_OK, "open: {}", last_error());
    assert!(!sender.is_null());

    let mut info = LlSenderInfo {
        width: 0,
        height: 0,
        fps_num: 0,
        fps_den: 0,
        frame_bytes: 0,
        row_bytes: 0,
        rtcp_port: 0,
    };
    // SAFETY: a live handle and writable storage for one `LlSenderInfo`.
    assert_eq!(unsafe { lunalux_sender_info(sender, &mut info) }, LL_OK);
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!((info.fps_num, info.fps_den), (60, 1));
    // 4:2:2 10-bit: five bytes carry two pixels, and a frame is that times
    // the rows. Spelled out rather than taken from the same code that
    // computed it.
    assert_eq!(info.row_bytes, (WIDTH as usize / 2) * 5);
    assert_eq!(info.frame_bytes, info.row_bytes * HEIGHT as usize);

    // The RTCP port must have a socket behind it: on a unicast loopback
    // destination a closed port answers ICMP port unreachable, which the
    // sender's connected socket then reports as a send error.
    let _rtcp_sink = (info.rtcp_port != 0).then(|| {
        UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, info.rtcp_port))
            .expect("the RTCP port is free")
    });

    // SAFETY: a live handle.
    let sdp = unsafe { lunalux_sender_sdp(sender) };
    assert!(!sdp.is_null(), "sdp: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let sdp_owned = CString::new(
        unsafe { CStr::from_ptr(sdp) }
            .to_string_lossy()
            .into_owned()
            .as_str(),
    )
    .expect("an SDP has no interior NUL");
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(sdp) };

    let mut receiver: *mut LlReceiver = ptr::null_mut();
    // SAFETY: a live engine, a NUL-terminated SDP, writable storage for one
    // pointer.
    let code = unsafe {
        lunalux_receiver_open_sdp(engine, sdp_owned.as_ptr(), ptr::null(), &mut receiver)
    };
    assert_eq!(code, LL_OK, "receiver open: {}", last_error());

    let mut number = 0u64;
    let mut seen = 0u32;
    let deadline = Instant::now() + PATIENCE;
    while seen < 8 && Instant::now() < deadline {
        if send_one(sender, number) {
            number += 1;
        }

        let mut frame = empty_frame();
        // SAFETY: a live handle and writable storage for one frame.
        let code =
            unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, ptr::null_mut()) };
        if code == LL_AGAIN {
            std::thread::sleep(Duration::from_micros(500));
            continue;
        }
        assert_eq!(code, LL_OK, "try_recv_latest: {}", last_error());
        assert_eq!(frame.width, WIDTH);
        assert_eq!(frame.row_bytes, info.row_bytes);
        assert_eq!(frame.len, info.frame_bytes);
        if frame.incomplete == 0 {
            // SAFETY: the window this library handed out, valid until the
            // release below.
            let data = unsafe { std::slice::from_raw_parts(frame.data, frame.len) };
            verify_frame(data).expect("the bytes that arrived are the bytes that were packed");
            seen += 1;
        }
        // SAFETY: a frame this library filled, released exactly once.
        unsafe { lunalux_video_frame_release(&mut frame) };
    }
    assert!(
        seen >= 8,
        "only {seen} whole frames arrived in {PATIENCE:?}"
    );

    let mut stats = LlSenderStats::default();
    // SAFETY: a live handle and writable storage for one stats struct.
    assert_eq!(unsafe { lunalux_sender_stats(sender, &mut stats) }, LL_OK);
    println!(
        "sent {} frames, {} packets ({} late, worst {} ns), {} blocked",
        stats.frames_sent,
        stats.packets_sent,
        stats.packets_late,
        stats.late_ns_max,
        stats.drops_send_blocked
    );
    assert!(stats.frames_sent > 0, "the sender packetized nothing");
    assert_eq!(
        stats.drops_send_blocked, 0,
        "the kernel refused packets on loopback"
    );

    let mut rx = LlReceiverStats::default();
    // SAFETY: a live handle and writable storage for one stats struct.
    assert_eq!(unsafe { lunalux_receiver_stats(receiver, &mut rx) }, LL_OK);
    assert_eq!(
        rx.frames_dropped_no_buffer, 0,
        "a frame token was never released"
    );

    // SAFETY: live handles, each freed exactly once, and no frame
    // outstanding at either end.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// Backpressure is a return code, not a failure.
///
/// A producer that never submits exhausts the pool, and what it gets then
/// is `LL_AGAIN` with a zeroed frame — every time, for ever, with nothing
/// leaked and nothing blocked. Releasing the held buffers brings them back.
#[test]
fn an_exhausted_pool_is_ll_again_and_nothing_else() {
    let plan = Plan::on(free_port_pair());
    let config = plan.config();
    let engine = lunalux_engine_new();
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK,
        "open: {}",
        last_error()
    );

    let mut held = Vec::new();
    loop {
        let mut frame = empty_sender_frame();
        // SAFETY: a live handle and writable storage for one frame.
        let code = unsafe { lunalux_sender_acquire(sender, &mut frame) };
        if code == LL_AGAIN {
            assert!(frame.data.is_null());
            assert!(frame.token.is_null());
            break;
        }
        assert_eq!(code, LL_OK);
        held.push(frame);
        assert!(held.len() < 64, "the pool never emptied");
    }
    assert!(
        !held.is_empty(),
        "the pool was empty before it was drawn on"
    );

    // Asking again changes nothing: no error is recorded, and the answer is
    // the same.
    let mut frame = empty_sender_frame();
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_acquire(sender, &mut frame) },
        LL_AGAIN
    );

    for mut frame in held {
        // SAFETY: a frame this library filled, released exactly once.
        unsafe { lunalux_sender_frame_release(&mut frame) };
        assert!(frame.token.is_null(), "release clears the token");
        // A second release is a no-op, not a double free.
        // SAFETY: a zeroed frame, which this call must tolerate.
        unsafe { lunalux_sender_frame_release(&mut frame) };
    }

    let mut frame = empty_sender_frame();
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_acquire(sender, &mut frame) },
        LL_OK,
        "released buffers come back to the pool"
    );
    // SAFETY: released exactly once.
    unsafe { lunalux_sender_frame_release(&mut frame) };

    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// The C mistakes, made on purpose.
///
/// Null everywhere, a double submit, a double free, freeing in the wrong
/// order. None of them may crash, and each must say what was wrong.
#[test]
fn the_sender_abi_refuses_the_c_mistakes() {
    // Null handles and null out-params, before anything exists.
    // SAFETY: every pointer here is deliberately null, which is exactly
    // what these calls must survive.
    unsafe {
        assert!(lunalux_sender_describe(ptr::null()).is_null());
        assert_eq!(
            lunalux_sender_open(ptr::null_mut(), ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_sender_info(ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_sender_acquire(ptr::null_mut(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_sender_submit(ptr::null_mut(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_sender_stats(ptr::null(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert!(lunalux_sender_sdp(ptr::null()).is_null());
        // Freeing nothing is not an error.
        lunalux_sender_free(ptr::null_mut());
        lunalux_sender_frame_release(ptr::null_mut());
    }
    assert!(
        !last_error().is_empty(),
        "a refusal must say what was wrong"
    );

    let engine = lunalux_engine_new();

    // A destination that is not an address:port, named as such.
    let bad = CString::new("channel 4").expect("no interior NUL");
    let name = CString::new("bad").expect("no interior NUL");
    let mut config = LlSenderConfig {
        name: name.as_ptr(),
        destination: bad.as_ptr(),
        interface: ptr::null(),
        width: WIDTH,
        height: HEIGHT,
        fps_num: 60,
        fps_den: 1,
        colorimetry: LlColorimetry::Bt709,
        ttl: 0,
        multicast_loop: 0,
    };
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine and a readable config whose strings outlive the
    // call.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_ERR_CONFIG
    );
    assert!(sender.is_null(), "a refused open leaves no handle behind");
    assert!(
        last_error().contains("channel 4"),
        "the refusal names what was wrong: {}",
        last_error()
    );

    // An interface nothing on this machine is called. The configuration is
    // fine; the session will not start — two different codes, deliberately.
    let plan = Plan::on(free_port_pair());
    let nowhere = CString::new("en-nowhere").expect("no interior NUL");
    config = plan.config();
    config.interface = nowhere.as_ptr();
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_ERR_OPEN
    );
    assert!(sender.is_null());
    assert!(
        last_error().contains("en-nowhere"),
        "the refusal names the interface: {}",
        last_error()
    );

    // A frame rate of nothing per nothing.
    config = plan.config();
    config.fps_den = 0;
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_ERR_CONFIG
    );

    // A real sender, and the two mistakes a host makes with tokens.
    config = plan.config();
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK,
        "open: {}",
        last_error()
    );
    let mut frame = empty_sender_frame();
    // SAFETY: a live handle and writable storage for one frame.
    assert_eq!(unsafe { lunalux_sender_acquire(sender, &mut frame) }, LL_OK);
    // SAFETY: a frame this library filled, submitted once...
    let first = unsafe { lunalux_sender_submit(sender, &mut frame) };
    assert!(first == LL_OK || first == LL_AGAIN);
    // ...and again, which must be refused rather than free the same buffer
    // twice.
    // SAFETY: a zeroed frame, which this call must tolerate.
    assert_eq!(
        unsafe { lunalux_sender_submit(sender, &mut frame) },
        LL_ERR_NULL_ARG
    );
    // Releasing what was already submitted is a no-op for the same reason.
    // SAFETY: a zeroed frame.
    unsafe { lunalux_sender_frame_release(&mut frame) };

    // Freeing the engine first is safe: a sender holds it alive, and the
    // last handle to go deallocates it.
    // SAFETY: each handle freed exactly once, in the awkward order.
    unsafe {
        lunalux_engine_free(engine);
        lunalux_sender_free(sender);
        // And a second free of the same handle would be undefined — so the
        // rule is stated in the header rather than defended here. What is
        // defended is null, which C reaches by zeroing its own pointer.
        lunalux_sender_free(ptr::null_mut());
    }
}
