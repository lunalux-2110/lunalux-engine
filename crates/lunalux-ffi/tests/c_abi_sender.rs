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
use lunalux_ports::free_ports;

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

/// The destination and the strings behind a config, kept alive together:
/// [`LlSenderConfig`] holds borrowed `char *`, exactly as a C caller's
/// would.
struct Plan {
    destination: CString,
    audio_destination: Option<CString>,
    name: CString,
    interface: Option<CString>,
}

impl Plan {
    fn on(port: u16) -> Plan {
        Plan {
            destination: CString::new(format!("127.0.0.1:{port}")).expect("no interior NUL"),
            audio_destination: None,
            name: CString::new("c-abi-sender").expect("no interior NUL"),
            interface: None,
        }
    }

    /// The same sender with a 2110-30 essence beside its video, two ports
    /// along — the project's own default spacing, which leaves the video
    /// flow's RTCP the port in between.
    fn with_audio(mut self, port: u16) -> Plan {
        self.audio_destination =
            Some(CString::new(format!("127.0.0.1:{}", port + 2)).expect("no interior NUL"));
        self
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
            audio_destination: self
                .audio_destination
                .as_ref()
                .map_or(ptr::null(), |d| d.as_ptr()),
            audio_channels: 0,
            audio_packet_time_us: 0,
            codec: ptr::null(),
            codec_dir: ptr::null(),
            bpp_x1000: 0,
            frames: LL_FRAMES_PGROUPS,
            frame_queue_frames: 0,
            audio_ring_ms: 0,
            audio_only: 0,
            payload_budget: 0,
            take: 0,
            continue_from: std::ptr::null(),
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
    let plan = Plan::on(free_ports(2));
    let config = plan.config();
    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "engine: {}", last_error());

    // What it *would* send, asked before it exists — the transport file a
    // controller is offered for a sender nobody has started yet.
    // SAFETY: one readable config whose strings outlive the call.
    let predicted = unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::All) };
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
        audio_channels: 0,
        audio_sample_rate: 0,
        compressed: -1,
        planar: -1,
        surface_path: -1,
        realtime: LlThreadReservation::default(),
    };
    // SAFETY: a live handle and writable storage for one `LlSenderInfo`.
    assert_eq!(unsafe { lunalux_sender_info(sender, &mut info) }, LL_OK);
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!((info.fps_num, info.fps_den), (60, 1));
    assert_eq!(
        (info.compressed, info.planar, info.surface_path),
        (0, 0, 0),
        "an uncompressed sender takes pgroups and has no codec to hand surfaces"
    );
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
    let sdp = unsafe { lunalux_sender_sdp(sender, LlEssence::All) };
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
    let plan = Plan::on(free_ports(2));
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
        assert!(lunalux_sender_describe(ptr::null(), ptr::null(), LlEssence::All).is_null());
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
        assert!(lunalux_sender_sdp(ptr::null(), LlEssence::All).is_null());
        assert_eq!(
            lunalux_sender_audio_push(ptr::null_mut(), ptr::null(), 0),
            LL_ERR_NULL_ARG
        );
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
        audio_destination: ptr::null(),
        audio_channels: 0,
        audio_packet_time_us: 0,
        codec: ptr::null(),
        codec_dir: ptr::null(),
        bpp_x1000: 0,
        frames: LL_FRAMES_PGROUPS,
        frame_queue_frames: 0,
        audio_ring_ms: 0,
        audio_only: 0,
        payload_budget: 0,
        take: 0,
        continue_from: std::ptr::null(),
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
    let plan = Plan::on(free_ports(2));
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

// ---------------------------------------------------------------------
// The audio essence (O-04)
// ---------------------------------------------------------------------

/// A known, non-repeating block of host audio: every sample says which
/// sample it is, so nothing can pass by coincidence.
///
/// Deliberately never zero — a receiver recognises audio it was not given
/// by its silence, so a legitimate zero would be indistinguishable from a
/// gap.
fn host_block(from: u32, frames: usize, channels: usize) -> Vec<f32> {
    let mut block = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        let value = ((from as usize + frame) % 4001 + 1) as f32 / 8192.0;
        for channel in 0..channels {
            // The two channels differ, so a swapped pair is a failure and
            // not a coincidence.
            block.push(if channel == 0 { value } else { -value });
        }
    }
    block
}

/// The whole audio loop across the ABI: a sender with a 2110-30 essence
/// opened through C, fed host floats through C, received by the engine's
/// own audio session, and the samples checked against what went in.
///
/// The receive side is Rust because there is no audio *receiver* in this
/// ABI and this brief did not add one — the plugin sends only. What is
/// being tested is the boundary the plugin crosses, which is the send half.
#[test]
fn host_audio_crosses_the_c_abi_and_reaches_the_wire() {
    let port = free_ports(4);
    let plan = Plan::on(port).with_audio(port);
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

    let mut info = LlSenderInfo {
        width: 0,
        height: 0,
        fps_num: 0,
        fps_den: 0,
        frame_bytes: 0,
        row_bytes: 0,
        rtcp_port: 0,
        audio_channels: 0,
        audio_sample_rate: 0,
        compressed: -1,
        planar: -1,
        surface_path: -1,
        realtime: LlThreadReservation::default(),
    };
    // SAFETY: a live handle and writable storage for one info struct.
    assert_eq!(unsafe { lunalux_sender_info(sender, &mut info) }, LL_OK);
    assert_eq!(info.audio_channels, 2, "stereo is the default");
    assert_eq!(info.audio_sample_rate, 48_000, "2110-30 level A");

    // The audio-only view of the description is what an NMOS audio sender
    // is registered with, and it is what the receiver below is opened from.
    // SAFETY: a live handle.
    let audio_sdp = unsafe { lunalux_sender_sdp(sender, LlEssence::Audio) };
    assert!(!audio_sdp.is_null(), "audio sdp: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let audio_text = unsafe { CStr::from_ptr(audio_sdp) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(audio_sdp) };
    assert!(audio_text.contains("m=audio"), "{audio_text}");
    assert!(
        !audio_text.contains("m=video"),
        "an audio sender's transport file describes audio and nothing else:\n{audio_text}"
    );
    assert!(audio_text.contains("L24/48000/2"), "{audio_text}");

    // The engine's own receiver, opened from that description.
    let parsed = lunalux_sdp::parse(&audio_text).expect("the ABI writes a parsable SDP");
    let receiver_config =
        lunalux_stream::AudioReceiverConfig::from_stream_description(&parsed.description)
            .expect("an L24 description is receivable");
    let timebase: std::sync::Arc<dyn lunalux_timebase::TimeBase> =
        std::sync::Arc::new(lunalux_timebase::SystemTimeBase::new());
    let mut rx_engine = lunalux_stream::Engine::new(timebase);
    let receiver = rx_engine
        .add_audio_receiver(receiver_config)
        .expect("the audio receiver starts");

    // Something on the RTCP ports, so a closed one does not answer this
    // sender's own Sender Reports with ICMP — the same reason the video
    // test binds one.
    let _sinks: Vec<UdpSocket> = [port + 1, port + 3]
        .iter()
        .filter_map(|p| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, *p)).ok())
        .collect();

    // Video frames as well as audio, because **the video essence defines
    // the epoch**: with a video essence configured, `lunalux-stream` starts
    // no media clock until the first frame is submitted, and audio is
    // relative to that same epoch. That is the mechanism the A/V alignment
    // rests on, and it means an OBS output sending sound is always an OBS
    // output sending pictures too.
    // Pushed at the rate a host produces it, which is the only rate that
    // proves anything: a test that shovelled audio in as fast as the loop
    // ran would fill the buffer and be measuring the drop rule instead of
    // the sample path. (That rule has a test of its own, below.)
    let channels = info.audio_channels as usize;
    const BLOCK: u32 = 480; // 10 ms at 48 kHz
    let mut pushed_from = 0u32;
    let mut video_number = 0u64;
    let mut heard: Vec<i32> = Vec::new();
    let started = Instant::now();
    let deadline = started + PATIENCE;
    while heard.len() < 3000 * channels && Instant::now() < deadline {
        if send_one(sender, video_number) {
            video_number += 1;
        }
        // Two blocks ahead of real time, which is what a host actually
        // does: a callback hands over audio it has already captured, so
        // the buffer is never empty when the media clock asks. Pushing
        // exactly at real time would underrun on the first jitter and the
        // test would be measuring the silence rule instead.
        let due = (started.elapsed().as_secs_f64() * 48_000.0) as u32 + 2 * BLOCK;
        while pushed_from + BLOCK <= due {
            let block = host_block(pushed_from, BLOCK as usize, channels);
            // SAFETY: a live handle and `BLOCK × channels` readable floats.
            let code = unsafe { lunalux_sender_audio_push(sender, block.as_ptr(), BLOCK) };
            assert_eq!(
                code,
                LL_OK,
                "a host-rate push was refused: {}",
                last_error()
            );
            pushed_from += BLOCK;
        }
        while let Some(frame) = receiver.audio().try_recv() {
            let mut samples = vec![0i32; frame.sample_frames as usize * channels];
            frame
                .unpack_into(&mut samples)
                .expect("the packet is a whole number of sample frames");
            heard.extend(samples);
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let stats = {
        let mut stats = LlSenderStats::default();
        // SAFETY: a live handle and writable storage.
        assert_eq!(unsafe { lunalux_sender_stats(sender, &mut stats) }, LL_OK);
        stats
    };
    println!(
        "audio: pushed {}, dropped {}, silence {}, clipped {}, buffered {} (peak {})",
        stats.audio_frames_pushed,
        stats.audio_frames_dropped,
        stats.audio_frames_silence,
        stats.audio_samples_clipped,
        stats.audio_buffer_frames,
        stats.audio_buffer_peak_frames
    );
    assert!(stats.audio_frames_pushed > 0, "nothing was pushed");
    assert_eq!(stats.audio_samples_clipped, 0, "nothing here is past ±1.0");

    // What arrived must be a contiguous run of what was sent. The stream
    // opens with silence — the sender emits from its first packet and the
    // host's audio has not arrived yet — which is the documented behaviour
    // and not a gap.
    let scale = 8_388_608.0f32;
    let received = receiver.stats();
    println!(
        "audio received: {} packets, {} sample frames, {} lost",
        received.packets_delivered, received.sample_frames_delivered, received.packets_lost
    );
    assert_eq!(received.packets_lost, 0, "audio was lost on loopback");
    assert_eq!(
        received.payload_errors, 0,
        "a payload that is not a whole number of sample frames"
    );
    let first = heard
        .iter()
        .position(|s| *s != 0)
        .expect("some host audio arrived");
    let mut expected = 0u32;
    // Find where in the sent sequence the first heard sample sits.
    for candidate in 0..4001u32 {
        let want = ((candidate % 4001 + 1) as f32 / 8192.0 * scale).round() as i32;
        if want == heard[first] {
            expected = candidate;
            break;
        }
    }
    let mut checked = 0usize;
    for frame in heard[first..].chunks(channels).take(2000) {
        let want = ((expected % 4001 + 1) as f32 / 8192.0 * scale).round() as i32;
        if frame[0] == 0 && frame[1] == 0 {
            break; // the run ended; whatever follows is another question
        }
        assert_eq!(frame[0], want, "left channel at sample {expected}");
        assert_eq!(frame[1], -want, "right channel at sample {expected}");
        expected += 1;
        checked += 1;
    }
    assert!(
        checked > 480,
        "only {checked} sample frames of host audio came back whole"
    );
    assert_eq!(
        stats.audio_frames_dropped, 0,
        "audio pushed at the rate a host produces it must not be dropped"
    );
    // LAT-03: sound is built per packet, just before it leaves — not with
    // the frame it was packetized beside, a period (16.7 ms) ahead. The
    // bound is half a period, so a loaded test machine that makes the
    // sender build earlier still passes; the bench measures the real
    // figure (~1 ms: a burst period, so it leaves at or before its time).
    println!("audio lead: {} ns mean", stats.audio_lead_mean_ns);
    assert!(
        stats.audio_lead_mean_ns > 0 && stats.audio_lead_mean_ns < 8_333_333,
        "sound built {} ns before it leaves",
        stats.audio_lead_mean_ns
    );

    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// **The backpressure landmine, by name.** A host whose audio cannot leave
/// — a stalled consumer, a wedged network — must never have its audio
/// callback wait. Pushing far faster than the media clock fills the buffer;
/// what a host gets then is an immediate `LL_AGAIN` and a counter, for ever,
/// and never a pause.
#[test]
fn a_full_audio_buffer_refuses_the_block_and_never_makes_the_host_wait() {
    let port = free_ports(4);
    let plan = Plan::on(port).with_audio(port);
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

    // A second of audio pushed as fast as the loop can run, against a
    // sender draining it in real time: the buffer is 100 ms, so most of
    // this has nowhere to go.
    let block = host_block(0, 1024, 2);
    let mut refused = 0;
    let mut accepted = 0;
    let mut took = Vec::with_capacity(48);
    for _ in 0..48 {
        let before = Instant::now();
        // SAFETY: a live handle and `1024 × 2` readable floats.
        let code = unsafe { lunalux_sender_audio_push(sender, block.as_ptr(), 1024) };
        let elapsed = before.elapsed();
        match code {
            LL_OK => accepted += 1,
            LL_AGAIN => refused += 1,
            other => panic!("unexpected {other}: {}", last_error()),
        }
        took.push((code, elapsed));
    }
    assert!(
        refused > 0,
        "the buffer never filled; the test proves nothing"
    );
    assert!(accepted > 0, "nothing was ever taken");
    // One packet of audio is a millisecond. A push that took even that long
    // would be a push that waited.
    //
    // Judged on the *typical* push of each kind — the median accepted and
    // the median refused — not the single worst (TEST-05). The worst of 48
    // wall-clock readings is whichever one the scheduler preempted: the
    // ring is lock-free (two atomic cursors, `audio.rs`), and the-brain's
    // loaded gate still caught one push at 3.5 ms. A push that *waits*
    // cannot hide in a median: a blocking full-buffer push waits for the
    // drain on every refusal (a 1024-frame block is 21 ms of audio), and a
    // lock shared with the drain thread shows on every contended push, so
    // either lifts its median over the line, however loaded the machine.
    let median = |wanted: i32| {
        let mut kind: Vec<Duration> = took
            .iter()
            .filter(|(code, _)| *code == wanted)
            .map(|(_, elapsed)| *elapsed)
            .collect();
        kind.sort_unstable();
        kind[kind.len() / 2]
    };
    let worst = took
        .iter()
        .map(|(_, elapsed)| *elapsed)
        .max()
        .unwrap_or_default();
    for (what, typical) in [("accepted", median(LL_OK)), ("refused", median(LL_AGAIN))] {
        assert!(
            typical < Duration::from_millis(1),
            "the median {what} push took {typical:?} (worst {worst:?}) — the host's audio \
             thread was made to wait"
        );
    }

    let mut stats = LlSenderStats::default();
    // SAFETY: a live handle and writable storage.
    assert_eq!(unsafe { lunalux_sender_stats(sender, &mut stats) }, LL_OK);
    assert_eq!(
        stats.audio_frames_dropped,
        refused * 1024,
        "the drop counter says exactly what was lost"
    );
    assert_eq!(
        stats.audio_frames_pushed,
        accepted * 1024,
        "and the push counter exactly what was taken"
    );

    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// Asking a video-only sender for sound, and asking a sender for an
/// essence it does not carry. Both are refusals with a sentence, not
/// crashes and not silence.
#[test]
fn an_essence_a_sender_does_not_carry_is_refused_by_name() {
    let plan = Plan::on(free_ports(2));
    let config = plan.config();
    let engine = lunalux_engine_new();
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK
    );

    let block = [0.0f32; 64];
    // SAFETY: a live handle and 64 readable floats.
    assert_eq!(
        unsafe { lunalux_sender_audio_push(sender, block.as_ptr(), 32) },
        LL_ERR_CONFIG
    );
    assert!(
        last_error().contains("audio_destination"),
        "the refusal says what to do about it: {}",
        last_error()
    );

    // SAFETY: a live handle.
    assert!(unsafe { lunalux_sender_sdp(sender, LlEssence::Audio) }.is_null());
    assert!(
        last_error().contains("no audio"),
        "the refusal names the missing essence: {}",
        last_error()
    );
    // SAFETY: a live handle; the video essence is there.
    let video = unsafe { lunalux_sender_sdp(sender, LlEssence::Video) };
    assert!(!video.is_null());
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(video) };

    // And the same question asked of a configuration rather than a running
    // sender, which is how a standing NMOS sender is described.
    // SAFETY: one readable config whose strings outlive the call.
    assert!(
        unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::Audio) }.is_null()
    );

    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

// ---------------------------------------------------------------------
// The reference clock
// ---------------------------------------------------------------------

/// Pull the `a=ts-refclk:` values out of an SDP, in order.
fn refclk_lines(sdp: &str) -> Vec<&str> {
    sdp.lines()
        .filter_map(|line| line.trim_end().strip_prefix("a=ts-refclk:"))
        .collect()
}

/// **Both** transport files an application can get out of this ABI declare
/// a reference clock, and the same one.
///
/// Found on real hardware (OBS-FIX-03): a Blackmagic converter's SDI
/// receiver refuses any transport file with no `a=ts-refclk` —
/// `setRxPeerSDP Failed: SDP parsing`, a 400 on the IS-05 patch — and the
/// OBS output's advertised file had none, because the *prediction* path
/// built a `SenderConfig` with no clock identity. The running sender's
/// file had one (the engine fills it in when it opens the session), so the
/// two disagreed, and which one a controller saw depended on whether the
/// output had been started since its settings last changed.
///
/// `localmac` and not `ptp=` is the whole point: `SystemTimeBase` is
/// free-running, and RFC 7273's MAC-named local clock is the truthful
/// declaration for one (ADR 0014). A `ptp=` line here would be a claim
/// about timing this machine cannot back — so the test asserts the
/// *shape*, not merely the presence.
#[test]
fn every_transport_file_declares_this_machine_s_free_running_clock() {
    // What this host would name its clock. `None` is a machine with no
    // hardware address anywhere — nothing to declare, and nothing to
    // assert — which no bench machine is, but a container could be.
    let Some(mac) = lunalux_stream::host_clock_identity(&lunalux_net::InterfaceSelector::Default)
    else {
        eprintln!("no hardware address on this host: nothing to declare, nothing to test");
        return;
    };
    let expected = format!(
        "localmac={}",
        mac.iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join("-")
    );

    let plan = Plan::on(free_ports(2));
    let config = plan.config();

    // The prediction: the file a standing sender is advertised by, before
    // anything has started it. This is the one that was empty.
    // SAFETY: one readable config whose strings outlive the call.
    let predicted = unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::All) };
    assert!(!predicted.is_null(), "describe: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let predicted_text = unsafe { CStr::from_ptr(predicted) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(predicted) };

    assert_eq!(
        refclk_lines(&predicted_text),
        vec![expected.as_str()],
        "the predicted transport file declares this machine's clock:\n{predicted_text}"
    );

    // The authority: the same question asked of a session that exists.
    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "engine: {}", last_error());
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage for one
    // pointer.
    let code = unsafe { lunalux_sender_open(engine, &config, &mut sender) };
    assert_eq!(code, LL_OK, "open: {}", last_error());

    // SAFETY: a live handle.
    let running = unsafe { lunalux_sender_sdp(sender, LlEssence::All) };
    assert!(!running.is_null(), "sdp: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let running_text = unsafe { CStr::from_ptr(running) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(running) };

    assert_eq!(
        refclk_lines(&running_text),
        vec![expected.as_str()],
        "the running sender's transport file declares the same clock:\n{running_text}"
    );

    // And the media clock beside it, which the converter reads as the
    // offset the RTP timestamps are counted from.
    assert!(
        predicted_text.contains("a=mediaclk:direct=")
            && running_text.contains("a=mediaclk:direct="),
        "both files carry the media clock line"
    );

    // Round trip: what we write, our own parser reads back as the same
    // reference clock — the line has to survive the trip to be worth
    // anything to the receiver reading it.
    for text in [&predicted_text, &running_text] {
        let parsed = lunalux_sdp::parse(text).expect("the ABI writes a parsable SDP");
        for media in &parsed.description.media {
            assert_eq!(
                media.ts_refclk.len(),
                1,
                "every essence declares exactly one clock:\n{text}"
            );
            assert_eq!(
                media.ts_refclk[0].source,
                lunalux_sdp::model::TsRefClkSource::LocalMac {
                    mac: expected
                        .strip_prefix("localmac=")
                        .expect("built with the prefix")
                        .to_string(),
                },
                "and it reads back as this machine's own:\n{text}"
            );
        }
    }

    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// **OBS-05: the embed shape.** A Blackmagic converter advertises
/// 2ch/1 ms in its NMOS capabilities, answers `200` to that carve, and
/// then silently declines to embed it — it embeds only its native 16
/// channels at 125 µs (bench, 2026-09-21). So a consumer has to be able
/// to ask for that shape, and the SDP has to say it, because the SDP is
/// what the converter reads.
#[test]
fn an_audio_essence_can_be_carved_for_the_converters_embed_shape() {
    let sender = Plan::on(41_100).with_audio(41_100);
    let mut config = sender.config();
    config.audio_channels = 16;
    config.audio_packet_time_us = 125;

    // SAFETY: one readable config whose strings are NUL-terminated.
    let described = unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::Audio) };
    assert!(!described.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let sdp = unsafe { CStr::from_ptr(described) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer `lunalux_sender_describe` returned, freed once.
    unsafe { lunalux_string_free(described) };

    assert!(
        sdp.contains("L24/48000/16"),
        "the essence is not 16 channels: {sdp}"
    );
    assert!(
        sdp.contains("a=ptime:0.125"),
        "the essence does not declare 125 us packets: {sdp}"
    );
}

/// **N-16: one sender, one session.** The OBS output advertises its
/// picture and its sound as two NMOS senders, each with the description
/// cut to its essence. Those two files must keep the one `o=` line they
/// were cut from: it is the only thing that tells a controller they are
/// two halves of one source (Bench's audio-follow pairs them by it — the
/// names and descriptions differ, and every sender on the machine shares
/// one device). Two sessions here would silently stop a converter's sound
/// following OBS's picture.
#[test]
fn the_video_and_audio_cuts_of_one_sender_share_its_session() {
    let sender = Plan::on(41_120).with_audio(41_120);
    let config = sender.config();

    let origin = |essence| {
        // SAFETY: one readable config whose strings are NUL-terminated.
        let described = unsafe { lunalux_sender_describe(std::ptr::null(), &config, essence) };
        assert!(!described.is_null(), "{}", last_error());
        // SAFETY: a string this library returned, read before it is freed.
        let sdp = unsafe { CStr::from_ptr(described) }
            .to_str()
            .expect("utf-8")
            .to_string();
        // SAFETY: the pointer `lunalux_sender_describe` returned, freed once.
        unsafe { lunalux_string_free(described) };
        sdp.lines()
            .find(|line| line.starts_with("o="))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("no origin line: {sdp}"))
    };

    assert_eq!(origin(LlEssence::Video), origin(LlEssence::Audio));
}

/// Zero is ST 2110-30's own 1 ms, so a consumer that has not thought
/// about packet time gets the shape every ordinary receiver expects.
#[test]
fn an_unset_packet_time_is_the_2110_30_default() {
    let sender = Plan::on(41_110).with_audio(41_110);
    let mut config = sender.config();
    config.audio_channels = 2;
    config.audio_packet_time_us = 0;

    // SAFETY: one readable config whose strings are NUL-terminated.
    let described = unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::Audio) };
    assert!(!described.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let sdp = unsafe { CStr::from_ptr(described) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer `lunalux_sender_describe` returned, freed once.
    unsafe { lunalux_string_free(described) };

    assert!(sdp.contains("L24/48000/2"), "{sdp}");
    assert!(sdp.contains("a=ptime:1"), "{sdp}");
    assert!(!sdp.contains("a=ptime:0.125"), "{sdp}");
}

/// A packet time no whole number of samples fits is refused **by name**,
/// at config time, rather than arriving later as a packetize error.
#[test]
fn a_packet_time_that_does_not_divide_is_refused_by_name() {
    let sender = Plan::on(41_120).with_audio(41_120);
    let mut config = sender.config();
    config.audio_channels = 2;
    // 7 us of 48 kHz is a third of a sample.
    config.audio_packet_time_us = 7;

    // SAFETY: one readable config whose strings are NUL-terminated.
    let described = unsafe { lunalux_sender_describe(std::ptr::null(), &config, LlEssence::Audio) };
    assert!(described.is_null(), "a 7 us packet should be refused");
    assert!(!last_error().is_empty(), "a refusal with no sentence in it");
}

/// **PTP-02's note, discharged.** It said that the day an FFI engine
/// gained a disciplined timebase, describing against a freshly-made
/// system clock would become the OBS-FIX-03 bug again: a standing
/// advertisement and a running sender deriving `ts-refclk` from two
/// different clocks.
///
/// OBS-05 gave it one, so the prediction now takes the engine. This
/// checks the coupling exists — that what `describe` says about the
/// clock is a function of the engine handed to it, and not of a clock it
/// made up. It runs on a machine with no PTP service, where both answers
/// are `localmac`; the assertion that matters is that the *same* engine
/// answers the *same* way for the prediction and for the running sender.
#[test]
fn a_prediction_and_a_running_sender_read_one_clock() {
    let plan = Plan::on(41_130);
    let config = plan.config();

    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "{}", last_error());

    // SAFETY: a live engine, one readable config with NUL-terminated
    // strings.
    let predicted = unsafe { lunalux_sender_describe(engine, &config, LlEssence::All) };
    assert!(!predicted.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let predicted_sdp = unsafe { CStr::from_ptr(predicted) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer describe returned, freed once.
    unsafe { lunalux_string_free(predicted) };

    let mut sender = ptr::null_mut();
    // SAFETY: a live engine, a readable config, writable storage for one
    // pointer.
    let rc = unsafe { lunalux_sender_open(engine, &config, &mut sender) };
    assert_eq!(rc, LL_OK, "{}", last_error());

    // SAFETY: a live sender handle.
    let running = unsafe { lunalux_sender_sdp(sender, LlEssence::All) };
    assert!(!running.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let running_sdp = unsafe { CStr::from_ptr(running) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer sdp returned, freed once.
    unsafe { lunalux_string_free(running) };

    let refclk = |sdp: &str| -> String {
        sdp.lines()
            .find(|line| line.starts_with("a=ts-refclk:"))
            .unwrap_or("(none)")
            .to_string()
    };
    assert_eq!(
        refclk(&predicted_sdp),
        refclk(&running_sdp),
        "the prediction and the running sender disagree about the clock\n\
         predicted:\n{predicted_sdp}\nrunning:\n{running_sdp}"
    );

    // SAFETY: live handles, each freed once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// A null engine still describes — the honest free-running answer, and
/// what every caller got before the argument existed.
#[test]
fn describing_without_an_engine_is_free_running() {
    let plan = Plan::on(41_140);
    let config = plan.config();
    // SAFETY: a null engine is explicitly allowed; the config is readable.
    let described = unsafe { lunalux_sender_describe(ptr::null(), &config, LlEssence::Video) };
    assert!(!described.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let sdp = unsafe { CStr::from_ptr(described) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer describe returned, freed once.
    unsafe { lunalux_string_free(described) };
    assert!(sdp.contains("a=ts-refclk:localmac"), "{sdp}");
}

/// OBS-17: *Send video* off, *Send audio* on — the sound alone. The
/// description carries no picture, the video view of it is refused, and
/// the sound reaches the wire with no frame ever submitted: an audio-only
/// session starts its own clock, where a sender carrying video waits for
/// the first frame to define the epoch.
#[test]
fn an_audio_only_sender_sends_the_sound_with_no_picture() {
    let port = free_ports(4);
    let plan = Plan::on(port).with_audio(port);
    let mut config = plan.config();
    config.audio_only = 1;
    let engine = lunalux_engine_new();

    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK,
        "open: {}",
        last_error()
    );

    // SAFETY: a live handle.
    let all = unsafe { lunalux_sender_sdp(sender, LlEssence::All) };
    assert!(!all.is_null(), "sdp: {}", last_error());
    // SAFETY: the string this library just returned, not yet freed.
    let text = unsafe { CStr::from_ptr(all) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: freeing the string this library returned, exactly once.
    unsafe { lunalux_string_free(all) };
    assert!(text.contains("m=audio"), "{text}");
    assert!(
        !text.contains("m=video"),
        "no picture is described:\n{text}"
    );
    assert!(
        unsafe { lunalux_sender_sdp(sender, LlEssence::Video) }.is_null(),
        "there is no video view of a sender that carries none"
    );

    let parsed = lunalux_sdp::parse(&text).expect("the ABI writes a parsable SDP");
    let receiver_config =
        lunalux_stream::AudioReceiverConfig::from_stream_description(&parsed.description)
            .expect("an L24 description is receivable");
    let timebase: std::sync::Arc<dyn lunalux_timebase::TimeBase> =
        std::sync::Arc::new(lunalux_timebase::SystemTimeBase::new());
    let mut rx_engine = lunalux_stream::Engine::new(timebase);
    let receiver = rx_engine
        .add_audio_receiver(receiver_config)
        .expect("the audio receiver starts");
    let _sinks: Vec<UdpSocket> = [port + 3]
        .iter()
        .filter_map(|p| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, *p)).ok())
        .collect();

    const CHANNELS: usize = 2;
    const BLOCK: u32 = 480;
    let mut pushed_from = 0u32;
    let mut heard = 0usize;
    let started = Instant::now();
    while heard < 3000 && started.elapsed() < PATIENCE {
        let due = (started.elapsed().as_secs_f64() * 48_000.0) as u32 + 2 * BLOCK;
        while pushed_from + BLOCK <= due {
            let block = host_block(pushed_from, BLOCK as usize, CHANNELS);
            // SAFETY: a live handle and `BLOCK × channels` readable floats.
            let code = unsafe { lunalux_sender_audio_push(sender, block.as_ptr(), BLOCK) };
            assert_eq!(code, LL_OK, "push: {}", last_error());
            pushed_from += BLOCK;
        }
        while let Some(frame) = receiver.audio().try_recv() {
            heard += frame.sample_frames as usize;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        heard >= 3000,
        "only {heard} sample frames arrived with no picture ever submitted"
    );

    // SAFETY: freeing each handle this test opened, exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// OBS-17: the sound alone needs somewhere to send it, and says so.
#[test]
fn an_audio_only_sender_with_no_audio_destination_is_refused_by_name() {
    let port = free_ports(4);
    let plan = Plan::on(port);
    let mut config = plan.config();
    config.audio_only = 1;
    let engine = lunalux_engine_new();
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_ERR_CONFIG
    );
    assert!(sender.is_null());
    assert!(
        last_error().contains("audio_destination"),
        "{}",
        last_error()
    );
    // SAFETY: freeing the engine this test made, exactly once.
    unsafe { lunalux_engine_free(engine) };
}

/// LAT-03: a take the sender does not know is refused by name, as a
/// frame shape it does not know is.
#[test]
fn an_unknown_take_is_refused_by_name() {
    let port = free_ports(4);
    let plan = Plan::on(port);
    let mut config = plan.config();
    config.take = 7;
    let engine = lunalux_engine_new();
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_ERR_CONFIG
    );
    assert!(sender.is_null());
    let why = last_error();
    assert!(why.contains("take") && why.contains("live"), "{why}");
    // SAFETY: freeing the engine this test made, exactly once.
    unsafe { lunalux_engine_free(engine) };
}

/// Frames submitted two at a time, one pair a slot or so, against a sender
/// taking `take`; what the sender says it did with them.
fn pairs_against(take: u32) -> LlSenderStats {
    let port = free_ports(4);
    let plan = Plan::on(port);
    let mut config = plan.config();
    config.take = take;
    let engine = lunalux_engine_new();
    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK,
        "open: {}",
        last_error()
    );
    // Something on the RTCP port, so this sender's own Sender Reports are
    // not answered with ICMP (the video test's reason).
    let _sink = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + 1)).ok();

    let mut number = 0u64;
    for _ in 0..24 {
        for _ in 0..2 {
            if send_one(sender, number) {
                number += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    std::thread::sleep(Duration::from_millis(50));
    let mut stats = LlSenderStats::default();
    // SAFETY: a live handle and writable storage.
    assert_eq!(unsafe { lunalux_sender_stats(sender, &mut stats) }, LL_OK);
    // SAFETY: live handles, each freed exactly once.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
    println!(
        "take {take}: {} submitted, {} sent, {} superseded, {} evicted, {} slots skipped",
        stats.frames_submitted,
        stats.frames_sent,
        stats.frames_superseded,
        stats.frames_dropped_queue_full,
        stats.slots_skipped
    );
    stats
}

/// LAT-03: a live take sends the newest frame it has and counts the older
/// one it passed over; a queued take sends every frame and never does.
#[test]
fn a_live_take_sends_the_newest_and_counts_what_it_passes_over() {
    let live = pairs_against(LL_TAKE_LIVE);
    assert!(
        live.frames_superseded >= 8,
        "two frames waiting at most takes, the older passed over: {live:?}"
    );
    assert_eq!(
        live.frames_sent + live.frames_superseded + live.frames_dropped_queue_full,
        live.frames_submitted,
        "every frame is sent or counted: {live:?}"
    );

    let queued = pairs_against(LL_TAKE_QUEUED);
    assert_eq!(queued.frames_superseded, 0, "{queued:?}");
}

fn loopback_name() -> CString {
    CString::new(if cfg!(target_os = "macos") {
        "lo0"
    } else {
        "lo"
    })
    .unwrap()
}

/// OBS-18: a host that asks for large packets gets a description that
/// declares them (`MAXUDP` is the UDP datagram, header included), and one
/// that asks for nothing gets the standard size, with no `MAXUDP` at all.
#[test]
fn large_packets_are_declared_and_the_default_is_standard() {
    let plan = Plan::on(free_ports(2));
    let lo = loopback_name();
    let describe = |budget: u32| {
        let mut config = plan.config();
        config.interface = lo.as_ptr();
        config.payload_budget = budget;
        // SAFETY: one readable config whose strings outlive the call.
        let sdp = unsafe { lunalux_sender_describe(ptr::null(), &config, LlEssence::All) };
        assert!(!sdp.is_null(), "describe: {}", last_error());
        // SAFETY: the string this library just returned, not yet freed.
        let text = unsafe { CStr::from_ptr(sdp) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: freeing the string this library returned, exactly once.
        unsafe { lunalux_string_free(sdp) };
        text
    };
    assert!(!describe(0).contains("MAXUDP"));
    assert!(describe(8000).contains("MAXUDP=8020"));
}

/// OBS-18: a budget the media interface cannot carry is refused, with both
/// numbers, before a socket is opened.
#[test]
fn a_budget_beyond_the_interface_mtu_is_refused_with_both_numbers() {
    let plan = Plan::on(free_ports(2));
    let lo = loopback_name();
    let mut config = plan.config();
    config.interface = lo.as_ptr();
    config.payload_budget = 100_000;
    // SAFETY: one readable config whose strings outlive the call.
    let sdp = unsafe { lunalux_sender_describe(ptr::null(), &config, LlEssence::All) };
    assert!(sdp.is_null());
    let error = last_error();
    assert!(error.contains("100000") && error.contains("MTU"), "{error}");
}

/// What one flow's datagrams said, in arrival order: each one's RTP
/// sequence number and the port it left from.
type Heard = std::sync::Arc<std::sync::Mutex<Vec<(u16, u16)>>>;

/// Listen on `port` until `stop`, noting every datagram's sequence number
/// and source port.
fn listen(
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (Heard, std::thread::JoinHandle<()>) {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("bind");
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .expect("a read timeout");
    let heard: Heard = Default::default();
    let into = std::sync::Arc::clone(&heard);
    let thread = std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok((len, from)) = socket.recv_from(&mut buf) {
                if len >= 12 {
                    let sequence = u16::from_be_bytes([buf[2], buf[3]]);
                    into.lock().unwrap().push((sequence, from.port()));
                }
            }
        }
    });
    (heard, thread)
}

/// Run `sender` for `frames` frames at about the frame rate, then finish it
/// and return where it left off (`out` true) or free it through finish's
/// null path.
fn run_and_finish(sender: *mut LlSender, frames: u64, out: bool) -> LlSenderContinuity {
    for number in 0..frames {
        send_one(sender, number);
        std::thread::sleep(Duration::from_millis(17));
    }
    let mut ended = LlSenderContinuity::default();
    // SAFETY: a live handle, finished exactly once; `ended` is writable.
    unsafe { lunalux_sender_finish(sender, if out { &mut ended } else { ptr::null_mut() }) };
    ended
}

/// OBS-22: a sender restarted with `continue_from` goes on from where the
/// first left off — each flow's sequence number runs on by one, and each
/// leaves from the port it had — so a receiver routed to the stream counts
/// no loss across the restart (OBS-21 found the sequence starting again at
/// the same value, and a new port, every time).
#[test]
fn a_restarted_sender_goes_on_from_where_the_last_left_off() {
    let port = free_ports(4);
    let plan = Plan::on(port).with_audio(port);
    let mut config = plan.config();
    // Small frames: a few dozen packets each, so the listener misses none.
    config.width = 128;
    config.height = 72;
    let engine = lunalux_engine_new();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (video, video_thread) = listen(port, std::sync::Arc::clone(&stop));
    let (audio, audio_thread) = listen(port + 2, std::sync::Arc::clone(&stop));

    let mut first: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut first) },
        LL_OK,
        "open: {}",
        last_error()
    );
    let ended = run_and_finish(first, 6, true);
    std::thread::sleep(Duration::from_millis(50));
    let (video_before, audio_before) = (video.lock().unwrap().len(), audio.lock().unwrap().len());
    assert!(
        video_before > 0 && audio_before > 0,
        "the first sender sent"
    );
    let (last_video, video_port) = video.lock().unwrap()[video_before - 1];
    let (last_audio, audio_port) = audio.lock().unwrap()[audio_before - 1];
    assert_eq!(ended.video, 1);
    assert_eq!(ended.audio, 1);
    assert_eq!(ended.video_next_sequence as u16, last_video.wrapping_add(1));
    assert_eq!(ended.audio_next_sequence, last_audio.wrapping_add(1));
    assert_eq!(ended.video_source_port, video_port);
    assert_eq!(ended.audio_source_port, audio_port);

    config.continue_from = &ended;
    let mut second: *mut LlSender = ptr::null_mut();
    // SAFETY: as above; `ended` outlives the call.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut second) },
        LL_OK,
        "open again: {}",
        last_error()
    );
    run_and_finish(second, 6, false);
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    video_thread.join().unwrap();
    audio_thread.join().unwrap();

    let video = video.lock().unwrap();
    let audio = audio.lock().unwrap();
    assert!(
        video.len() > video_before && audio.len() > audio_before,
        "the second sent"
    );
    assert_eq!(
        video[video_before],
        (last_video.wrapping_add(1), video_port),
        "the picture runs on from the same port"
    );
    assert_eq!(
        audio[audio_before],
        (last_audio.wrapping_add(1), audio_port),
        "the sound runs on from the same port"
    );
    // And no step anywhere in either flow: the whole run is one sequence.
    for flow in [&*video, &*audio] {
        for pair in flow.windows(2) {
            assert_eq!(pair[1].0, pair[0].0.wrapping_add(1), "{pair:?}");
        }
    }
    // SAFETY: freeing the engine this test opened, exactly once.
    unsafe { lunalux_engine_free(engine) };
}

/// A port somebody else has taken since is no reason to refuse the stream:
/// the sequence still runs on, from whichever port is free.
#[test]
fn a_taken_source_port_is_given_up_and_the_sequence_still_runs_on() {
    let port = free_ports(4);
    let plan = Plan::on(port);
    let mut config = plan.config();
    config.width = 128;
    config.height = 72;
    let squatter = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).expect("bind");
    let taken = squatter.local_addr().expect("an address").port();
    let from = LlSenderContinuity {
        video: 1,
        video_next_sequence: 0x0001_FFFE,
        video_source_port: taken,
        ..LlSenderContinuity::default()
    };
    config.continue_from = &from;
    let engine = lunalux_engine_new();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (video, video_thread) = listen(port, std::sync::Arc::clone(&stop));

    let mut sender: *mut LlSender = ptr::null_mut();
    // SAFETY: a live engine, one readable config, writable storage.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut sender) },
        LL_OK,
        "open: {}",
        last_error()
    );
    let ended = run_and_finish(sender, 3, true);
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    video_thread.join().unwrap();

    let video = video.lock().unwrap();
    assert!(!video.is_empty(), "it sent");
    assert_eq!(video[0].0, 0xFFFE, "the sequence ran on");
    assert_ne!(video[0].1, taken, "from another port");
    assert_eq!(ended.video_source_port, video[0].1);
    assert_eq!(ended.audio, 0, "no sound, so nothing said about one");
    assert!(
        ended.video_next_sequence > 0x0001_FFFE,
        "the extended sequence carries past the wrap"
    );
    drop(squatter);
    // SAFETY: freeing the engine this test opened, exactly once.
    unsafe { lunalux_engine_free(engine) };
}
