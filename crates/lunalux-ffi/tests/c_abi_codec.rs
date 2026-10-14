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
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use lunalux_ffi::*;
use lunalux_ports::free_ports;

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
/// host's own codec directory would be.
struct CodecDir {
    path: PathBuf,
    text: CString,
}

static NEXT_CODEC_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl CodecDir {
    fn new(tag: &str) -> Self {
        // A per-process counter, not the clock: an Instant's own elapsed time
        // is ~0, so two tests starting together got one directory and
        // the first to finish deleted the other's codec (TEST-03).
        let path = std::env::temp_dir().join(format!(
            "lunalux-ffi-codecs-{tag}-{}-{}",
            std::process::id(),
            NEXT_CODEC_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
    frames: u32,
}

impl Plan {
    fn compressed(port: u16, codec: &str, dir: &CodecDir) -> Plan {
        Plan {
            destination: CString::new(format!("127.0.0.1:{port}")).expect("no NUL"),
            audio_destination: None,
            name: CString::new("c-abi-codec").expect("no NUL"),
            codec: CString::new(codec).expect("no NUL"),
            codec_dir: dir.text.clone(),
            frames: LL_FRAMES_PGROUPS,
        }
    }

    /// The same sender, taking planar 4:4:4 frames (OBS-11).
    fn planar(mut self) -> Plan {
        self.frames = LL_FRAMES_PLANAR_444;
        self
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
            frames: self.frames,
            frame_queue_frames: 0,
            audio_ring_ms: 0,
            audio_only: 0,
            payload_budget: 0,
            take: 0,
            continue_from: std::ptr::null(),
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
    let port = free_ports(4);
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
    // LAT-02: what the sender's thread saw when it took each frame crosses
    // too. Every frame sent was taken, ahead of its slot, after some time
    // in the queue — the queue's own stamp, so never zero.
    assert!(tx.frames_taken >= tx.frames_sent, "{tx:?}");
    assert!(tx.lead_mean_ns > 0, "{tx:?}");
    assert!(tx.queue_wait_mean_ns > 0, "{tx:?}");
    let mut rx = LlReceiverStats::default();
    // SAFETY: as above.
    assert_eq!(unsafe { lunalux_receiver_stats(receiver, &mut rx) }, LL_OK);
    assert_eq!(rx.compressed, 1);
    assert!(rx.decode_mean_ns > 0 && rx.frames_completed > 0, "{rx:?}");
    // LAT-02: a compressed frame's time after it closes is the decoder's
    // wait and work; the uncompressed arrival-to-delivery figure is not
    // claimed for it.
    assert!(rx.decode_wait_mean_ns > 0, "{rx:?}");
    assert_eq!(rx.latency_mean_ns, 0, "{rx:?}");

    // LAT-02: the engine's clock, read twice, runs forwards — the reading a
    // host puts a frame's `arrival_ns` on its own clock with.
    let (mut before, mut after) = (0i64, 0i64);
    // SAFETY: a live engine and storage for one reading, twice.
    assert_eq!(unsafe { lunalux_engine_now_ns(engine, &mut before) }, LL_OK);
    std::thread::sleep(Duration::from_millis(2));
    // SAFETY: as above.
    assert_eq!(unsafe { lunalux_engine_now_ns(engine, &mut after) }, LL_OK);
    assert!(after - before >= 2_000_000, "{before} then {after}");
    // SAFETY: a null engine is refused by name, not dereferenced.
    assert_eq!(
        unsafe { lunalux_engine_now_ns(std::ptr::null(), &mut after) },
        LL_ERR_NULL_ARG
    );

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
    let port = free_ports(4);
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
    let port = free_ports(4);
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

// ---------------------------------------------------------------------
// The planar door (OBS-11)
// ---------------------------------------------------------------------

/// The 10-bit luma value a planar test frame carries at `(x, y)`. Distinct
/// along a row and down a column, and never a flat field, so a plane swap,
/// a stride error or an off-by-one row is a mismatch rather than a
/// plausible picture.
fn luma(x: u32, y: u32, number: u32) -> u16 {
    (64 + (x * 3 + y * 7 + number * 11) % 876) as u16
}

/// What one fill writes: the frame number, and whether to decline instead.
struct Painter {
    number: u32,
    decline_with: i32,
    calls: u32,
    /// The frame the last call was lent, as the host saw it.
    seen: Option<(u32, u32, [usize; 3], [usize; 3])>,
}

/// A host's fill function, as C would write it: every sample of every row,
/// at the strides it was given, at the codec boundary's full-range scaling
/// (`c << 6 | c >> 4`).
unsafe extern "C" fn paint(user: *mut std::ffi::c_void, frame: *const LlPlanarFrame) -> i32 {
    // SAFETY: `user` is the `Painter` the test passed; `frame` is the one
    // this call is lent, valid until it returns.
    let (painter, frame) = unsafe { (&mut *user.cast::<Painter>(), &*frame) };
    painter.calls += 1;
    painter.seen = Some((frame.width, frame.height, frame.strides, frame.lens));
    if painter.decline_with != LL_OK {
        return painter.decline_with;
    }
    for plane in 0..3 {
        for y in 0..frame.height {
            // SAFETY: row `y` of plane `plane` is inside `lens[plane]`,
            // which the test checks against the strides below.
            let row = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.planes[plane]
                        .add(y as usize * frame.strides[plane])
                        .cast::<u16>(),
                    frame.width as usize,
                )
            };
            for (x, sample) in row.iter_mut().enumerate() {
                let c = match plane {
                    0 => luma(x as u32, y, painter.number),
                    // Chroma paired, so a 4:2:2 view of it is unambiguous
                    // whichever of the two a downsample takes.
                    1 => 256 + ((x as u16 / 2) % 256),
                    _ => 768 - ((x as u16 / 2) % 256),
                };
                *sample = c << 6 | c >> 4;
            }
        }
    }
    LL_OK
}

fn fill_planar(sender: *mut LlSender, painter: &mut Painter) -> i32 {
    // SAFETY: a live handle, and a fill function that is safe to call with
    // this painter on this thread.
    unsafe { lunalux_sender_fill_planar(sender, Some(paint), (painter as *mut Painter).cast()) }
}

fn sender_info(sender: *const LlSender) -> LlSenderInfo {
    let mut info = std::mem::MaybeUninit::<LlSenderInfo>::uninit();
    // SAFETY: a live handle and storage for one info.
    assert_eq!(
        unsafe { lunalux_sender_info(sender, info.as_mut_ptr()) },
        LL_OK
    );
    // SAFETY: filled by the LL_OK above.
    unsafe { info.assume_init() }
}

fn sender_stats(sender: *const LlSender) -> LlSenderStats {
    let mut stats = LlSenderStats::default();
    // SAFETY: a live handle and storage for one stats.
    assert_eq!(unsafe { lunalux_sender_stats(sender, &mut stats) }, LL_OK);
    stats
}

/// The luma of a received 4:2:2 10-bit frame, read out of its pixel
/// groups: five bytes, big-endian, Cb Y0 Cr Y1. Spelled out here rather
/// than borrowed from the engine, so the test and the code under test do
/// not share a mistake.
fn luma_of_pgroups(bytes: &[u8], width: u32, height: u32) -> Vec<u16> {
    let row_bytes = (width as usize / 2) * 5;
    let mut out = Vec::with_capacity((width * height) as usize);
    for y in 0..height as usize {
        for group in bytes[y * row_bytes..(y + 1) * row_bytes].chunks_exact(5) {
            let bits = group
                .iter()
                .fold(0u64, |acc, byte| acc << 8 | u64::from(*byte));
            out.push(((bits >> 20) & 0x3FF) as u16);
            out.push((bits & 0x3FF) as u16);
        }
    }
    out
}

/// **The acceptance of the planar door.** A compressed sender opened for
/// planar frames through the C ABI, filled by a C-shaped function, over
/// ST 2110-22 on loopback to a receiver opened from its own description —
/// and the luma that went in comes back exactly, with **no unpack** on
/// the way: the host's planes are what the codec read.
///
/// Luma only, as MV-02's `wall_round_trip` does it and for its reason: the
/// null codec is an identity codec and cannot reshape 4:4:4 chroma into
/// the receiver's 4:2:2, so its chroma is not a statement about this path.
/// Chroma through a real codec is the OBS acceptance's through-OBS
/// comparison.
#[test]
fn a_planar_frame_crosses_st2110_22_with_nothing_unpacked() {
    let dir = CodecDir::new("planar");
    let port = free_ports(4);
    let engine = lunalux_engine_new();
    assert!(!engine.is_null());

    let plan = Plan::compressed(port, "null", &dir).planar();
    let sender = open_sender(engine, &plan).unwrap_or_else(|(code, e)| panic!("{code}: {e}"));
    let info = sender_info(sender);
    assert_eq!((info.compressed, info.planar), (1, 1), "{info:?}");
    assert_eq!(
        (info.frame_bytes, info.row_bytes),
        (0, 0),
        "a planar sender has no pgroup buffer to describe: {info:?}"
    );
    // The surface path, asserted: 4:4:4 frames against a codec configured
    // 4:4:4 are exactly the condition `planar_stage` hands surfaces for.
    assert_eq!(
        info.surface_path,
        i32::from(cfg!(target_os = "macos")),
        "{info:?}"
    );

    // The description is the one a packed compressed sender gives: the
    // essence is what the codec produces, not what the host handed it.
    let sdp = sender_sdp(sender, LlEssence::All);
    assert!(sdp.contains("lunalux-null/90000"), "{sdp}");
    assert!(sdp.contains("sampling=YCbCr-4:4:4"), "{sdp}");

    let receiver = open_receiver(engine, &sdp, &dir).unwrap_or_else(|(c, e)| panic!("{c}: {e}"));

    let mut painter = Painter {
        number: 3,
        decline_with: LL_OK,
        calls: 0,
        seen: None,
    };
    let expected: Vec<u16> = (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| luma(x, y, 3)))
        .collect();
    let deadline = Instant::now() + PATIENCE;
    let mut matched = false;
    while Instant::now() < deadline && !matched {
        let code = fill_planar(sender, &mut painter);
        assert!(
            code == LL_OK || code == LL_AGAIN,
            "{code}: {}",
            last_error()
        );
        std::thread::sleep(Duration::from_millis(16));
        while let Some(bytes) = take(receiver) {
            let got = luma_of_pgroups(&bytes, WIDTH, HEIGHT);
            if let Some(at) = got.iter().zip(&expected).position(|(a, b)| a != b) {
                panic!(
                    "luma differs at sample {at} (x {}, y {}): {} against {}",
                    at as u32 % WIDTH,
                    at as u32 / WIDTH,
                    got[at],
                    expected[at]
                );
            }
            matched = true;
        }
    }
    assert!(matched, "no whole frame arrived within {PATIENCE:?}");

    // What the host was lent: the whole raster, every plane full size, at
    // strides at least a row of 16-bit samples and lengths that hold them.
    let (width, height, strides, lens) = painter.seen.expect("the fill was called");
    assert_eq!((width, height), (WIDTH, HEIGHT));
    for plane in 0..3 {
        assert!(strides[plane] >= WIDTH as usize * 2, "{strides:?}");
        assert!(lens[plane] >= strides[plane] * HEIGHT as usize, "{lens:?}");
    }

    // The point of the door, in the counters: frames encoded, and the
    // unpack pass the packed path pays never run.
    let deadline = Instant::now() + PATIENCE;
    let mut stats = sender_stats(sender);
    while stats.packets_sent == 0 && Instant::now() < deadline {
        fill_planar(sender, &mut painter);
        std::thread::sleep(Duration::from_millis(16));
        stats = sender_stats(sender);
    }
    assert!(stats.frames_sent > 0 && stats.packets_sent > 0, "{stats:?}");
    assert_eq!(
        stats.frames_submitted,
        u64::from(painter.calls),
        "every fill that returned zero was submitted: {stats:?}"
    );
    assert!(stats.encode_mean_ns > 0, "{stats:?}");
    assert_eq!(
        stats.unpack_mean_ns, 0,
        "a planar producer is never unpacked: {stats:?}"
    );
    let mut interval = LlCodecInterval::default();
    // SAFETY: a live handle and storage for one interval.
    assert_eq!(
        unsafe { lunalux_sender_take_interval(sender, &mut interval) },
        LL_OK
    );
    assert_eq!(interval.unpack_mean_ns, 0, "{interval:?}");

    // SAFETY: each handle freed once, the engine last.
    unsafe {
        lunalux_receiver_free(receiver);
        lunalux_sender_free(sender);
        lunalux_engine_free(engine);
    }
}

/// Every refusal the planar door can make, each by name — and a declined
/// fill that sends nothing and gives its frame back.
#[test]
fn the_planar_door_refuses_what_it_cannot_do_by_name() {
    let dir = CodecDir::new("planar-refusals");
    let port = free_ports(4);
    let engine = lunalux_engine_new();

    // Planar frames on an uncompressed sender: ST 2110-20 is pgroups, and
    // the engine does not convert on the host's behalf.
    let raw = Plan {
        codec: CString::new("raw").expect("no NUL"),
        ..Plan::compressed(port, "null", &dir).planar()
    };
    let (code, why) = open_sender(engine, &raw).expect_err("planar and uncompressed");
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(why.contains("compressed sender"), "{why}");
    // SAFETY: a config whose strings outlive the call; no engine needed.
    let described = unsafe { lunalux_sender_describe(ptr::null(), &raw.config(), LlEssence::All) };
    assert!(described.is_null(), "describe refuses it too");

    // A frame shape nobody has heard of.
    let mut odd = Plan::compressed(port, "null", &dir);
    odd.frames = 7;
    let (code, why) = open_sender(engine, &odd).expect_err("frames = 7");
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(why.contains("`frames` = 7"), "{why}");

    // The pgroup door on a planar sender, and the planar door on a pgroup
    // sender: each refused, naming the other, never an endless LL_AGAIN.
    let planar = open_sender(engine, &Plan::compressed(port, "null", &dir).planar())
        .unwrap_or_else(|(c, e)| panic!("{c}: {e}"));
    let mut frame = LlSenderFrame {
        data: ptr::null_mut(),
        len: 0,
        row_bytes: 0,
        token: ptr::null_mut(),
    };
    // SAFETY: a live handle and storage for one frame.
    let code = unsafe { lunalux_sender_acquire(planar, &mut frame) };
    let why = last_error();
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(why.contains("lunalux_sender_fill_planar"), "{why}");
    assert!(frame.token.is_null() && frame.data.is_null());

    // A null fill function.
    // SAFETY: a live handle; a null function is what is being refused.
    let code = unsafe { lunalux_sender_fill_planar(planar, None, ptr::null_mut()) };
    assert_eq!(code, LL_ERR_NULL_ARG, "{}", last_error());

    // A fill that declines: its code comes back as it is, nothing is
    // submitted, and the frame goes back to the pool — declining more
    // times than the pool has frames still reaches the fill every time.
    let mut painter = Painter {
        number: 0,
        decline_with: 42,
        calls: 0,
        seen: None,
    };
    for _ in 0..16 {
        assert_eq!(fill_planar(planar, &mut painter), 42);
    }
    assert_eq!(painter.calls, 16, "a declined frame is given back");
    assert_eq!(sender_stats(planar).frames_submitted, 0);
    // SAFETY: freed once.
    unsafe { lunalux_sender_free(planar) };

    let packed = open_sender(engine, &Plan::compressed(port, "null", &dir))
        .unwrap_or_else(|(c, e)| panic!("{c}: {e}"));
    painter.decline_with = LL_OK;
    let code = fill_planar(packed, &mut painter);
    let why = last_error();
    assert_eq!(code, LL_ERR_CONFIG, "{why}");
    assert!(why.contains("LL_FRAMES_PLANAR_444"), "{why}");
    assert_eq!(painter.calls, 16, "a refused door never calls the host");
    // SAFETY: freed once each, the engine last.
    unsafe {
        lunalux_sender_free(packed);
        lunalux_engine_free(engine);
    }
}

/// What one flow's datagrams said, in arrival order: each one's RTP
/// sequence number and the port it left from.
type Heard = std::sync::Arc<std::sync::Mutex<Vec<(u16, u16)>>>;

/// Every datagram's RTP sequence number and source port on `port`, until
/// `stop`.
fn listen(
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (Heard, std::thread::JoinHandle<()>) {
    let socket = std::net::UdpSocket::bind(("127.0.0.1", port)).expect("bind");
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
                    into.lock()
                        .unwrap()
                        .push((u16::from_be_bytes([buf[2], buf[3]]), from.port()));
                }
            }
        }
    });
    (heard, thread)
}

/// OBS-22: a compressed programme restarted with `continue_from` goes on
/// from where it left off — the picture's session and the sound's session
/// beside it, each its own sequence and port.
#[test]
fn a_restarted_compressed_programme_goes_on_from_where_it_left_off() {
    let dir = CodecDir::new("continuity");
    let port = free_ports(4);
    let plan = Plan::compressed(port, "null", &dir).with_audio(port);
    let engine = lunalux_engine_new();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (video, video_thread) = listen(port, std::sync::Arc::clone(&stop));
    let (audio, audio_thread) = listen(port + 2, std::sync::Arc::clone(&stop));

    let run = |sender: *mut LlSender| {
        for number in 0..6 {
            send_one(sender, number);
            std::thread::sleep(Duration::from_millis(17));
        }
        let mut ended = LlSenderContinuity::default();
        // SAFETY: a live handle, finished exactly once.
        unsafe { lunalux_sender_finish(sender, &mut ended) };
        std::thread::sleep(Duration::from_millis(50));
        ended
    };

    let first = open_sender(engine, &plan).expect("the first opens");
    let ended = run(first);
    let (video_before, audio_before) = (video.lock().unwrap().len(), audio.lock().unwrap().len());
    assert!(video_before > 0 && audio_before > 0, "the first sent");
    assert_eq!((ended.video, ended.audio), (1, 1));
    let (last_video, video_port) = video.lock().unwrap()[video_before - 1];
    let (last_audio, audio_port) = audio.lock().unwrap()[audio_before - 1];
    assert_eq!(ended.video_next_sequence as u16, last_video.wrapping_add(1));
    assert_eq!(ended.audio_next_sequence, last_audio.wrapping_add(1));

    let mut config = plan.config();
    config.continue_from = &ended;
    let mut second = ptr::null_mut();
    // SAFETY: a live engine, a config whose strings and record outlive the
    // call, storage for one pointer.
    assert_eq!(
        unsafe { lunalux_sender_open(engine, &config, &mut second) },
        LL_OK,
        "open again: {}",
        last_error()
    );
    run(second);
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
        (last_video.wrapping_add(1), video_port)
    );
    assert_eq!(
        audio[audio_before],
        (last_audio.wrapping_add(1), audio_port)
    );
    // SAFETY: freeing the engine this test opened, exactly once.
    unsafe { lunalux_engine_free(engine) };
}
