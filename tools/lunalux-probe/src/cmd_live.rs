//! `probe live`: joins a stream via a real `lunalux-stream` receiver
//! session and reports what Probe reports — stats, loss, cadence — live,
//! plus PNG snapshots on demand.
//!
//! Probe stays the *consumer* here, never a second implementation of the
//! receive path: everything below `Engine::add_receiver` is the exact code
//! M2-02 shipped and M2-HW-01 will point at real hardware.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_config::Config;
use lunalux_log::{Name, Record};
use lunalux_net::InterfaceSelector;
use lunalux_stream::{
    AudioReceiver, AudioReceiverConfig, AudioSessionStatsSnapshot, AvSync, AvSyncSnapshot,
    DrainSnapshot, Engine, ReceiverConfig, RtcpReceiver, RtcpReceiverConfig, RtcpStatsSnapshot,
    SessionStatsSnapshot, VideoFrame, DEFAULT_FRAME_POOL_FRAMES, DEFAULT_FRAME_QUEUE_CAPACITY,
    DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS, DEFAULT_PACKET_QUEUE_CAPACITY,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::json;
use crate::png_writer;
use crate::sync_read::{SyncReader, SyncTestOptions};

/// Poll the frame queue at least this often, so the bounded newest-wins
/// queue (3 frames by default) does not silently evict frames faster than
/// `--png-every`/`--png-on-damage` can see them at typical frame rates.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How often `--sync-test` polls (OBS-19): it reads every frame, not the
/// newest, and a flash is only as precise as the frame it is read on.
pub(crate) const SYNC_TEST_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// How much audio `--sync-test` lets queue between polls. The engine's
/// default of 128 packets is 16 ms at the converter's 125 µs packets —
/// shorter than one 20 ms poll — and a beep onset in an evicted packet is
/// a beep never heard. Half a second, as OBS-09's source holds.
pub(crate) const SYNC_TEST_AUDIO_QUEUE_S: f64 = 0.5;

/// An SDP `probe live` was given, and what to call it in a message.
///
/// The *text*, not a path: an SDP reaches an operator as a file a tool
/// wrote, as a stream this machine has saved, or as something pasted out
/// of an email, and none of those should be a different code path (R-03).
/// `what` is how a refusal names it — `fixtures/x.sdp`, `the SDP on
/// standard input`, `the saved stream "Camera 1"` — so one message works
/// for all three.
#[derive(Debug, Clone)]
pub struct SdpInput {
    pub what: String,
    pub text: String,
}

/// What the command line asked for. Every network field is an `Option`
/// because the answer may come from the settings file instead — see
/// [`resolve_config`], which is where the precedence rule is applied.
pub struct LiveOptions {
    pub sdp: Option<SdpInput>,
    pub addr: Option<Ipv4Addr>,
    pub port: Option<u16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub payload_type: Option<u8>,
    pub iface: Option<String>,
    pub interval_secs: f64,
    pub json: bool,
    pub png_every: Option<u64>,
    pub png_on_damage: bool,
    pub png_dir: Option<PathBuf>,
    pub duration_secs: Option<f64>,
    /// Leave the audio essence of a two-essence description alone.
    ///
    /// The default is to receive it, because a description that declares
    /// `m=audio` is describing a stream that has audio in it and a tool
    /// that silently watched half of it would be lying by omission. The
    /// flag exists because an audio session is a second thread, a second
    /// socket and a second pool, and a bench run measuring the video path
    /// is entitled to not pay for them (M4-16: this tool's own cost is
    /// part of what a self-interference measurement is measuring).
    pub no_audio: bool,
    /// Where to look for codec plugins, for a stream that needs one.
    ///
    /// Consulted only for a **compressed** description (C-06): which path
    /// a stream takes is the stream's to say, so this is a place to look
    /// and never a mode switch. `None` means the installed codec
    /// directory.
    pub codec_dir: Option<PathBuf>,
    /// How a compressed stream's decoded frames are taken (LX-09). Ignored
    /// for an uncompressed one.
    pub consumer: Consumer,
    /// Read a `pattern sync-test` stream's flashes against its beeps
    /// (OBS-19). `None` is an ordinary run.
    pub sync_test: Option<SyncTestOptions>,
}

/// Which consumer path a compressed `probe live` measures (LX-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Consumer {
    /// What this platform's viewer takes: GPU planes on Linux and macOS
    /// — so the numbers are the ones a window pays.
    Auto,
    /// Decoded frames left on the GPU (dma-bufs on Linux, IOSurfaces on
    /// macOS). Nothing is packed and nothing is read back.
    Gpu,
    /// Decoded frames packed into ST 2110-20 pgroups in host memory — the
    /// path every consumer took before LX-09, and what PNG snapshots need.
    Packed,
}

/// Runs `probe live` to completion (or forever, without `--duration`).
/// `Ok(true)` means the session's counters showed nothing M2-HW-01 should
/// treat as a failed run; `Ok(false)` means they did. `Err` is a setup
/// failure (bad SDP, unreceivable stream, can't bind).
pub fn run(opts: LiveOptions, settings: &Config) -> Result<bool, String> {
    // **The stream says what it is** (MV-02's rule, C-06's path). A
    // description whose `a=rtpmap` encoding needs a codec is a compressed
    // flow and gets a compressed session; anything else takes the path
    // this tool has always taken. Nothing a person typed decides it —
    // which is what stops `probe live` from being pointed at the wrong
    // kind of stream and reporting numbers about the wrong thing.
    //
    // Manual mode (`--addr/--port/--width/--height`) is uncompressed by
    // construction: there is no `a=rtpmap` to read, and inventing an
    // encoding for a stream nobody described would be the guess the whole
    // module refuses to make.
    if let Some(sdp) = &opts.sdp {
        let outcome =
            lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
        if let Some(config) = crate::cmd_coded::coded_config_for(&outcome.description) {
            // OBS-20: a compressed picture's flash is read off its decoded
            // frames, packed — `cmd_coded` takes the sync test as well.
            for warning in &outcome.warnings {
                lunalux_log::say!("probe live: {}: {warning}", sdp.what);
            }
            return crate::cmd_coded::run(&opts, sdp, config, settings);
        }
    }

    let Resolved {
        video: config,
        audio: audio_config,
        rtcp: rtcp_config,
        sync,
    } = resolve(&opts, settings)?;
    if opts.sync_test.is_some() && audio_config.is_none() {
        return Err(
            "--sync-test pairs flashes with beeps, and needs a description with both \
                    an m=video and an m=audio section (and no --no-audio)"
                .to_string(),
        );
    }
    let audio_config = audio_config.map(|c| {
        if opts.sync_test.is_none() {
            return c;
        }
        let per_second =
            f64::from(c.format.sample_rate) / f64::from(c.sample_frames_per_packet.max(1));
        let queue = ((per_second * SYNC_TEST_AUDIO_QUEUE_S) as usize).max(c.audio_queue_capacity);
        c.with_audio_buffers(queue + 64, queue)
    });
    let frame_ns = if config.frame_rate.num == 0 {
        16_666_667
    } else {
        (1_000_000_000u64 * u64::from(config.frame_rate.den) / u64::from(config.frame_rate.num))
            as i64
    };

    if (opts.png_every.is_some() || opts.png_on_damage) && opts.png_dir.is_none() {
        return Err("--png-every/--png-on-damage need --png-dir".to_string());
    }
    if let Some(dir) = &opts.png_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }

    // Read off before the config is handed to the engine, which takes it
    // by value: these three are what the log header cannot infer.
    let (bind, width, height) = (config.bind, config.width, config.height);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine.add_receiver(config).map_err(|e| e.to_string())?;
    lunalux_log::say!(
        "probe live: joined \"{}\" (session {})",
        receiver.name(),
        receiver.id()
    );
    // The session's own line in the file, as data rather than as the
    // sentence above: what was joined, where, and over which backend —
    // the three things a reader on another machine cannot infer.
    if lunalux_log::is_on() {
        lunalux_log::event("session_join")
            .about(receiver.name())
            .message(format!("joined {bind}"))
            .field("session", receiver.id().to_string())
            .field("bind", bind.to_string())
            .field("width", u64::from(width))
            .field("height", u64::from(height))
            .field(
                "receive_path",
                receiver.receive_path().map(|p| p.to_string()),
            )
            .emit();
    }
    // Which backend the packets are coming over, printed before the first
    // stats line so it lands in every artifact. On Darwin this is the
    // difference between a clean 1080p60 and half of it (ADR 0012), and a
    // bench run that did not record it cannot be interpreted afterwards.
    if let Some(path) = receiver.receive_path() {
        lunalux_log::say!("probe live: receive path: {path}");
    }
    if let Some(note) = receiver.receive_path_note() {
        lunalux_log::say!("probe live: {note}");
    }
    // And how the session thread is scheduled, for the same reason: M2-10
    // measured the difference between a reservation and ordinary priority
    // as the difference between a queue that stays near empty and one that
    // overflows on a busy machine.
    match receiver.thread_policy() {
        Some(p) => lunalux_log::say!("probe live: session thread: {p}"),
        None => lunalux_log::say!(
            "probe live: session thread: ordinary priority (no reservation granted)"
        ),
    }

    // The second essence, when the description has one. Started after the
    // video session and reported the same way: its own session, its own
    // counters, and an A/V skew figure that exists only because both are
    // here — see `lunalux_stream::avsync` for what that number is.
    let mut audio_side = start_audio_side(&mut engine, audio_config, rtcp_config, sync)?;
    if let (Some(options), Some(side)) = (&opts.sync_test, audio_side.as_mut()) {
        side.reader = Some(SyncReader::new(
            options,
            side.audio.format(),
            frame_ns,
            opts.json,
        )?);
        lunalux_log::say!(
            "probe live: reading a sync-test: each flash against its beep, by RTP timestamp \
             and by arrival (positive: the sound is late)"
        );
    }

    let start = Instant::now();
    let stats_interval = Duration::from_secs_f64(opts.interval_secs.max(0.01));
    let poll_interval = stats_interval
        .min(if opts.sync_test.is_some() {
            SYNC_TEST_POLL_INTERVAL
        } else {
            MIN_POLL_INTERVAL
        })
        .max(Duration::from_millis(1));
    let deadline = opts
        .duration_secs
        .map(|secs| start + Duration::from_secs_f64(secs.max(0.0)));
    let mut last_print = start;
    // V-03's link watch, as a transition rather than as a state: the file
    // should carry the moment the interface went and the moment it came
    // back, in the wording the viewer's no-signal card uses, not one line
    // a second repeating that nothing has changed.
    let mut last_link_note: Option<String> = None;
    // S-01: the glitches themselves, watched at this loop's own resolution
    // (20 ms) rather than rounded to whichever tick noticed the counter had
    // moved. Nothing on a media thread — this is Probe's own poll loop, the
    // one that already builds strings for the screen.
    let mut glitches = lunalux_log::ReceiverWatch::new(receiver.name());
    // R-50: whether the join took, said once each way — never a run of
    // zeros that nobody reads as "nothing arrived".
    let mut join_words = JoinWords::default();

    loop {
        // --sync-test reads every frame, in order: the flash is the first
        // lit one, and the newest-wins take below would skip it.
        if let Some(side) = audio_side.as_mut().filter(|s| s.reader.is_some()) {
            while let Some(frame) = receiver.frames().try_recv() {
                side.note_video(&frame);
                maybe_write_png(&opts, &frame)?;
            }
        } else if let Some((frame, _skipped)) = receiver.frames().try_recv_latest() {
            // The newest frame rather than every frame, which is what this
            // loop has always taken and is right for skew too: the
            // measurement pairs the *latest* media of each essence, and a
            // frame Probe skipped is a frame that was superseded.
            if let Some(side) = audio_side.as_mut() {
                side.note_video(&frame);
            }
            maybe_write_png(&opts, &frame)?;
        }
        if let Some(side) = audio_side.as_mut() {
            side.drain();
        }

        let now = Instant::now();
        // The gate first, so a run without `--log` never even reads the
        // snapshot: with logging off this is one relaxed atomic load per
        // pass and nothing else.
        if lunalux_log::is_on() {
            glitches.observe(&receiver.stats(), now);
        }
        join_words.observe(now.duration_since(start), &receiver.stats().rx);
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                opts.json,
                now.duration_since(start),
                receiver.name(),
                &receiver.stats(),
                &receiver.drain(),
            );
            if let Some(side) = audio_side.as_ref() {
                print_audio_stats(opts.json, now.duration_since(start), side);
            }
            // On the tick and not on every poll: `link()` and `note()`
            // both build a `String`, and this loop comes round every 20 ms.
            // A second's delay in noticing a cable is nothing next to the
            // two seconds V-01 waits before calling a signal lost.
            if lunalux_log::is_on() {
                note_link_change(&receiver, &mut last_link_note);
            }
            last_print = now;
        }

        if deadline.is_some_and(|dl| now >= dl) {
            break;
        }
        if !receiver.frames().is_connected() {
            break;
        }

        std::thread::sleep(poll_interval);
    }

    let elapsed = start.elapsed();
    if lunalux_log::is_on() {
        // Anything still folded up inside the coalescing window, before
        // the file closes: a run that ends mid-glitch still carries it.
        glitches.finish(Instant::now());
        lunalux_log::event("session_teardown")
            .about(receiver.name())
            .message("the session was stopped")
            .field("elapsed_ms", elapsed.as_millis() as u64)
            .emit();
    }
    // Read before the session is stopped and the last drain pass recorded:
    // both handles keep working afterwards, but the counters and the drain
    // figures should describe the same instant.
    let final_stats = engine
        .stop_session(receiver.id())
        .unwrap_or_else(|| receiver.stats());
    let final_drain = receiver.drain();
    print_stats(
        opts.json,
        elapsed,
        receiver.name(),
        &final_stats,
        &final_drain,
    );

    // The audio side's last word, read the same way: stop the session, then
    // print, so the numbers describe a session that has finished rather
    // than one being torn down under them.
    let audio_clean = match audio_side.take() {
        Some(mut side) => {
            side.drain();
            side.finish(&mut engine);
            print_audio_stats(opts.json, elapsed, &side);
            if let Some(reader) = side.reader.as_mut() {
                reader.finish();
            }
            !side.audio.stats().has_unexplained_drops()
                && !side.rtcp_stats().has_unexplained_drops()
        }
        None => true,
    };

    // A run that heard nothing measured nothing, and must not pass as a
    // clean one (R-50: LX-14's two empty runs read as zero loss).
    let heard = join_words.finish(elapsed, &final_stats.rx);

    Ok(heard && !has_unexplained_drops(&final_stats) && audio_clean)
}

/// How long a run waits with nothing at all before saying so: the two
/// seconds a receiver's report waits before calling no signal
/// (`lunalux-node-service`'s `NO_SIGNAL_AFTER`), so the probe and a
/// Connections row say it at the same moment.
const NOTHING_ARRIVING_AFTER: Duration = Duration::from_secs(2);

/// What a live run says about its join (R-50), each thing once.
///
/// The receive thread joins the group again by itself when a second
/// passes with nothing (`lunalux-net`'s join watch); this is where a person
/// reading the run hears about it, and about a join that never delivered.
#[derive(Debug, Default)]
pub(crate) struct JoinWords {
    said_rejoined: bool,
    said_nothing: bool,
    said_arrived: bool,
}

impl JoinWords {
    pub(crate) fn observe(&mut self, elapsed: Duration, rx: &lunalux_net::RxStatsSnapshot) {
        let heard = rx.received() > 0;
        if rx.rejoins > 0 && !self.said_rejoined {
            self.said_rejoined = true;
            lunalux_log::say!(
                "probe live: nothing arrived in the first second; joined the group again"
            );
        }
        if !heard && !self.said_nothing && elapsed >= NOTHING_ARRIVING_AFTER {
            self.said_nothing = true;
            lunalux_log::say!("probe live: joined, nothing arriving");
        }
        if heard && self.said_rejoined && !self.said_arrived {
            self.said_arrived = true;
            lunalux_log::say!(
                "probe live: packets arriving, {:.1} s after the join ({} re-join{})",
                elapsed.as_secs_f64(),
                rx.rejoins,
                if rx.rejoins == 1 { "" } else { "s" }
            );
        }
    }

    /// The closing word, and whether anything was heard at all.
    pub(crate) fn finish(&mut self, elapsed: Duration, rx: &lunalux_net::RxStatsSnapshot) -> bool {
        self.observe(elapsed, rx);
        let heard = rx.received() > 0;
        if !heard {
            lunalux_log::say!(
                "probe live: nothing arrived in {:.0} s; this run measured nothing",
                elapsed.as_secs_f64()
            );
        }
        heard
    }
}

/// Everything the second essence adds to a live run: its session, the RTCP
/// reader that makes a skew figure possible, and the measurement itself.
///
/// All three are optional and independent. A description with `m=audio` and
/// no control ports gets audio stats and a `mediaclk` skew figure; one with
/// control ports gets the real thing; `--no-audio` gets none of it.
pub(crate) struct AudioSide {
    pub(crate) audio: AudioReceiver,
    rtcp: Option<RtcpReceiver>,
    sync: Option<AvSync>,
    /// Filled in by [`AudioSide::finish`] so the closing report describes a
    /// stopped session.
    final_stats: Option<AudioSessionStatsSnapshot>,
    final_rtcp: Option<RtcpStatsSnapshot>,
    /// `--sync-test`'s flash-and-beep reader (OBS-19), fed every frame and
    /// every packet after `sync` has seen it.
    pub(crate) reader: Option<SyncReader>,
}

impl AudioSide {
    pub(crate) fn note_video(&mut self, frame: &VideoFrame) {
        if let Some(sync) = self.sync.as_mut() {
            sync.note_video(frame);
        }
        if let Some(reader) = self.reader.as_mut() {
            let skew = self.sync.as_ref().and_then(|s| s.snapshot().skew_ns);
            reader.note_frame(
                frame.width,
                frame.height,
                frame.row(crate::sync_read::circle_row(frame.height)),
                frame.index,
                frame.arrival.0,
                skew,
            );
        }
    }

    /// Take everything waiting on the audio queue and the RTCP reader.
    ///
    /// Audio is drained rather than sampled, unlike video: a 1 ms packet is
    /// not superseded by the next one — they are consecutive milliseconds —
    /// so skipping them would make the delivery counters this prints
    /// describe Probe rather than the stream.
    pub(crate) fn drain(&mut self) {
        if let Some(rtcp) = self.rtcp.as_mut() {
            if let Some(sync) = self.sync.as_mut() {
                rtcp.drain_into(sync);
            }
        }
        while let Some(packet) = self.audio.audio().try_recv() {
            if let Some(sync) = self.sync.as_mut() {
                sync.note_audio(&packet);
            }
            if let Some(reader) = self.reader.as_mut() {
                let bytes = packet.samples() * packet.format.bytes_per_sample();
                let sync = self.sync.as_ref();
                reader.note_audio(
                    packet.data.get(..bytes).unwrap_or(&[]),
                    packet.rtp_time,
                    packet.arrival.0,
                    || sync.and_then(|s| s.snapshot().skew_ns),
                );
            }
        }
    }

    pub(crate) fn stats(&self) -> AudioSessionStatsSnapshot {
        self.final_stats.unwrap_or_else(|| self.audio.stats())
    }

    pub(crate) fn rtcp_stats(&self) -> RtcpStatsSnapshot {
        self.final_rtcp
            .or_else(|| self.rtcp.as_ref().map(RtcpReceiver::stats))
            .unwrap_or_default()
    }

    fn sync_snapshot(&self) -> Option<AvSyncSnapshot> {
        self.sync.as_ref().map(AvSync::snapshot)
    }

    pub(crate) fn finish(&mut self, engine: &mut Engine) {
        self.final_stats = engine.stop_audio_session(self.audio.id());
        if let Some(rtcp) = self.rtcp.as_ref() {
            self.final_rtcp = engine.stop_rtcp_session(rtcp.id());
        }
    }
}

/// Start the audio session, the RTCP reader and the measurement, or none of
/// them.
///
/// A failure here is a real failure — the description said there was audio
/// on that port and we could not open it — so it comes back rather than
/// being swallowed into "video only". The one thing that is *not* a failure
/// is a description with no control ports: a sender that emits no RTCP is a
/// legal ST 2110 sender, and `AvSync` says so in its own words.
pub(crate) fn start_audio_side(
    engine: &mut Engine,
    audio_config: Option<AudioReceiverConfig>,
    rtcp_config: Option<RtcpReceiverConfig>,
    sync: Option<AvSync>,
) -> Result<Option<AudioSide>, String> {
    let Some(audio_config) = audio_config else {
        return Ok(None);
    };
    let audio = engine
        .add_audio_receiver(audio_config)
        .map_err(|e| e.to_string())?;
    lunalux_log::say!(
        "probe live: also receiving {} (session {})",
        audio.format(),
        audio.id()
    );

    let rtcp = match rtcp_config {
        Some(config) => {
            let ports: Vec<String> = config
                .streams
                .iter()
                .map(|s| format!("{} {}", s.essence, s.bind))
                .collect();
            let reader = engine
                .add_rtcp_receiver(config)
                .map_err(|e| e.to_string())?;
            lunalux_log::say!("probe live: reading Sender Reports on {}", ports.join(", "));
            Some(reader)
        }
        None => {
            lunalux_log::say!(
                "probe live: the description names no RTCP port; A/V skew will use the \
                 declared mediaclk if both essences share a reference clock"
            );
            None
        }
    };

    Ok(Some(AudioSide {
        audio,
        rtcp,
        sync,
        final_stats: None,
        final_rtcp: None,
        reader: None,
    }))
}

/// Applies the project's precedence rule (flag, then settings file, then
/// discovery, then a built-in default) to everything `probe live` needs.
///
/// Manual mode is still chosen by the *absence of an SDP*, and it still
/// needs `--width`/`--height` — geometry is the one thing no settings file
/// can know. What the file does supply is where to listen, so
/// `probe live --width 1920 --height 1080` works on a configured machine
/// without repeating its own multicast group on every invocation.
fn resolve(opts: &LiveOptions, settings: &Config) -> Result<Resolved, String> {
    let mut audio = None;
    let mut rtcp = None;
    let mut sync = None;
    let mut config = match &opts.sdp {
        Some(sdp) => {
            let outcome =
                lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
            // The parser has produced these since M1-03 and nothing has
            // ever put one in front of a person (R-03). They are what
            // explains a stream that "should work" and does not, so they
            // are said before the join rather than dropped.
            for warning in &outcome.warnings {
                lunalux_log::say!("probe live: {}: {warning}", sdp.what);
            }
            if !opts.no_audio && has_audio(&outcome.description) {
                audio = Some(
                    AudioReceiverConfig::from_stream_description(&outcome.description)
                        .map_err(|e| format!("{}: {e}", sdp.what))?,
                );
                // Both of these are `None` for a description that declares
                // no control ports or only one essence, and neither is an
                // error: an audio session with no skew figure is still an
                // audio session.
                rtcp = RtcpReceiverConfig::from_stream_description(&outcome.description)
                    .map_err(|e| format!("{}: {e}", sdp.what))?;
                sync = AvSync::from_stream_description(&outcome.description);
            }
            ReceiverConfig::from_stream_description(&outcome.description)
                .map_err(|e| format!("{}: {e}", sdp.what))?
        }
        None => {
            let width = opts
                .width
                .ok_or_else(|| "probe live: manual mode needs --width".to_string())?;
            let height = opts
                .height
                .ok_or_else(|| "probe live: manual mode needs --height".to_string())?;
            let bind = settings.receive_destination(opts.addr, opts.port);
            manual_config(*bind.ip(), bind.port(), width, height)
        }
    };

    // An SDP describes a stream, never which of this machine's interfaces
    // to hear it on; that answer is the flag's, then the file's.
    if let Some(name) = settings.interface(opts.iface.as_deref()) {
        config = config.with_interface(InterfaceSelector::Name(name));
    }
    if opts.payload_type.is_some() {
        config = config.with_payload_type(opts.payload_type);
    }
    // The same answer for every essence: one machine, one interface, and
    // an SDP that cannot know which one.
    if let Some(name) = settings.interface(opts.iface.as_deref()) {
        audio = audio.map(|c| c.with_interface(InterfaceSelector::Name(name.clone())));
        rtcp = rtcp.map(|c| c.with_interface(InterfaceSelector::Name(name)));
    }
    Ok(Resolved {
        video: config,
        audio,
        rtcp,
        sync,
    })
}

/// A compressed stream's sound, its Sender Reports and the A/V measurement,
/// from its description, for `--sync-test` (OBS-20): the uncompressed
/// path's audio half, sized the way it sizes it for a sync test.
pub(crate) fn sync_test_audio(
    description: &lunalux_sdp::model::StreamDescription,
    what: &str,
    opts: &LiveOptions,
    settings: &Config,
) -> Result<
    (
        AudioReceiverConfig,
        Option<RtcpReceiverConfig>,
        Option<AvSync>,
    ),
    String,
> {
    if opts.no_audio || !has_audio(description) {
        return Err(
            "--sync-test pairs flashes with beeps, and needs a description with both \
                    an m=video and an m=audio section (and no --no-audio)"
                .to_string(),
        );
    }
    let mut audio = AudioReceiverConfig::from_stream_description(description)
        .map_err(|e| format!("{what}: {e}"))?;
    let mut rtcp = RtcpReceiverConfig::from_stream_description(description)
        .map_err(|e| format!("{what}: {e}"))?;
    if let Some(name) = settings.interface(opts.iface.as_deref()) {
        audio = audio.with_interface(InterfaceSelector::Name(name.clone()));
        rtcp = rtcp.map(|c| c.with_interface(InterfaceSelector::Name(name)));
    }
    let per_second =
        f64::from(audio.format.sample_rate) / f64::from(audio.sample_frames_per_packet.max(1));
    let queue = ((per_second * SYNC_TEST_AUDIO_QUEUE_S) as usize).max(audio.audio_queue_capacity);
    Ok((
        audio.with_audio_buffers(queue + 64, queue),
        rtcp,
        AvSync::from_stream_description(description),
    ))
}

/// Everything `probe live` was asked to receive, after flags, settings file
/// and description have all had their say.
struct Resolved {
    video: ReceiverConfig,
    audio: Option<AudioReceiverConfig>,
    rtcp: Option<RtcpReceiverConfig>,
    sync: Option<AvSync>,
}

fn has_audio(sdp: &lunalux_sdp::model::StreamDescription) -> bool {
    sdp.media
        .iter()
        .any(|m| m.media_type == lunalux_sdp::model::MediaType::Audio && m.port != 0)
}

/// A `ReceiverConfig` built from `--addr/--port/--width/--height` alone,
/// for the field case where no SDP file is at hand. Colorimetry and frame
/// rate are unknowable without one: colorimetry is reported
/// [`Colorimetry::Unspecified`] (per frame-model.md, it never changes a
/// transported byte) and the frame rate is left at 0/1 (frame_rate is
/// reporting-only — the receive path never assumes it).
fn manual_config(addr: Ipv4Addr, port: u16, width: u32, height: u32) -> ReceiverConfig {
    ReceiverConfig {
        name: format!("{addr}:{port}"),
        bind: SocketAddrV4::new(addr, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: None,
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width,
        height,
        frame_rate: lunalux_sdp::model::Rational::new(0, 1),
        frame_pool_frames: DEFAULT_FRAME_POOL_FRAMES,
        frame_queue_capacity: DEFAULT_FRAME_QUEUE_CAPACITY,
        packet_pool_buffers: DEFAULT_PACKET_POOL_BUFFERS,
        packet_buffer_bytes: DEFAULT_PACKET_BUFFER_BYTES,
        packet_queue_capacity: DEFAULT_PACKET_QUEUE_CAPACITY,
        declared_max_udp: None,
    }
}

pub fn maybe_write_png(opts: &LiveOptions, frame: &VideoFrame) -> Result<(), String> {
    let due_by_count = opts
        .png_every
        .is_some_and(|n| n > 0 && frame.index.is_multiple_of(n));
    let due_by_damage = opts.png_on_damage && !frame.is_complete();
    if !due_by_count && !due_by_damage {
        return Ok(());
    }
    let Some(dir) = &opts.png_dir else {
        return Ok(());
    };

    let suffix = if frame.is_complete() { "" } else { "_damaged" };
    let path = dir.join(format!("frame_{:08}{suffix}.png", frame.index));
    let rgb =
        png_writer::frame_to_rgb_bytes(&frame.data, frame.width, frame.height, frame.row_bytes());
    png_writer::write_png(&path, frame.width, frame.height, &rgb)?;
    lunalux_log::say!("probe live: wrote {}", path.display());
    Ok(())
}

/// Whether this session's counters show something M2-HW-01 should treat as
/// a failed run: real reception trouble, not the expected cost of how
/// Probe itself watches the stream.
///
/// Excluded on purpose:
/// - `frames_dropped_consumer` — Probe drains the frame queue with
///   `try_recv_latest`, which is allowed by design to skip frames (a stats
///   tool or a PNG-every-N dump is never obligated to see every one).
/// - `frames_dropped_partial_start` — frame-model.md's ratified policy 6:
///   a live join always costs at least the one frame that was already in
///   flight when the session started; that is not evidence of a broken
///   stream.
/// - `frames_damaged_at_teardown` — frame-model.md's ratified policy 7: the
///   one frame in flight when the session stops is flushed damaged rather
///   than dropped silently; that is `probe live` (or any receiver) ending,
///   not the stream misbehaving.
/// - `packets_lost_at_join` / `frames_damaged_at_join` (M4-15) — the group
///   join, the tap and the session becoming live are not one instant, so the
///   transient can cost more than the single frame policy 6 already
///   excludes; bounded, so this cannot hide loss that outlasts the join.
///
/// Included on purpose: `rx.drops_bpf_kernel`. Those frames died in the
/// tap's kernel buffer before the RX thread could read them, so they are
/// outside `rx.drops()` — but they are still loss the receiver is
/// responsible for (the reader did not keep up), and a run with a
/// non-zero count is not a clean run.
fn has_unexplained_drops(s: &SessionStatsSnapshot) -> bool {
    s.rx.drops() > 0
        || s.rx.drops_bpf_kernel > 0
        || s.packets_lost > 0
        || s.frames_damaged > 0
        || s.frames_dropped_no_buffer > 0
        || s.sequence_resyncs > 0
        || s.parse_errors_rtp > 0
        || s.parse_errors_srd > 0
        || s.placement_errors > 0
        || s.frames_dropped_raster_mismatch > 0
}

/// Logs the link watch's verdict when it changes, in the wording the
/// viewer's no-signal card uses (V-03). Only the changes: a file that
/// repeated "the interface is fine" once a second would bury the one line
/// that matters.
fn note_link_change(receiver: &lunalux_stream::Receiver, last: &mut Option<String>) {
    let note = receiver.link().and_then(|link| link.note());
    if note == *last {
        return;
    }
    let said = note
        .clone()
        .unwrap_or_else(|| "the interface is present and nothing has happened to it".to_string());
    lunalux_log::event("link_watch")
        .about(receiver.name())
        .message(said)
        .emit();
    *last = note;
}

fn print_stats(
    json: bool,
    elapsed: Duration,
    name: &str,
    snap: &SessionStatsSnapshot,
    drain: &DrainSnapshot,
) {
    // The gate first, and the record built only behind it: with `--log`
    // off this is one relaxed atomic load and nothing else, which is the
    // whole of what L-01 lets logging cost a run that did not ask for it.
    // The snapshot is `Copy`, so the record costs a memcpy and no
    // allocation even when the gate is open.
    if lunalux_log::is_on() {
        lunalux_log::log(Record::ReceiverTick {
            name: Name::new(name),
            elapsed_ms: elapsed.as_millis() as u64,
            stats: *snap,
            drain: *drain,
        });
    }
    if json {
        println!("{}", render_json(elapsed, name, snap, drain));
    } else {
        print!("{}", render_text(elapsed, name, snap, drain));
    }
}

/// The audio essence's own tick: its counters, and the A/V skew if there is
/// a basis for one.
///
/// A second line rather than more fields on the first, because they are two
/// sessions: a reader scanning for "did the audio drop anything" should not
/// have to find it inside a line about frames.
pub(crate) fn print_audio_stats(json: bool, elapsed: Duration, side: &AudioSide) {
    let stats = side.stats();
    let sync = side.sync_snapshot();
    let rtcp = side.rtcp_stats();
    if json {
        println!(
            "{}",
            render_audio_json(elapsed, &stats, &rtcp, sync.as_ref())
        );
    } else {
        print!(
            "{}",
            render_audio_text(elapsed, &stats, &rtcp, sync.as_ref())
        );
    }
}

fn render_audio_text(
    elapsed: Duration,
    s: &AudioSessionStatsSnapshot,
    r: &RtcpStatsSnapshot,
    sync: Option<&AvSyncSnapshot>,
) -> String {
    format!(
        "[{:>8.2}s] audio: packets {} delivered / {} lost ({} net, {} at_join, {} events) / \
         {} recovered / {} reordered / {} duplicate | {:.3} s delivered | payload-errors {} | \
         parse-errors {} | no_buffer {} | consumer {} | resyncs {} | rx {} pkts, {} drops | \
         latency p50 {} p99 {} | rtcp {} reports ({} unreadable) | {}\n",
        elapsed.as_secs_f64(),
        s.packets_delivered,
        s.packets_lost,
        s.packets_lost_net(),
        s.packets_lost_at_join,
        s.loss_events,
        s.packets_recovered,
        s.packets_reordered,
        s.packets_duplicate,
        s.delivered_ns(48_000) as f64 / 1e9,
        s.payload_errors,
        s.parse_errors_rtp,
        s.packets_dropped_no_buffer,
        s.packets_dropped_consumer,
        s.sequence_resyncs,
        s.rx.packets,
        s.rx.drops(),
        millis(s.latency.p50_ns),
        millis(s.latency.p99_ns),
        r.reports(),
        r.parse_errors,
        match sync {
            Some(sync) => sync.summary(),
            None => "A/V skew unavailable: no video essence to pair with".to_string(),
        },
    )
}

/// One JSON object per audio tick, on its own line beside the video one.
///
/// Field names mirror `AudioSessionStatsSnapshot` and `AvSyncSnapshot`
/// exactly — the same rule the video schema follows, because a consumer
/// parsing these should be reading the ratified counter names and nothing
/// else. `kind` distinguishes it from the video object for a reader that
/// is tailing one file of both.
fn render_audio_json(
    elapsed: Duration,
    s: &AudioSessionStatsSnapshot,
    r: &RtcpStatsSnapshot,
    sync: Option<&AvSyncSnapshot>,
) -> String {
    let latency = format!(
        "{{\"samples\":{},\"p50_ns\":{},\"p99_ns\":{},\"max_ns\":{},\"mean_ns\":{}}}",
        s.latency.samples,
        json_u64(s.latency.p50_ns),
        json_u64(s.latency.p99_ns),
        json_u64(s.latency.max_ns),
        json_u64(s.latency.mean_ns),
    );
    let avsync = match sync {
        Some(sync) => format!(
            "{{\"basis\":{},\"refusal\":{},\"skew_ns\":{},\"mean_ns\":{},\"min_ns\":{},\
             \"max_ns\":{},\"samples\":{},\"expected_ns\":{},\"departure_ns\":{},\
             \"tolerance_ns\":{},\"within_tolerance\":{},\
             \"video_reports\":{},\"audio_reports\":{}}}",
            match sync.basis {
                Some(basis) => json::escape(&basis.to_string()),
                None => "null".to_string(),
            },
            match sync.refusal {
                Some(reason) => json::escape(&reason.to_string()),
                None => "null".to_string(),
            },
            json_i64(sync.skew_ns),
            json_i64(sync.mean_ns),
            json_i64(sync.min_ns),
            json_i64(sync.max_ns),
            sync.samples,
            sync.expected_ns,
            json_i64(sync.departure_ns()),
            sync.tolerance_ns,
            match sync.within_tolerance() {
                Some(v) => v.to_string(),
                None => "null".to_string(),
            },
            sync.video_reports,
            sync.audio_reports,
        ),
        None => "null".to_string(),
    };
    format!(
        "{{\"kind\":\"audio\",\"elapsed_ms\":{},\"packets_delivered\":{},\
         \"packets_ignored_flow\":{},\"packets_wrong_payload_type\":{},\
         \"packets_duplicate\":{},\"packets_reordered\":{},\"packets_recovered\":{},\
         \"packets_lost\":{},\"packets_lost_net\":{},\"packets_lost_at_join\":{},\
         \"loss_events\":{},\"parse_errors_rtp\":{},\"payload_errors\":{},\
         \"packets_dropped_no_buffer\":{},\"packets_dropped_consumer\":{},\
         \"sequence_resyncs\":{},\"sample_frames_delivered\":{},\
         \"rx\":{{\"packets\":{},\"bytes\":{},\"drops_pool_exhausted\":{},\
         \"drops_queue_full\":{},\"recv_errors\":{},\"truncated\":{},\
         \"rx_time_fallbacks\":{},\"packets_ignored_flow\":{},\"drops_bad_checksum\":{},\
         \"drops_bpf_kernel\":{}}},\
         \"rtcp\":{{\"reports_video\":{},\"reports_audio\":{},\"packets_received\":{},\
         \"packets_without_report\":{},\"packets_ignored_flow\":{},\"parse_errors\":{}}},\
         \"latency\":{latency},\"avsync\":{avsync}}}\n",
        elapsed.as_millis() as u64,
        s.packets_delivered,
        s.packets_ignored_flow,
        s.packets_wrong_payload_type,
        s.packets_duplicate,
        s.packets_reordered,
        s.packets_recovered,
        s.packets_lost,
        s.packets_lost_net(),
        s.packets_lost_at_join,
        s.loss_events,
        s.parse_errors_rtp,
        s.payload_errors,
        s.packets_dropped_no_buffer,
        s.packets_dropped_consumer,
        s.sequence_resyncs,
        s.sample_frames_delivered,
        s.rx.packets,
        s.rx.bytes,
        s.rx.drops_pool_exhausted,
        s.rx.drops_queue_full,
        s.rx.recv_errors,
        s.rx.truncated,
        s.rx.rx_time_fallbacks,
        s.rx.packets_ignored_flow,
        s.rx.drops_bad_checksum,
        s.rx.drops_bpf_kernel,
        r.reports_video,
        r.reports_audio,
        r.packets_received,
        r.packets_without_report,
        r.packets_ignored_flow,
        r.parse_errors,
    )
}

/// One compact, human-readable line per stats tick.
fn render_text(
    elapsed: Duration,
    name: &str,
    s: &SessionStatsSnapshot,
    d: &DrainSnapshot,
) -> String {
    format!(
        "[{:>8.2}s] {name}: frames {} ok / {} damaged / {} at_teardown / {} at_join / {} dropped \
         (consumer {}, no_buffer {}, partial_start {}, raster_mismatch {}) | packets {} placed / {} lost ({} at_join, \
         {} events) | rx {} pkts, \
         {} drops, {} kernel-tap drops, {} fallbacks | resyncs {} | {} | latency p50 {} p99 {} | \
         session {} stalls (worst {}), rx queue peak {}\n",
        elapsed.as_secs_f64(),
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_damaged_at_join,
        s.frames_dropped(),
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_partial_start,
        s.frames_dropped_raster_mismatch,
        s.packets_placed,
        s.packets_lost,
        s.packets_lost_at_join,
        s.loss_events,
        s.rx.packets,
        s.rx.drops(),
        s.rx.drops_bpf_kernel,
        s.rx.rx_time_fallbacks,
        s.sequence_resyncs,
        render_rate(&s.rate),
        millis(s.latency.p50_ns),
        millis(s.latency.p99_ns),
        d.stalls,
        millis(Some(d.stall_max_ns)),
        d.queue_depth_max,
    )
}

/// The clock line: what the sender's rate measured out at, and how far its
/// clock is from ours (ADR 0010 decision 1). Dashes while the estimator is
/// still gathering a baseline — the state is printed alongside so a dash
/// reads as "not yet", not as "zero".
fn render_rate(rate: &lunalux_stream::RateEstimate) -> String {
    match (rate.source_fps(), rate.drift_ppm()) {
        (Some(fps), Some(drift)) => format!(
            "rate {fps:.4} fps, drift {drift:+.1} ppm, media {} ({}{})",
            match rate.media_ppm() {
                Some(media) => format!("{media:+.1} ppm"),
                None => "-- ppm".to_string(),
            },
            rate.state,
            if rate.resets > 0 {
                format!(", {} resets", rate.resets)
            } else {
                String::new()
            }
        ),
        _ => format!("rate -- ({})", rate.state),
    }
}

fn millis(ns: Option<u64>) -> String {
    match ns {
        Some(ns) => format!("{:.1}ms", ns as f64 / 1e6),
        None => "--".to_string(),
    }
}

/// A `u64` or JSON `null`.
fn json_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

/// An `i64` or JSON `null`.
fn json_i64(value: Option<i64>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

/// One JSON object per stats tick, newline-terminated (JSON Lines) so a
/// consumer can tail and parse `probe live --json` line by line. Field
/// names mirror [`SessionStatsSnapshot`] exactly — the ratified counter
/// names frame-model.md fixes.
fn render_json(
    elapsed: Duration,
    name: &str,
    s: &SessionStatsSnapshot,
    d: &DrainSnapshot,
) -> String {
    let last_loss = match s.last_loss {
        Some(l) => format!(
            "{{\"at_ext_seq\":{},\"missing\":{}}}",
            l.at_ext_seq, l.missing
        ),
        None => "null".to_string(),
    };
    // The two structured members mirror `SessionStatsSnapshot`'s own
    // sub-structs, field for field, exactly as `rx` already does.
    let rate = format!(
        "{{\"state\":\"{}\",\"source_period_ns\":{},\"media_ppb\":{},\"drift_ppb\":{},\
         \"baseline_frames\":{},\"resets\":{}}}",
        s.rate.state,
        json_u64(s.rate.source_period_ns),
        json_i64(s.rate.media_ppb),
        json_i64(s.rate.drift_ppb),
        s.rate.baseline_frames,
        s.rate.resets,
    );
    // Why the drain figures are here at all: M2-09's residual loss was
    // entirely `rx.drops_queue_full`, and nothing in the artifact could say
    // whether the session thread had been starved, blocked, or simply
    // outrun. Now it can.
    let drain = format!(
        "{{\"iterations\":{},\"busy_ns\":{},\"stalls\":{},\"stall_max_ns\":{},\
         \"stall_total_ns\":{},\"queue_depth_max\":{},\"frame_handoffs\":{},\
         \"frame_handoff_max_ns\":{},\"frame_handoff_total_ns\":{}}}",
        d.iterations,
        d.busy_ns,
        d.stalls,
        d.stall_max_ns,
        d.stall_total_ns,
        d.queue_depth_max,
        d.frame_handoffs,
        d.frame_handoff_max_ns,
        d.frame_handoff_total_ns,
    );
    let raster_mismatch = match s.raster_mismatch {
        Some((width, height)) => format!("{{\"width\":{width},\"height\":{height}}}"),
        None => "null".to_string(),
    };
    let latency = format!(
        "{{\"samples\":{},\"p50_ns\":{},\"p99_ns\":{},\"max_ns\":{},\"mean_ns\":{}}}",
        s.latency.samples,
        json_u64(s.latency.p50_ns),
        json_u64(s.latency.p99_ns),
        json_u64(s.latency.max_ns),
        json_u64(s.latency.mean_ns),
    );
    format!(
        "{{\"elapsed_ms\":{},\"name\":{},\"packets_placed\":{},\"packets_ignored_flow\":{},\
         \"packets_wrong_payload_type\":{},\"packets_duplicate\":{},\"packets_too_late\":{},\
         \"packets_dropped_no_frame\":{},\"packets_reordered\":{},\"packets_lost\":{},\
         \"packets_lost_at_join\":{},\
         \"loss_events\":{},\"last_loss\":{last_loss},\"parse_errors_rtp\":{},\
         \"parse_errors_srd\":{},\"placement_errors\":{},\"frames_completed\":{},\
         \"frames_damaged\":{},\"frames_damaged_at_teardown\":{},\"frames_damaged_at_join\":{},\
         \"frames_dropped_consumer\":{},\"frames_dropped_no_buffer\":{},\
         \"frames_dropped_partial_start\":{},\"frames_dropped_raster_mismatch\":{},\
         \"raster_mismatch\":{raster_mismatch},\"sequence_resyncs\":{},\
         \"rx\":{{\"packets\":{},\"bytes\":{},\"drops_pool_exhausted\":{},\
         \"drops_queue_full\":{},\"recv_errors\":{},\"truncated\":{},\"rx_time_fallbacks\":{},\
         \"packets_ignored_flow\":{},\"drops_bad_checksum\":{},\"drops_bpf_kernel\":{},\
         \"rejoins\":{}}},\
         \"rate\":{rate},\"latency\":{latency},\"drain\":{drain}}}\n",
        elapsed.as_millis() as u64,
        json::escape(name),
        s.packets_placed,
        s.packets_ignored_flow,
        s.packets_wrong_payload_type,
        s.packets_duplicate,
        s.packets_too_late,
        s.packets_dropped_no_frame,
        s.packets_reordered,
        s.packets_lost,
        s.packets_lost_at_join,
        s.loss_events,
        s.parse_errors_rtp,
        s.parse_errors_srd,
        s.placement_errors,
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_damaged_at_join,
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_partial_start,
        s.frames_dropped_raster_mismatch,
        s.sequence_resyncs,
        s.rx.packets,
        s.rx.bytes,
        s.rx.drops_pool_exhausted,
        s.rx.drops_queue_full,
        s.rx.recv_errors,
        s.rx.truncated,
        s.rx.rx_time_fallbacks,
        s.rx.packets_ignored_flow,
        s.rx.drops_bad_checksum,
        s.rx.drops_bpf_kernel,
        s.rx.rejoins,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_drops_at_all_is_explained() {
        assert!(!has_unexplained_drops(&SessionStatsSnapshot::default()));
    }

    #[test]
    fn partial_start_and_consumer_drops_alone_are_explained() {
        let s = SessionStatsSnapshot {
            frames_dropped_partial_start: 1,
            frames_dropped_consumer: 5,
            ..Default::default()
        };
        assert!(!has_unexplained_drops(&s));
    }

    #[test]
    fn a_teardown_flushed_frame_alone_is_explained() {
        let s = SessionStatsSnapshot {
            frames_damaged_at_teardown: 1,
            ..Default::default()
        };
        assert!(!has_unexplained_drops(&s));
    }

    #[test]
    fn packet_loss_is_unexplained() {
        let s = SessionStatsSnapshot {
            packets_lost: 1,
            ..Default::default()
        };
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn a_damaged_frame_is_unexplained() {
        let s = SessionStatsSnapshot {
            frames_damaged: 1,
            ..Default::default()
        };
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn rx_level_drops_are_unexplained() {
        let mut s = SessionStatsSnapshot::default();
        s.rx.drops_queue_full = 1;
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn json_line_is_well_formed_and_carries_ratified_field_names() {
        let s = SessionStatsSnapshot::default();
        let line = render_json(
            Duration::from_millis(1500),
            "SDI 1",
            &s,
            &DrainSnapshot::default(),
        );
        assert!(line.starts_with('{'));
        assert!(line.ends_with("}\n"));
        assert!(line.contains("\"elapsed_ms\":1500"));
        assert!(line.contains("\"name\":\"SDI 1\""));
        assert!(line.contains("\"frames_completed\":0"));
        assert!(line.contains("\"frames_damaged_at_teardown\":0"));
        assert!(line.contains("\"last_loss\":null"));
        assert!(line.contains("\"rx\":{"));
        // The clock figures: absent means null, never a confident zero.
        assert!(line.contains("\"rate\":{\"state\":\"settling\""));
        assert!(line.contains("\"drift_ppb\":null"));
        assert!(line.contains("\"latency\":{\"samples\":0"));
        assert!(line.contains("\"p99_ns\":null"));
    }

    /// A measured session prints its clock figures rather than dashes,
    /// and the text line names all three (ADR 0010 decision 1).
    #[test]
    fn a_measured_rate_and_latency_reach_both_renderings() {
        let s = SessionStatsSnapshot {
            rate: lunalux_stream::RateEstimate {
                state: lunalux_stream::RateState::Locked,
                source_period_ns: Some(16_683_333),
                media_ppb: Some(-999_001),
                drift_ppb: Some(50_400),
                baseline_frames: 1234,
                resets: 2,
            },
            latency: lunalux_stream::LatencySnapshot {
                samples: 600,
                p50_ns: Some(16_700_000),
                p99_ns: Some(19_100_000),
                max_ns: Some(23_400_000),
                mean_ns: Some(16_800_000),
            },
            ..Default::default()
        };

        // A session thread that stalled twice, for the queue-pressure half
        // of the line: these are the figures M2-10 added, and a run that
        // reported them as zero when they were not would be worse than one
        // that never reported them.
        let d = DrainSnapshot {
            iterations: 100_000,
            busy_ns: 330_000_000,
            stalls: 2,
            stall_max_ns: 10_110_000,
            stall_total_ns: 15_000_000,
            queue_depth_max: 3792,
            frame_handoffs: 300,
            frame_handoff_max_ns: 117_200,
            frame_handoff_total_ns: 960_000,
        };
        let text = render_text(Duration::from_secs(5), "SDI 1", &s, &d);
        assert!(text.contains("rate 59.9401 fps"), "{text}");
        assert!(text.contains("drift +50.4 ppm"), "{text}");
        assert!(text.contains("media -999.0 ppm"), "{text}");
        assert!(text.contains("locked, 2 resets"), "{text}");
        assert!(text.contains("latency p50 16.7ms p99 19.1ms"), "{text}");
        assert!(text.contains("session 2 stalls (worst 10.1ms)"), "{text}");
        assert!(text.contains("rx queue peak 3792"), "{text}");

        let json = render_json(Duration::from_secs(5), "SDI 1", &s, &d);
        assert!(json.contains("\"drift_ppb\":50400"), "{json}");
        assert!(json.contains("\"media_ppb\":-999001"), "{json}");
        assert!(json.contains("\"baseline_frames\":1234"), "{json}");
        assert!(json.contains("\"p99_ns\":19100000"), "{json}");
        assert!(json.contains("\"drain\":{\"iterations\":100000"), "{json}");
        assert!(json.contains("\"stall_max_ns\":10110000"), "{json}");
        assert!(json.contains("\"queue_depth_max\":3792"), "{json}");
        assert!(json.ends_with("}\n"), "{json}");
    }

    #[test]
    fn a_name_with_special_characters_does_not_break_the_json_line() {
        let s = SessionStatsSnapshot::default();
        let line = render_json(
            Duration::ZERO,
            "weird \"name\"\nhere",
            &s,
            &DrainSnapshot::default(),
        );
        assert!(line.contains("\"name\":\"weird \\\"name\\\"\\nhere\""));
    }
}
