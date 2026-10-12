//! The wall's sound, leaving as its own ST 2110-30 sender (MV-11).
//!
//! The owner, at the bench on 2026-09-26: *"Multiview output also has no
//! sound."* This is it: whichever tile is being heard — the one with the
//! speaker mark — is carried on from its receive session to here, and sent.
//!
//! ```text
//!   tile's sound ─▶ its pump ─┬─▶ the speakers (when it is heard)
//!                             └─▶ SoundTap ─▶ this sender ─▶ 2110-30
//! ```
//!
//! # Its own sender, paired by session
//!
//! A spec 2110 device routes essences separately, so the sound is a sender
//! of its own on the machine's node, not an `m=audio` inside the picture's
//! description. Bench's audio-follow finds a picture's sound by what the
//! source says (N-16): here, **the session its transport file shares with
//! the uncompressed picture's** — the same `o=` line, which is the OBS
//! output's arrangement too. So a converter routed to the -20 wall from
//! Connections gets its sound with it, with nothing typed. The sound is cut
//! from the -20's session rather than the compressed one's because the -20
//! wall is the one a converter watches; a LunaLux receiver of the
//! compressed wall routes the sound by hand, which is always possible.
//!
//! # The two shapes
//!
//! The OBS output's, by the same names ([`Shape`]): standard (two channels,
//! 1 ms — the heard pair) for any 2110 receiver, and SDI embed (sixteen
//! channels at 125 µs — the heard tile's channels where they came from) for
//! a Blackmagic converter, which embeds nothing else.
//!
//! # Stopped means stopped
//!
//! A controller's IS-05 stop ends the session — a 2110-30 sender pulls
//! sound on its own clock and would otherwise keep sending silence — and a
//! start opens it again with the same description.

use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_stream::{AudioConfig, AudioSource, Engine, Sender, SenderConfig, SenderStatsSnapshot};
use lunalux_view::audio::{Carve, SoundTap, SoundTapStats};
use st2110_core::audio::{AudioFormat, SampleFormat};

use crate::saved::Shape;

/// How often the sender's thread looks at whether a controller wants it on.
const FOLLOW: Duration = Duration::from_millis(100);

/// What the sound output needs to know.
pub struct ReSend30Options {
    pub destination: SocketAddrV4,
    pub interface: Option<String>,
    pub shape: Shape,
    /// The key the node remembers this sender by (ADR 0022).
    pub key: String,
    /// What a controller sees.
    pub label: String,
    /// Skip the node entirely; the sound still goes where it was told.
    pub no_nmos: bool,
    pub node_service_port: u16,
    /// Whether the transmission starts on, for a run with no controller in
    /// it. A controller's activation still wins afterwards.
    pub start_enabled: bool,
    /// The uncompressed picture's description, when that output is
    /// running: the session this sound's is cut from, so audio-follow pairs
    /// the two.
    pub picture_sdp: Option<String>,
}

/// The running sound output.
pub struct ReSend30 {
    tap: Arc<SoundTap>,
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Owns the engine and whichever session is running, and starts or
    /// stops it as `enabled` says.
    runner: Option<JoinHandle<()>>,
    /// Dropped before the runner is joined, which ends the node's hold on
    /// a sender that is going away.
    node: Option<crate::nmos_sender::SenderPresence>,
    sdp: String,
    destination: SocketAddrV4,
    shape: Shape,
    clock: String,
    /// What the running session has sent, as of the runner's last look.
    stats: Arc<Mutex<SenderStatsSnapshot>>,
    paired: bool,
}

/// The sender's samples: whatever the tap holds.
struct TapSource(Arc<SoundTap>);

impl AudioSource for TapSource {
    fn fill(&mut self, _at: u64, samples: &mut [i32]) {
        self.0.take(samples);
    }
}

impl ReSend30 {
    /// Configure the sound sender and start it.
    ///
    /// The session is opened here even when the output starts stopped: its
    /// description names the address it leaves from, which only an open
    /// socket knows, and a controller has to be handed the description
    /// before it can start anything. A stopped output closes it again
    /// before it is advertised.
    pub fn start(options: &ReSend30Options) -> Result<Self, String> {
        let (timebase, clock) = crate::clock::timebase();
        let mut engine = Engine::new(timebase);
        let format = AudioFormat::new(SampleFormat::L24, 48_000, options.shape.channels())
            .map_err(|e| format!("the wall's sound format: {e}"))?;
        let tap = SoundTap::new(
            format.sample_rate,
            format.channels,
            format.sample.full_scale(),
            match options.shape {
                Shape::Standard => Carve::Pair(0),
                Shape::SdiEmbed => Carve::Straight,
            },
        );
        let config = sender_config(options, format)?;
        let paired = options.picture_sdp.is_some();
        let sender = engine
            .add_sender_with_audio(config.clone(), Box::new(TapSource(Arc::clone(&tap))))
            .map_err(|e| format!("the wall's sound sender would not start: {e}"))?;
        let sdp = sender.sdp();
        let enabled = Arc::new(AtomicBool::new(options.start_enabled));
        let stats = Arc::new(Mutex::new(sender.stats()));
        let sender = if options.start_enabled {
            Some(sender)
        } else {
            engine.stop_sender(sender.id());
            None
        };

        let stop = Arc::new(AtomicBool::new(false));
        let runner = {
            let (enabled, stop, stats, tap) = (
                Arc::clone(&enabled),
                Arc::clone(&stop),
                Arc::clone(&stats),
                Arc::clone(&tap),
            );
            std::thread::Builder::new()
                .name("lunalux-multiview-resend30".into())
                .spawn(move || follow(engine, sender, config, tap, &enabled, &stop, &stats))
                .map_err(|e| format!("the sound output's thread: {e}"))?
        };

        let node = (!options.no_nmos).then(|| {
            let counting = Arc::clone(&stats);
            crate::nmos_sender::SenderPresence::attach(
                crate::nmos_sender::Advert {
                    key: &options.key,
                    label: &options.label,
                    description: "The sound of the tile being heard on the LunaLux multiviewer \
                                  on this machine, as an ST 2110-30 flow",
                    sdp: &sdp,
                    interface: options.interface.as_deref(),
                    node_service_port: options.node_service_port,
                    what: "sound",
                },
                Arc::clone(&enabled),
                Box::new(move || {
                    let stats = counting.lock().map(|s| *s).unwrap_or_default();
                    format!("{} packets so far", stats.packets_queued)
                }),
            )
        });

        lunalux_log::say!(
            "lunalux-multiview: sending the heard tile's sound to {} ({}), {clock}{}",
            options.destination,
            shape_words(options.shape),
            if paired {
                "; paired with the uncompressed wall"
            } else {
                "; the uncompressed wall is off, so nothing routes the sound with a picture"
            },
        );

        Ok(Self {
            tap,
            enabled,
            stop,
            runner: Some(runner),
            node,
            sdp,
            destination: options.destination,
            shape: options.shape,
            clock,
            stats,
            paired,
        })
    }

    /// Where the heard tile's sound goes: its pump offers into this.
    pub fn tap(&self) -> &Arc<SoundTap> {
        &self.tap
    }

    /// Carry this pair of the heard sound (a standard output), from the
    /// next packet. An SDI embed carries every channel and ignores it.
    pub fn set_pair(&self, pair: u32) {
        if self.shape == Shape::Standard {
            self.tap.set_carve(Carve::Pair(pair));
        }
    }

    pub fn sdp(&self) -> String {
        self.sdp.clone()
    }

    pub fn destination(&self) -> SocketAddrV4 {
        self.destination
    }

    pub fn shape(&self) -> Shape {
        self.shape
    }

    pub fn clock(&self) -> &str {
        &self.clock
    }

    /// Whether its description is cut from the uncompressed wall's session.
    pub fn paired(&self) -> bool {
        self.paired
    }

    /// Whether the transmission is on — off when a controller stopped it.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> SenderStatsSnapshot {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }

    pub fn tap_stats(&self) -> SoundTapStats {
        self.tap.stats()
    }

    pub fn nmos(&self) -> Option<String> {
        self.node
            .as_ref()
            .and_then(crate::nmos_sender::SenderPresence::identity)
    }

    /// What a controller calls it from now on (N-28) — the stream itself
    /// goes on as it was.
    pub fn relabel(&self, label: &str) {
        if let Some(node) = &self.node {
            node.relabel(label);
        }
    }
}

impl Drop for ReSend30 {
    fn drop(&mut self) {
        // Off the node first, so a controller never sees a sender whose
        // session has already gone.
        self.node.take();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(runner) = self.runner.take() {
            let _ = runner.join();
        }
    }
}

/// The session's whole life: on while `enabled`, off while not, until told
/// to stop. The engine lives here so the session it owns is only ever
/// started and stopped on this thread.
fn follow(
    mut engine: Engine,
    mut sender: Option<Sender>,
    config: SenderConfig,
    tap: Arc<SoundTap>,
    enabled: &AtomicBool,
    stop: &AtomicBool,
    stats: &Mutex<SenderStatsSnapshot>,
) {
    while !stop.load(Ordering::Relaxed) {
        let wanted = enabled.load(Ordering::Relaxed);
        match (&sender, wanted) {
            (None, true) => {
                match engine
                    .add_sender_with_audio(config.clone(), Box::new(TapSource(Arc::clone(&tap))))
                {
                    Ok(started) => sender = Some(started),
                    Err(e) => {
                        lunalux_log::say!(
                            "lunalux-multiview: the sound output would not start: {e}"
                        );
                        // Said once, and not tried again until asked again.
                        enabled.store(false, Ordering::Relaxed);
                    }
                }
            }
            (Some(_), false) => {
                if let Some(stopped) = sender.take() {
                    if let (Some(last), Ok(mut slot)) =
                        (engine.stop_sender(stopped.id()), stats.lock())
                    {
                        *slot = last;
                    }
                }
            }
            _ => {}
        }
        if let (Some(running), Ok(mut slot)) = (&sender, stats.lock()) {
            *slot = running.stats();
        }
        std::thread::sleep(FOLLOW);
    }
    if let Some(running) = sender.take() {
        engine.stop_sender(running.id());
    }
}

/// What the sound sender is.
fn sender_config(options: &ReSend30Options, format: AudioFormat) -> Result<SenderConfig, String> {
    let audio = AudioConfig::new(options.destination)
        .with_format(format)
        .with_ptime_ns(options.shape.ptime_ns());
    let mut config = SenderConfig::audio_only(audio)
        .map_err(|e| format!("the wall's sound sender configuration: {e}"))?;
    config.name = format!("lunalux multiview — {}", options.label);
    config.interface = match &options.interface {
        Some(name) => lunalux_net::InterfaceSelector::Name(name.clone()),
        None => lunalux_net::InterfaceSelector::Default,
    };
    config.multicast_loop = options.destination.ip().is_multicast();
    // The pairing (N-16): an audio-only sender's own SSRC field names
    // nothing on the wire — its packets carry the essence's — and is what
    // its description's `o=` session id is made of. Given the picture's,
    // the two descriptions are one session from one address, which is what
    // audio-follow reads.
    if let Some(session) = options.picture_sdp.as_deref().and_then(session_id) {
        config.ssrc = session;
    }
    Ok(config)
}

/// The session id of a description's `o=` line, as the number a LunaLux
/// sender makes it from.
fn session_id(sdp: &str) -> Option<u32> {
    lunalux_sdp::parse(sdp)
        .ok()?
        .description
        .origin
        .sess_id
        .parse()
        .ok()
}

/// A shape in the log's words.
fn shape_words(shape: Shape) -> &'static str {
    match shape {
        Shape::Standard => "standard: 2 channels, 1 ms — the heard pair",
        Shape::SdiEmbed => "SDI embed: 16 channels, 125 µs — the heard tile's channels in place",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn options(picture_sdp: Option<String>, shape: Shape) -> ReSend30Options {
        ReSend30Options {
            destination: SocketAddrV4::new(Ipv4Addr::LOCALHOST, lunalux_ports::free_ports(2)),
            interface: None,
            shape,
            key: "wall-sound".into(),
            label: "multiview.PGM sound".into(),
            no_nmos: true,
            node_service_port: 1,
            start_enabled: true,
            picture_sdp,
        }
    }

    /// The shapes are the OBS output's: two channels at 1 ms, sixteen at
    /// 125 µs.
    #[test]
    fn each_shape_describes_what_it_sends() {
        for (shape, rtpmap, ptime) in [
            (Shape::Standard, "L24/48000/2", "a=ptime:1"),
            (Shape::SdiEmbed, "L24/48000/16", "a=ptime:0.125"),
        ] {
            let format = AudioFormat::new(SampleFormat::L24, 48_000, shape.channels()).unwrap();
            let config = sender_config(&options(None, shape), format).expect("a config");
            let sdp = config.to_sdp_string(
                Ipv4Addr::LOCALHOST,
                &lunalux_timebase::ClockQuality::free_running("test"),
            );
            assert!(sdp.contains(rtpmap), "{sdp}");
            assert!(sdp.contains(ptime), "{sdp}");
            assert!(!sdp.contains("m=video"), "{sdp}");
        }
    }

    /// Given the picture's description, the sound's `o=` is the picture's
    /// session from the same address — what Bench's audio-follow pairs by
    /// — and without one it is a session of its own.
    #[test]
    fn the_sound_is_cut_from_the_pictures_session() {
        let mut video = SenderConfig::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 20002),
            st2110_core::format::VideoFormat::ycbcr422_10(st2110_core::format::Colorimetry::Bt709),
            64,
            4,
            lunalux_sdp::model::Rational::new(60, 1),
        )
        .expect("a -20 picture");
        video.ssrc = 1_234_567;
        let picture = video.to_sdp_string(
            Ipv4Addr::LOCALHOST,
            &lunalux_timebase::ClockQuality::free_running("test"),
        );
        assert!(picture.contains("o=- 1234567 "), "{picture}");
        let format = AudioFormat::new(SampleFormat::L24, 48_000, 2).unwrap();
        let paired = sender_config(&options(Some(picture), Shape::Standard), format)
            .expect("a config")
            .to_sdp_string(
                Ipv4Addr::LOCALHOST,
                &lunalux_timebase::ClockQuality::free_running("test"),
            );
        assert!(paired.contains("o=- 1234567 "), "{paired}");
        assert!(paired.contains(" IN IP4 127.0.0.1"), "{paired}");
        let alone = sender_config(&options(None, Shape::Standard), format)
            .expect("a config")
            .to_sdp_string(
                Ipv4Addr::LOCALHOST,
                &lunalux_timebase::ClockQuality::free_running("test"),
            );
        assert!(!alone.contains("o=- 1234567 "), "{alone}");
    }
}
