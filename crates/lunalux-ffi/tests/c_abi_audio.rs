//! The audio receiver's C ABI (OBS-09), driven end to end over a real
//! socket, the way a C host drives it.
//!
//! A LunaLux sender carries both essences from one epoch — the same shape
//! as a pattern with `--with-tone` — and a host opened across the ABI from
//! that sender's own SDP pulls the picture and the sound together. What is
//! asserted is what an OBS source needs to be true:
//!
//! - **The sound is the sound that was sent**: every sample, in order, no
//!   repeats, no holes, no silence passed off as audio.
//! - **It lines up with the picture.** The sender's two RTP timelines start
//!   at one epoch, so audio sample `a` and video frame `v` are the same
//!   instant exactly when `a / 48000 = v / 90000`. Each run's `present_ns`
//!   must land on the arrival stamp of the video made at its instant —
//!   which is the stamp the OBS source already hands OBS for that frame.
//! - **The landmines are refused by name**: null, a buffer laid out for the
//!   wrong channel count, a buffer with no room, a description with no
//!   audio in it.
//!
//! Loopback only, a few seconds, inside the bench-run cap.

use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_ffi::*;
use lunalux_sdp::model::Rational;
use lunalux_stream::{AudioConfig, AudioSource, Delivery, Engine, SenderConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const FPS: u32 = 30;
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;

/// Each sample says where it is: channel `c` of sample frame `at` is
/// `(at % 4096) + c * 8192`, well inside L24. Converted to float at full
/// scale it is exact, so a sample read back is checked exactly.
struct Ramp;

fn expected(at: u64, channel: u16) -> f32 {
    let value = (at % 4096) as i32 + i32::from(channel) * 8192;
    value as f32 / (1u32 << 23) as f32
}

impl AudioSource for Ramp {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        for (i, frame) in samples.chunks_mut(usize::from(CHANNELS)).enumerate() {
            let at = at + i as u64;
            for (c, sample) in frame.iter_mut().enumerate() {
                *sample = (at % 4096) as i32 + c as i32 * 8192;
            }
        }
    }
}

/// Four adjacent free ports: video, its RTCP, audio, its RTCP.
fn free_port_quad() -> u16 {
    for _ in 0..128 {
        let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port() & !1;
        drop(probe);
        if port > u16::MAX - 4 {
            continue;
        }
        let all_free = (0..4)
            .all(|i| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + i)).is_ok());
        if all_free {
            return port;
        }
    }
    panic!("no four adjacent free ports on this host");
}

struct Source {
    engine: Engine,
    sender: lunalux_stream::Sender,
    sdp: CString,
}

fn start_source() -> Source {
    let port = free_port_quad();
    let destination = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let config = SenderConfig::new(
        destination,
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(FPS, 1),
    )
    .expect("a sendable raster")
    .with_name("c-abi-audio")
    .with_audio(AudioConfig::beside(destination));
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_sender_with_audio(config, Box::new(Ramp))
        .expect("a sender with both essences starts");
    let sdp = CString::new(sender.sdp()).unwrap();
    Source {
        engine,
        sender,
        sdp,
    }
}

fn produce(sender: &lunalux_stream::Sender, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        buf.fill_mut().fill(0x44);
        if sender.submit(buf) == Delivery::NoConsumer {
            break;
        }
    }
}

fn last_error() -> String {
    // SAFETY: this thread's error slot, copied before any other call.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

fn open_audio(engine: *mut LlEngine, sdp: &CStr) -> (i32, *mut LlAudioReceiver) {
    let mut out: *mut LlAudioReceiver = ptr::null_mut();
    // SAFETY: a live engine, a NUL-terminated SDP, writable storage.
    let code =
        unsafe { lunalux_audio_receiver_open_sdp(engine, sdp.as_ptr(), ptr::null(), &mut out) };
    (code, out)
}

/// The whole path: picture and sound together, from one description,
/// across the ABI.
#[test]
fn sound_arrives_whole_and_lines_up_with_the_picture() {
    let mut source = start_source();
    let engine = lunalux_engine_new();
    assert!(!engine.is_null());

    let mut video: *mut LlReceiver = ptr::null_mut();
    // SAFETY: as for `open_audio`.
    let code =
        unsafe { lunalux_receiver_open_sdp(engine, source.sdp.as_ptr(), ptr::null(), &mut video) };
    assert_eq!(code, LL_OK, "video open: {}", last_error());
    let (code, audio) = open_audio(engine, &source.sdp);
    assert_eq!(code, LL_OK, "audio open: {}", last_error());

    let mut info = LlAudioInfo {
        sample_rate: 0,
        channels: 0,
        bits: 0,
        packet_frames: 0,
        paired: 0,
    };
    // SAFETY: a live handle and writable storage.
    assert_eq!(
        unsafe { lunalux_audio_receiver_info(audio, &mut info) },
        LL_OK
    );
    assert_eq!(
        (info.sample_rate, info.channels, info.bits),
        (RATE, CHANNELS, 24)
    );
    assert_eq!(
        info.paired, 1,
        "the description carries a picture to align with"
    );

    let stop = AtomicBool::new(false);
    let mut buffer = vec![0f32; 4800 * usize::from(CHANNELS)];
    let mut frames_read = 0u64;
    let mut next_rtp: Option<u32> = None;
    let mut resyncs = 0;
    let mut filled = 0usize;
    let mut measured_runs = 0u64;
    // (video rtp, video arrival) of the frame most recently shown.
    let mut latest_video: Option<(u32, i64)> = None;
    // How far each measured run's `present_ns` sits from the video of its
    // own instant.
    let mut errors_ns: Vec<i64> = Vec::new();
    let mut true_skews: Vec<i64> = Vec::new();
    let mut audio_delays: Vec<i64> = Vec::new();

    thread::scope(|scope| {
        scope.spawn(|| produce(&source.sender, &stop));
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(4) {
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
            // SAFETY: a live handle and writable storage; released below.
            if unsafe { lunalux_receiver_try_recv_latest(video, &mut frame, ptr::null_mut()) }
                == LL_OK
            {
                if frame.incomplete == 0 {
                    // SAFETY: a live handle.
                    unsafe {
                        lunalux_audio_receiver_note_video(audio, frame.rtp_time, frame.arrival_ns)
                    };
                    latest_video = Some((frame.rtp_time, frame.arrival_ns));
                }
                // SAFETY: the frame filled above, released once.
                unsafe { lunalux_video_frame_release(&mut frame) };
            }

            loop {
                let mut read = LlAudioRead {
                    frames: 0,
                    channels: 0,
                    sample_rate: 0,
                    rtp_time: 0,
                    arrival_ns: 0,
                    present_ns: 0,
                    alignment: LlAvAlignment::Unpaired,
                    filled_frames: 0,
                    resynced: 0,
                };
                // SAFETY: `buffer` holds 4800 frames of `CHANNELS` floats.
                let code = unsafe {
                    lunalux_audio_receiver_read(
                        audio,
                        buffer.as_mut_ptr(),
                        4800,
                        CHANNELS,
                        &mut read,
                    )
                };
                if code == LL_AGAIN {
                    break;
                }
                assert_eq!(code, LL_OK, "read: {}", last_error());
                if read.resynced != 0 {
                    resyncs += 1;
                } else {
                    assert_eq!(Some(read.rtp_time), next_rtp, "a run continues the last");
                }
                filled += read.filled_frames;
                // Every sample is the one sent at its place on the timeline.
                for i in 0..read.frames {
                    let at = u64::from(read.rtp_time.wrapping_add(i as u32));
                    for c in 0..CHANNELS {
                        let got = buffer[i * usize::from(CHANNELS) + usize::from(c)];
                        assert_eq!(got, expected(at, c), "sample {at} channel {c}");
                    }
                }
                frames_read += read.frames as u64;
                next_rtp = Some(read.rtp_time.wrapping_add(read.frames as u32));

                if read.alignment == LlAvAlignment::Measured {
                    measured_runs += 1;
                    if let Some((v_rtp, v_arrival)) = latest_video {
                        // The instant of this run's first sample and of the
                        // video frame, both from the one epoch.
                        let audio_instant =
                            i128::from(read.rtp_time) * 1_000_000_000 / i128::from(RATE);
                        let video_instant = i128::from(v_rtp) * 1_000_000_000 / 90_000;
                        let predicted_video_arrival =
                            i128::from(read.present_ns) + (video_instant - audio_instant);
                        errors_ns.push((predicted_video_arrival - i128::from(v_arrival)) as i64);
                        let delay_a = i128::from(read.arrival_ns) - audio_instant;
                        let delay_v = i128::from(v_arrival) - video_instant;
                        true_skews.push((delay_a - delay_v) as i64);
                        audio_delays.push(delay_a as i64);
                    }
                }
            }
            thread::sleep(Duration::from_millis(15)); // an OBS tick
        }
        stop.store(true, Ordering::Release);
    });

    let mut stats = LlAudioStats {
        packets_delivered: 0,
        packets_lost: 0,
        loss_events: 0,
        packets_dropped_consumer: 0,
        packets_late: 0,
        frames_read: 0,
        frames_filled: 0,
        gaps_filled: 0,
        resyncs: 0,
        alignment: LlAvAlignment::Unpaired,
        skew_mean_ns: 0,
        skew_samples: 0,
    };
    // SAFETY: a live handle and writable storage.
    assert_eq!(
        unsafe { lunalux_audio_receiver_stats(audio, &mut stats) },
        LL_OK
    );
    // SAFETY: a live handle; the string is freed below.
    let note_ptr = unsafe { lunalux_audio_receiver_sync_note(audio) };
    let note = unsafe { CStr::from_ptr(note_ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { lunalux_string_free(note_ptr) };

    // SAFETY: each handle freed once, audio before engine.
    unsafe {
        lunalux_audio_receiver_free(audio);
        lunalux_receiver_free(video);
        lunalux_engine_free(engine);
    }
    source.engine.shutdown();

    // The skew as it really was, from the one epoch — the figure the
    // pairing's own measurement is held against in OBS-09's notes.
    true_skews.sort_unstable();
    audio_delays.sort_unstable();
    println!(
        "OBS-09 true skew (from the epoch): median {} ns, {}..{} ns; audio delay median {} ns",
        true_skews[true_skews.len() / 2],
        true_skews[0],
        true_skews[true_skews.len() - 1],
        audio_delays[audio_delays.len() / 2],
    );
    errors_ns.sort_unstable();
    let median = errors_ns.get(errors_ns.len() / 2).copied();
    println!(
        "OBS-09 audio across the ABI: {frames_read} frames, {filled} filled, {resyncs} resync(s), \
         {measured_runs} measured runs; skew mean {:.3} ms over {} samples; present-vs-picture \
         median {:?} ns (n={}); {note}",
        stats.skew_mean_ns as f64 / 1e6,
        stats.skew_samples,
        median,
        errors_ns.len()
    );

    assert!(
        frames_read > u64::from(RATE) * 2,
        "only {frames_read} frames arrived"
    );
    assert_eq!(resyncs, 1, "one timeline, started once");
    assert_eq!(
        filled, 0,
        "nothing was lost on loopback, so nothing was filled"
    );
    assert_eq!((stats.frames_filled, stats.packets_lost), (0, 0));
    assert_eq!(stats.alignment, LlAvAlignment::Measured, "{note}");
    assert!(measured_runs > 0);
    // **The claim.** Runs sit on the picture of their own instant. On the
    // `mediaclk` basis the median was measured at under a microsecond; on
    // the Sender Report basis — the one a sender with RTCP gets, and the one
    // this test's sender gets — it read 0.4–0.9 ms early on prawnstar, the
    // two reports' wall-clock conversion disagreeing (OBS-09's notes). Two
    // milliseconds bounds both with room, and is a tenth of what anybody
    // could see or hear.
    let median = median.expect("measured runs with a picture beside them");
    assert!(
        median.abs() < 2_000_000,
        "present sits {median} ns from its picture"
    );
}

/// A null anywhere is refused by name, not dereferenced; a free of null is
/// nothing.
#[test]
fn null_arguments_are_refused_not_dereferenced() {
    let mut read = LlAudioRead {
        frames: 7,
        channels: 0,
        sample_rate: 0,
        rtp_time: 0,
        arrival_ns: 0,
        present_ns: 0,
        alignment: LlAvAlignment::Measured,
        filled_frames: 0,
        resynced: 0,
    };
    let mut buffer = [0f32; 16];
    // SAFETY: every pointer is either null (the point) or valid storage.
    unsafe {
        assert_eq!(
            lunalux_audio_receiver_read(ptr::null(), buffer.as_mut_ptr(), 8, 2, &mut read),
            LL_ERR_NULL_ARG
        );
        assert!(last_error().contains("receiver"), "{}", last_error());
        assert_eq!(read.frames, 0, "a refused read leaves nothing to misread");
        assert_eq!(
            lunalux_audio_receiver_note_video(ptr::null(), 0, 0),
            LL_ERR_NULL_ARG
        );
        assert!(lunalux_audio_receiver_sync_note(ptr::null()).is_null());
        let mut out: *mut LlAudioReceiver = ptr::null_mut();
        assert_eq!(
            lunalux_audio_receiver_open_sdp(
                ptr::null_mut(),
                c"v=0".as_ptr(),
                ptr::null(),
                &mut out
            ),
            LL_ERR_NULL_ARG
        );
        assert!(last_error().contains("engine"), "{}", last_error());
        assert!(out.is_null());
        lunalux_audio_receiver_free(ptr::null_mut());
    }
}

/// A description with only a picture in it has no audio to receive, and
/// says so rather than failing somewhere less legible.
#[test]
fn a_description_without_audio_is_refused_by_name() {
    let port = free_port_quad();
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(FPS, 1),
    )
    .unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut sender_engine = Engine::new(timebase);
    let sender = sender_engine.add_sender(config).unwrap();
    let sdp = CString::new(sender.sdp()).unwrap();

    let engine = lunalux_engine_new();
    let (code, audio) = open_audio(engine, &sdp);
    assert_eq!(code, LL_ERR_CONFIG);
    assert!(audio.is_null());
    assert!(
        last_error().contains("no audio section"),
        "{}",
        last_error()
    );
    // SAFETY: freed once.
    unsafe { lunalux_engine_free(engine) };
    sender_engine.shutdown();
}

/// A buffer laid out for another channel count, or with no room, is
/// refused by name before anything is written into it.
#[test]
fn a_buffer_of_the_wrong_shape_is_refused_by_name() {
    let mut source = start_source();
    let engine = lunalux_engine_new();
    let (code, audio) = open_audio(engine, &source.sdp);
    assert_eq!(code, LL_OK, "{}", last_error());

    let mut read = LlAudioRead {
        frames: 0,
        channels: 0,
        sample_rate: 0,
        rtp_time: 0,
        arrival_ns: 0,
        present_ns: 0,
        alignment: LlAvAlignment::Unpaired,
        filled_frames: 0,
        resynced: 0,
    };
    let mut buffer = vec![f32::NAN; 64 * 16];
    // SAFETY: a live handle, and a buffer larger than either request.
    unsafe {
        assert_eq!(
            lunalux_audio_receiver_read(audio, buffer.as_mut_ptr(), 64, 16, &mut read),
            LL_ERR_CONFIG
        );
        let said = last_error();
        assert!(said.contains("2 channel") && said.contains("16"), "{said}");
        assert_eq!(
            lunalux_audio_receiver_read(audio, buffer.as_mut_ptr(), 0, CHANNELS, &mut read),
            LL_ERR_CONFIG
        );
        assert!(
            last_error().contains("no sample frames"),
            "{}",
            last_error()
        );
        lunalux_audio_receiver_free(audio);
        lunalux_engine_free(engine);
    }
    assert!(buffer.iter().all(|s| s.is_nan()), "nothing was written");
    source.engine.shutdown();
}
