//! The compressed halves of the C ABI (OBS-10), driven end to end over a
//! real socket the way a C host drives them.
//!
//! A sender opened through the ABI **with a codec named**, frames filled
//! into the same wire-native buffers an uncompressed sender hands out,
//! ST 2110-22 on loopback, and a receiver opened through the ABI from the
//! sender's own description — decoded and handed back as the same
//! pgroups. Nothing Rust-side stands between the two halves.
//!
//! The codec is `lunalux-codec-null`, an identity codec built as a real
//! dylib and loaded through the real loader from a directory this test
//! makes, exactly as a host's codec directory would be read. Because it
//! compresses nothing, the strongest assertion is available: what comes
//! out is byte-identical to what went in. No GPU and no real codec is
//! needed; `lunalux-codec-pyrowave`'s own tests are where the real one is
//! held to its quality floor.
//!
//! About a second on loopback. No hardware.

use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use lunalux_ffi::*;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;

/// A ceiling, not a duration: every test stops the moment it has what it
/// needs.
const PATIENCE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

fn last_error() -> String {
    // SAFETY: this thread's error slot, copied before any other call.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// Take ownership of a string this library returned.
fn owned(text: *mut std::ffi::c_char) -> String {
    assert!(!text.is_null(), "expected a string: {}", last_error());
    // SAFETY: a string this library returned, read and then freed once.
    let copy = unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: as above — the matching free, exactly once.
    unsafe { lunalux_string_free(text) };
    copy
}

fn free_port_pair() -> u16 {
    for _ in 0..64 {
        let probe =
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
        let port = probe.local_addr().expect("probe has an address").port();
        drop(probe);
        if port < u16::MAX - 3
            && (0..4)
                .all(|n| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + n)).is_ok())
        {
            return port;
        }
    }
    panic!("no run of free ports on this host");
}

/// The null codec's dylib, found beside this test binary where cargo built
/// it as a dev-dependency.
fn null_codec_path() -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!(
        "liblunalux_codec_null.{}",
        if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        }
    );
    for _ in 0..3 {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// A codec directory holding the null codec, removed when dropped — what a
/// host's `~/Library/Application Support/LunaLux/codecs` would be.
struct CodecDir {
    path: PathBuf,
    text: CString,
}

impl CodecDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "lunalux-ffi-codecs-{tag}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("a scratch codec directory");
        let file = null_codec_path();
        std::fs::copy(&file, path.join(file.file_name().expect("a file name")))
            .expect("the null codec copies");
        let text = CString::new(path.display().to_string()).expect("no interior NUL");
        Self { path, text }
    }

    fn empty(tag: &str) -> Self {
        let dir = Self::new(tag);
        for entry in std::fs::read_dir(&dir.path).expect("readable") {
            std::fs::remove_file(entry.expect("an entry").path()).expect("removable");
        }
        dir
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The strings behind a config, kept alive together, as a C caller's are.
struct Plan {
    destination: CString,
    audio_destination: Option<CString>,
    name: CString,
    codec: CString,
    codec_dir: CString,
}

impl Plan {
    fn compressed(port: u16, codec: &str, dir: &CodecDir) -> Plan {
        Plan {
            destination: CString::new(format!("127.0.0.1:{port}")).expect("no NUL"),
            audio_destination: None,
            name: CString::new("c-abi-codec").expect("no NUL"),
            codec: CString::new(codec).expect("no NUL"),
            codec_dir: dir.text.clone(),
        }
    }

    fn with_audio(mut self, port: u16) -> Plan {
        self.audio_destination =
            Some(CString::new(format!("127.0.0.1:{}", port + 2)).expect("no NUL"));
        self
    }

    fn config(&self) -> LlSenderConfig {
        LlSenderConfig {
            name: self.name.as_ptr(),
            destination: self.destination.as_ptr(),
            interface: ptr::null(),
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
            codec: self.codec.as_ptr(),
            codec_dir: self.codec_dir.as_ptr(),
            bpp_x1000: 0,
        }
    }
}

fn open_sender(engine: *mut LlEngine, plan: &Plan) -> Result<*mut LlSender, (i32, String)> {
    let config = plan.config();
    let mut sender = ptr::null_mut();
    // SAFETY: a live engine, a config whose strings outlive the call, and
    // storage for one pointer.
    let code = unsafe { lunalux_sender_open(engine, &config, &mut sender) };
    if code == LL_OK {
        Ok(sender)
    } else {
        assert!(sender.is_null(), "a failed open leaves no handle");
        Err((code, last_error()))
    }
}

fn open_receiver(
    engine: *mut LlEngine,
    sdp: &str,
    dir: &CodecDir,
) -> Result<*mut LlReceiver, (i32, String)> {
    let sdp = CString::new(sdp).expect("no NUL");
    let mut receiver = ptr::null_mut();
    // SAFETY: a live engine, NUL-terminated strings, storage for a pointer.
    let code = unsafe {
        lunalux_receiver_open_sdp_with_codecs(
            engine,
            sdp.as_ptr(),
            ptr::null(),
            dir.text.as_ptr(),
            &mut receiver,
        )
    };
    if code == LL_OK {
        Ok(receiver)
    } else {
        assert!(receiver.is_null(), "a failed open leaves no handle");
        Err((code, last_error()))
    }
}

fn sender_sdp(sender: *const LlSender, essence: LlEssence) -> String {
    // SAFETY: a live handle.
    owned(unsafe { lunalux_sender_sdp(sender, essence) })
}

/// Deterministic, non-uniform bytes: any pattern is a valid set of 10-bit
/// samples, and a non-uniform one catches a plane or a chroma sample put
/// back in the wrong place, which a flat fill would not.
fn fill(buf: &mut [u8], number: u64) {
    let mut state = number.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for byte in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
}

/// Fill a frame and submit it. `false` is backpressure, not failure.
fn send_one(sender: *mut LlSender, number: u64) -> bool {
    let mut frame = LlSenderFrame {
        data: ptr::null_mut(),
        len: 0,
        row_bytes: 0,
        token: ptr::null_mut(),
    };
    // SAFETY: a live handle and storage for one frame.
    let code = unsafe { lunalux_sender_acquire(sender, &mut frame) };
    if code == LL_AGAIN {
        return false;
    }
    assert_eq!(code, LL_OK, "acquire: {}", last_error());
    // SAFETY: the window just handed out, valid until the submit.
    fill(
        unsafe { std::slice::from_raw_parts_mut(frame.data, frame.len) },
        number,
    );
    // SAFETY: a frame this library filled, submitted exactly once.
    let code = unsafe { lunalux_sender_submit(sender, &mut frame) };
    assert!(
        code == LL_OK || code == LL_AGAIN,
        "submit: {}",
        last_error()
    );
    true
}

/// Take one frame, if one is waiting, as a copy of its bytes.
fn take(receiver: *mut LlReceiver) -> Option<Vec<u8>> {
    let mut frame = LlVideoFrame {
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
    };
    // SAFETY: a live handle and storage for one frame; `skipped` may be null.
    let code = unsafe { lunalux_receiver_try_recv_latest(receiver, &mut frame, ptr::null_mut()) };
    if code == LL_AGAIN {
        return None;
    }
    assert_eq!(code, LL_OK, "try_recv_latest: {}", last_error());
    // SAFETY: the frame's window, valid until the release below.
    let bytes = unsafe { std::slice::from_raw_parts(frame.data, frame.len) }.to_vec();
    let whole = frame.incomplete == 0;
    // SAFETY: released exactly once.
    unsafe { lunalux_video_frame_release(&mut frame) };
    whole.then_some(bytes)
}

// ---------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------

/// **The acceptance of the FFI half.** A compressed sender and a
/// compressed receiver, both opened through the C ABI, and a frame that
/// goes in as pgroups coming out as the same pgroups — through the unpack
/// to planar, the codec both ways, and the pack back.
#[test]
fn a_frame_crosses_st2110_22_through_both_halves_of_the_abi_unchanged() {
    let dir = CodecDir::new("loop");
    let port = free_port_pair();
    let engine = lunalux_engine_new();
    assert!(!engine.is_null());

    let plan = Plan::compressed(port, "null", &dir);
    let sender = open_sender(engine, &plan).unwrap_or_else(|(code, e)| panic!("{code}: {e}"));
    let mut info = std::mem::MaybeUninit::<LlSenderInfo>::uninit();
    // SAFETY: a live handle and storage for one info.
    assert_eq!(
        unsafe { lunalux_sender_info(sender, info.as_mut_ptr()) },
        LL_OK
    );
    // SAFETY: filled by the LL_OK above.
    let info = unsafe { info.assume_init() };
    assert_eq!(info.compressed, 1, "{info:?}");
    assert_eq!(info.frame_bytes, (WIDTH as usize / 2) * 5 * HEIGHT as usize);

    let sdp = sender_sdp(sender, LlEssence::All);
    assert!(sdp.contains("lunalux-null/90000"), "{sdp}");
    assert!(sdp.contains("ST2110-22"), "{sdp}");

    let receiver = open_receiver(engine, &sdp, &dir).unwrap_or_else(|(c, e)| panic!("{c}: {e}"));
    let mut stream = std::mem::MaybeUninit::<LlStreamInfo>::uninit();
    // SAFETY: a live handle and storage for one info.
    assert_eq!(
        unsafe { lunalux_receiver_info(receiver, stream.as_mut_ptr()) },
        LL_OK
    );
    // SAFETY: filled by the LL_OK above.
    let stream = unsafe { stream.assume_init() };
    assert_eq!(stream.compressed, 1);
    assert_eq!((stream.width, stream.height), (WIDTH, HEIGHT));
    // SAFETY: a live handle.
    let essence = owned(unsafe { lunalux_receiver_essence(receiver) });
    assert!(essence.starts_with("ST 2110-22, decoded by"), "{essence}");
    assert!(essence.contains("null"), "{essence}");

    // Send the same picture until a whole one comes back, then compare.
    let mut expected = vec![0u8; info.frame_bytes];
    fill(&mut expected, 7);
    let deadline = Instant::now() + PATIENCE;
    let mut matched = false;
    while Instant::now() < deadline && !matched {
        send_one(sender, 7);
        std::thread::sleep(Duration::from_millis(16));
        while let Some(bytes) = take(receiver) {
            assert_eq!(bytes.len(), expected.len());
            if let Some(at) = bytes.iter().zip(&expected).position(|(a, b)| a != b) {
                panic!(
                    "the decoded frame differs at byte {at}: {:#04x} against {:#04x}",
                    bytes[at], expected[at]
                );
            }
            matched = true;
        }
    }
    assert!(matched, "no whole frame arrived within {PATIENCE:?}");

    // The cost is reported, on both sides. The transmit path's own count
    // is mirrored once a frame, after that frame is queued — so it trails
    // the pacer by a frame, and a few more frames make it visible.
    let mut tx = LlSenderStats::default();
    let deadline = Instant::now() + PATIENCE;
    loop {
        // SAFETY: a live handle and storage for one stats.
        assert_eq!(unsafe { lunalux_sender_stats(sender, &mut tx) }, LL_OK);
        if tx.packets_sent > 0 || Instant::now() > deadline {
            break;
        }
        send_one(sender, 8);
        std::thread::sleep(Duration::from_millis(16));
    }
    assert_eq!(tx.compressed, 1);
    assert!(tx.frames_sent > 0 && tx.packets_sent > 0, "{tx:?}");
    assert!(tx.encode_mean_ns > 0, "{tx:?}");
    assert!(
        tx.unpack_mean_ns > 0,
        "a packed producer is unpacked: {tx:?}"
    );
    let mut rx = LlReceiverStats::default();
    // SAFETY: as above.
    assert_eq!(unsafe { lunalux_receiver_stats(receiver, &mut rx) }, LL_OK);
    assert_eq!(rx.compressed, 1);
    assert!(rx.decode_mean_ns > 0 && rx.frames_completed > 0, "{rx:?}");

    // The interval figure is there, and resets.
    let mut interval = LlCodecInterval::default();
    // SAFETY: a live handle and storage for one interval.
    assert_eq!(
        unsafe { lunalux_sender_take_interval(sender, &mut interval) },
        LL_OK
    );
    assert!(interval.frames > 0 && interval.mean_ns > 0, "{interval:?}");
    assert!(
        interval.unpack_mean_ns > 0,
        "a packed producer's unpack: {interval:?}"
    );
    // SAFETY: as above.
    assert_eq!(
        unsafe { lunalux_sender_take_interval(sender, &mut interval) },
        LL_OK
    );
    assert_eq!(interval.frames, 0, "a second take starts a fresh interval");

    // SAFETY: each handle freed once, the engine last.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// A compressed programme with sound: one description with two media
/// sections, the picture `video/<codec>` and the sound L24, **on one
/// timeline** — both `mediaclk:direct=0` against the same clock, which is
/// what lets a receiver pair them — and each essence cut out as a complete
/// file for NMOS's two senders. The prediction and the running file agree.
#[test]
fn a_compressed_programme_describes_its_sound_beside_it_on_one_clock() {
    let dir = CodecDir::new("audio");
    let port = free_port_pair();
    let engine = lunalux_engine_new();
    let plan = Plan::compressed(port, "lunalux-null", &dir).with_audio(port);

    // The prediction, before anything is open.
    let config = plan.config();
    // SAFETY: a live engine and a config whose strings outlive the call.
    let predicted = owned(unsafe { lunalux_sender_describe(engine, &config, LlEssence::All) });

    let sender = open_sender(engine, &plan).unwrap_or_else(|(c, e)| panic!("{c}: {e}"));
    let running = sender_sdp(sender, LlEssence::All);
    for sdp in [&predicted, &running] {
        assert!(sdp.contains("m=video"), "{sdp}");
        assert!(sdp.contains("m=audio"), "{sdp}");
        assert!(sdp.contains("lunalux-null/90000"), "{sdp}");
        assert!(sdp.contains("L24/48000"), "{sdp}");
        assert_eq!(sdp.matches("a=mediaclk:direct=0").count(), 2, "{sdp}");
        let clocks: Vec<&str> = sdp
            .lines()
            .filter(|line| line.starts_with("a=ts-refclk:"))
            .collect();
        assert_eq!(clocks.len(), 2, "{sdp}");
        assert_eq!(clocks[0], clocks[1], "one clock for both essences: {sdp}");
    }
    // Everything but the origin address, which only a running sender knows.
    let without_origin = |sdp: &str| -> Vec<String> {
        sdp.lines()
            .filter(|l| !l.starts_with("o=") && !l.starts_with("a=source-filter"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(without_origin(&predicted), without_origin(&running));

    let video = sender_sdp(sender, LlEssence::Video);
    assert!(
        video.contains("lunalux-null/90000") && !video.contains("m=audio"),
        "{video}"
    );
    let audio = sender_sdp(sender, LlEssence::Audio);
    assert!(
        audio.contains("L24/48000") && !audio.contains("m=video"),
        "{audio}"
    );

    let mut info = std::mem::MaybeUninit::<LlSenderInfo>::uninit();
    // SAFETY: a live handle and storage for one info.
    assert_eq!(
        unsafe { lunalux_sender_info(sender, info.as_mut_ptr()) },
        LL_OK
    );
    // SAFETY: filled by the LL_OK above.
    let info = unsafe { info.assume_init() };
    assert_eq!(info.audio_channels, 2);
    let block = vec![0.25f32; 48 * 2];
    // SAFETY: a live handle and 48 × 2 readable floats.
    assert_eq!(
        unsafe { lunalux_sender_audio_push(sender, block.as_ptr(), 48) },
        LL_OK,
        "{}",
        last_error()
    );

    // SAFETY: freed once each.
    unsafe {
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// Every refusal the compressed halves can make, each by name.
#[test]
fn every_compressed_refusal_says_what_and_where() {
    let dir = CodecDir::new("refusals");
    let empty = CodecDir::empty("none");
    let port = free_port_pair();
    let engine = lunalux_engine_new();

    // No plugin answers to the name: the directory and what did load.
    let (code, why) =
        open_sender(engine, &Plan::compressed(port, "nosuch", &dir)).expect_err("no such codec");
    assert_eq!(code, LL_ERR_CODEC, "{why}");
    assert!(why.contains("nosuch"), "{why}");
    assert!(why.contains(&dir.path().display().to_string()), "{why}");
    assert!(why.contains("Loaded there: null"), "{why}");

    // An uncompressed sender, for the refusals that need one to exist.
    let raw = Plan {
        codec: CString::new("raw").expect("no NUL"),
        ..Plan::compressed(port, "null", &dir)
    };
    let raw_sender = open_sender(engine, &raw).unwrap_or_else(|(c, e)| panic!("{c}: {e}"));
    let mut interval = LlCodecInterval::default();
    // SAFETY: a live handle and storage for one interval.
    let code = unsafe { lunalux_sender_take_interval(raw_sender, &mut interval) };
    assert_eq!(
        code, LL_ERR_CONFIG,
        "an uncompressed sender encodes nothing"
    );
    let raw_sdp = sender_sdp(raw_sender, LlEssence::All);
    assert!(
        raw_sdp.contains("raw/90000"),
        "`raw` is uncompressed: {raw_sdp}"
    );
    // SAFETY: freed once.
    unsafe { lunalux_sender_free(raw_sender) };

    // A compressed description offered to the uncompressed door: refused
    // by name, with the door to use — never depacketized as pixels.
    let coded_sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=coded\r\nt=0 0\r\n\
         m=video {port} RTP/AVP 97\r\nc=IN IP4 127.0.0.1\r\n\
         a=rtpmap:97 lunalux-null/90000\r\n\
         a=fmtp:97 sampling=YCbCr-4:4:4; depth=10; width={WIDTH}; height={HEIGHT}; \
         exactframerate=60\r\n"
    );
    let text = CString::new(coded_sdp.clone()).expect("no NUL");
    let mut receiver = ptr::null_mut();
    // SAFETY: a live engine, NUL-terminated strings, storage for a pointer.
    let code =
        unsafe { lunalux_receiver_open_sdp(engine, text.as_ptr(), ptr::null(), &mut receiver) };
    let why = last_error();
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(receiver.is_null());
    assert!(
        why.contains("lunalux_receiver_open_sdp_with_codecs"),
        "{why}"
    );

    // A depth no compressed receive path takes: named, before any codec.
    let deep = coded_sdp.replace("depth=10", "depth=16");
    let (code, why) = open_receiver(engine, &deep, &dir).expect_err("depth 16");
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(why.contains("depth"), "{why}");

    // A codec directory with nothing in it: which subtype, where, and that
    // nothing loaded.
    let (code, why) = open_receiver(engine, &coded_sdp, &empty).expect_err("no decoder");
    assert_eq!(code, LL_ERR_CODEC, "{why}");
    assert!(why.contains("lunalux-null"), "{why}");
    assert!(why.contains("Nothing loaded there"), "{why}");

    // SAFETY: freed once.
    unsafe { lunalux_engine_free(engine) };
}

/// The picker's list: the null codec, both directions, and a directory
/// that is not there said as a `skipped` line rather than an error.
#[test]
fn the_codec_list_names_what_loaded_and_what_did_not() {
    let dir = CodecDir::new("list");
    // SAFETY: a NUL-terminated directory.
    let listed = owned(unsafe { lunalux_codec_list(dir.text.as_ptr()) });
    let null: Vec<&str> = listed
        .lines()
        .find(|line| line.starts_with("codec\tnull\t"))
        .unwrap_or_else(|| panic!("no null codec line in {listed:?}"))
        .split('\t')
        .collect();
    assert_eq!(null.len(), 6, "{null:?}");
    assert_eq!(&null[..5], ["codec", "null", "lunalux-null", "1", "1"]);

    let missing = CString::new(dir.path().join("not-here").display().to_string()).expect("NUL");
    // SAFETY: a NUL-terminated directory.
    let listed = owned(unsafe { lunalux_codec_list(missing.as_ptr()) });
    assert!(listed.starts_with("skipped\t\t\t\t\t"), "{listed:?}");
    assert!(listed.contains("no codec directory"), "{listed:?}");
}
