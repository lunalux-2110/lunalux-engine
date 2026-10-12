//! LunaLux Pattern — test pattern / static image ST 2110-20 sender.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-pattern.md`. Generates color
//! bars, a solid color, a gradient with a burnt-in frame counter, or a
//! decoded PNG, packs it into 4:2:2 10-bit pgroups, and sends it as a real
//! stream through `lunalux-stream`'s `Engine`/`SenderConfig`/`Sender` path
//! (M4-02) — the same pacing and RTCP every other sender in this project
//! gets, none of it reimplemented here.

mod advertise;
mod channel_ident;
mod color;
mod compressed;
mod ident;
mod image;
mod in_use;
mod latency;
mod overlay;
mod parent_watch;
mod patterns;
mod stop_signal;
mod sync_test;
mod tone;
mod wav;

use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use lunalux_config::Config;
use lunalux_net::InterfaceSelector;
use lunalux_ptp_clock::HostClock;
use lunalux_sdp::model::{MediaType, Rational};
use lunalux_stream::{
    AudioConfig, CodedSenderStatsSnapshot, Engine, SenderConfig, SenderStatsSnapshot,
    TxPacerSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use channel_ident::ChannelIdent;
use compressed::{Compressed, CompressedOpts};
use overlay::{Overlay, OverlayPosition};
use patterns::{FrameContext, Pattern};
use st2110_core::audio::{AudioFormat, SampleFormat};
use tone::Tone;

/// LunaLux Pattern: a controllable, known ST 2110-20 test signal source.
#[derive(Parser)]
#[command(name = "pattern", version)]
struct Cli {
    /// Settings file to read instead of this machine's own
    /// (`~/Library/Application Support/LunaLux/config.toml` on macOS).
    /// Every flag below still overrides what it says.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Exit as soon as this pid is gone (P-03). Set automatically by
    /// `lunalux-bench` on every process it launches, so a sender never
    /// outlives a Bench that crashed instead of quitting; not meant to be
    /// typed by hand.
    #[arg(long, value_name = "PID", global = true, hide = true)]
    watch_parent: Option<u32>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// SMPTE-order vertical colour bars.
    Bars {
        /// Bar amplitude: 100 (full) or 75 (the classic EBU/SMPTE bars).
        #[arg(long, default_value_t = 100)]
        level: u8,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A single flat colour, by name (white/yellow/cyan/green/magenta/red/
    /// blue/black) or `#RRGGBB` hex.
    Solid {
        #[arg(long)]
        color: String,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A horizontal luma ramp with a burnt-in frame counter — every pixel
    /// differs from its neighbour, the pattern most likely to expose a
    /// reassembly bug.
    Gradient {
        #[command(flatten)]
        send: SendOpts,
    },
    /// A static PNG image (8-bit RGB only). `--size`, if given, must match
    /// the image's own dimensions.
    Image {
        path: PathBuf,
        #[command(flatten)]
        send: SendOpts,
    },
    /// An ST 2110-30 audio tone, with no picture.
    ///
    /// The audio counterpart of `bars`: a known, controllable signal for
    /// proving an audio path end to end. A video pattern can carry one
    /// too — see `--with-tone`, which is what an A/V sync check wants.
    Tone {
        /// Tone frequency in Hz. 1000 is the broadcast line-up
        /// reference; anything at or above half the sample rate is
        /// refused rather than aliased.
        #[arg(long, value_name = "HZ", default_value_t = tone::DEFAULT_FREQ_HZ)]
        freq: u32,
        /// Amplitude as a fraction of digital full scale. The default is
        /// -6 dBFS, which leaves headroom on both sides.
        #[arg(long, value_name = "FRACTION", default_value_t = tone::DEFAULT_AMPLITUDE)]
        amplitude: f64,
        /// Every channel in phase, as `--with-tone` sends it, instead of
        /// odd channels in antiphase. What a pattern row's own sound is
        /// sent as, now that it is a stream of its own (P-10): two
        /// antiphase channels summed by a mono monitor are silence.
        #[arg(long)]
        in_phase: bool,
        #[command(flatten)]
        audio: AudioOpts,
        #[command(flatten)]
        send: ToneSendOpts,
    },
    /// The beep-and-flash A/V sync reference: three short beeps and a
    /// fourth of another pitch, with a circle lighting on each and the
    /// fourth one visibly different.
    ///
    /// The standard broadcast lip-sync test, and the *human* half of the
    /// engine's A/V sync measurement — `probe live` and the viewer report
    /// the skew as a number, and this is how a person confirms it and
    /// catches what a number misses. Both essences come off one media
    /// clock, so any skew a viewer shows is the network's or the
    /// receiver's, never this generator's.
    SyncTest {
        /// Milliseconds between one blip and the next. Rounded up to a
        /// whole number of frames, because a circle can only appear *on*
        /// a frame and the picture is what the sound is aligned to.
        #[arg(long, value_name = "MS", default_value_t = sync_test::DEFAULT_PERIOD_MS)]
        period: u64,
        /// Blips to a bar. The last one is the accent — the sync point.
        #[arg(long, value_name = "N", default_value_t = sync_test::DEFAULT_PER_BAR)]
        per_bar: u32,
        /// How long each blip sounds, in milliseconds. The circle stays
        /// lit for the same time, rounded up to a frame.
        #[arg(long, value_name = "MS", default_value_t = sync_test::DEFAULT_BLIP_MS)]
        blip: u64,
        /// Pitch of the three ordinary blips, in Hz.
        #[arg(long, value_name = "HZ", default_value_t = sync_test::DEFAULT_FREQ_HZ)]
        freq: u32,
        /// Pitch of the accent — the fourth blip, the one to listen for.
        #[arg(long, value_name = "HZ", default_value_t = sync_test::DEFAULT_ACCENT_FREQ_HZ)]
        accent_freq: u32,
        /// Amplitude as a fraction of digital full scale.
        #[arg(long, value_name = "FRACTION", default_value_t = tone::DEFAULT_AMPLITUDE)]
        amplitude: f64,
        /// Add a ball that falls and lands on each blip, the way a
        /// clapperboard's arm does — the eye catches a landing far more
        /// sharply than it catches something switching on.
        #[arg(long)]
        bounce: bool,
        #[command(flatten)]
        audio: AudioOpts,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A large frame counter and a bar that steps once per frame — for
    /// reading the delay between two tiles of the same source.
    ///
    /// Send it with --codec and the same frames also leave compressed, so
    /// a wall can show them raw beside compressed. Read the delay two
    /// ways, and they must agree:
    ///
    /// - subtract the two counters;
    /// - count the ruler steps between the two bars.
    ///
    /// The strip along the bottom edge is the counter again, for machines.
    /// See scripts/lat01-latency-pair.sh for the one-line bench setup.
    Latency {
        /// Ruler steps before the bar wraps. At 60 fps the default sweeps
        /// twice a second; a delay longer than a sweep is still read off
        /// the counter.
        #[arg(long, default_value_t = latency::DEFAULT_STEPS)]
        steps: u32,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A grid of white lines over a dark field, scrolling down the frame.
    ///
    /// The pattern to reach for when the question is *timing*: a still
    /// picture hides a repeated or dropped frame, and a moving one puts
    /// every one of them on the screen.
    Grid {
        /// Pixels between grid lines. Every fourth line is drawn twice as
        /// thick, giving the eye a coarse reference to read the movement
        /// against.
        #[arg(long, default_value_t = 64, value_parser = parse_pitch)]
        pitch: u32,
        /// Rows to scroll per frame. Negative scrolls up; 0 holds the
        /// grid still, which is a legal thing to ask for.
        #[arg(long, default_value_t = 2, allow_negative_numbers = true)]
        scroll: i32,
        #[command(flatten)]
        send: SendOpts,
    },
}

/// `--pitch`, refused below [`patterns::GRID_MIN_PITCH`] rather than
/// silently clamped: someone who typed `--pitch 1` meant something, and a
/// solid white field is not it.
fn parse_pitch(s: &str) -> Result<u32, String> {
    let pitch: u32 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a whole number of pixels"))?;
    if pitch < patterns::GRID_MIN_PITCH {
        return Err(format!(
            "a pitch of {pitch} is below the {} that still reads as a grid",
            patterns::GRID_MIN_PITCH
        ));
    }
    Ok(pitch)
}

/// What the audio essence *is*, shared by `tone` and by `--with-tone`.
#[derive(Args, Clone)]
struct AudioOpts {
    /// Sample depth: 24 (ST 2110-30's default, L24) or 16 (L16).
    #[arg(long, value_name = "BITS", default_value_t = 24, value_parser = parse_depth)]
    depth: u32,
    /// Channels in the essence. Each carries the same tone, odd channels
    /// in antiphase, so a channel-order mistake is audible.
    #[arg(long, value_name = "N", default_value_t = 2)]
    channels: u16,
    /// Sample rate in Hz. ST 2110-30 is 48000.
    #[arg(long, value_name = "HZ", default_value_t = 48_000)]
    sample_rate: u32,
    /// Packet time in microseconds. 1000 (1 ms) is the 2110-30 default;
    /// 125 is the other standard one. A value that is not a whole number
    /// of samples at this rate is refused.
    #[arg(long, value_name = "US", default_value_t = 1000)]
    ptime_us: u64,
}

impl AudioOpts {
    /// The engine's audio format, or why this combination cannot be sent.
    fn format(&self) -> Result<AudioFormat, String> {
        let sample = match self.depth {
            16 => SampleFormat::L16,
            _ => SampleFormat::L24,
        };
        AudioFormat::new(sample, self.sample_rate, self.channels).map_err(|e| e.to_string())
    }

    /// The audio essence to send to `destination`.
    fn config(&self, destination: SocketAddrV4) -> Result<AudioConfig, String> {
        let format = self.format()?;
        let config = AudioConfig::new(destination)
            .with_format(format)
            .with_ptime_ns(self.ptime_us.saturating_mul(1_000));
        // Asked here, where the answer is still a sentence rather than a
        // session that will not start.
        config.samples_per_packet().map_err(|e| e.to_string())?;
        Ok(config)
    }
}

impl Default for AudioOpts {
    fn default() -> Self {
        Self {
            depth: 24,
            channels: 2,
            sample_rate: 48_000,
            ptime_us: 1000,
        }
    }
}

/// `--depth`, refused rather than silently rounded: someone who typed
/// `--depth 20` meant L20, which this engine does not implement.
fn parse_depth(s: &str) -> Result<u32, String> {
    match s.parse::<u32>() {
        Ok(16) => Ok(16),
        Ok(24) => Ok(24),
        Ok(other) => Err(format!(
            "a depth of {other} is not implemented: this engine sends L16 and L24"
        )),
        Err(_) => Err(format!("'{s}' is not a sample depth")),
    }
}

/// The send options `tone` takes: everything in [`SendOpts`] that is not
/// about a picture.
#[derive(Args)]
struct ToneSendOpts {
    /// Destination: a multicast group or a unicast address, with port.
    /// Defaults to the first group of the settings file's send range that
    /// no sender on this machine already uses.
    #[arg(long)]
    dest: Option<SocketAddrV4>,
    /// Where to write the generated SDP: a file path, or `-` for stdout.
    #[arg(long, value_name = "PATH")]
    sdp_out: Option<String>,
    /// Stop after this many seconds (omit to run until interrupted).
    #[arg(long)]
    duration: Option<f64>,
    /// Send on this interface, by kernel name (e.g. `en7`). Defaults to
    /// the settings file's interface.
    #[arg(long)]
    iface: Option<String>,
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Write this run's diagnostics to a JSON Lines file.
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    log: Option<Option<PathBuf>>,
    /// Emit stats lines as JSON (one object per line) instead of text.
    #[arg(long)]
    json: bool,
    /// Multicast TTL (ignored for a unicast destination).
    #[arg(long)]
    ttl: Option<u32>,
    /// Force multicast loopback (`IP_MULTICAST_LOOP`) on. Already on by
    /// default on Linux, so this machine's own walls can show it (LX-13).
    #[arg(long)]
    multicast_loop: bool,
    /// Sender name, used in the generated SDP's `s=` line.
    #[arg(long, default_value = "lunalux-tone")]
    name: String,
    #[command(flatten)]
    ptp: PtpOpts,
    #[command(flatten)]
    nmos: NmosOpts,
}

/// Advertising this stream on the machine's node, so a controller can
/// route from it (UI-04). On unless `--no-nmos`.
#[derive(Args)]
struct NmosOpts {
    /// What a controller calls this stream, before this machine's name:
    /// `--label "Channel ID"` shows up in Connections as
    /// `<machine> · Channel ID`. Defaults to `Pattern <dest>`. The same label
    /// next time is the same source, so a saved route still finds it.
    #[arg(long, value_name = "NAME")]
    label: Option<String>,
    /// Do not advertise this stream over NMOS. It still sends, and its SDP
    /// still works by hand; nothing can route from it in Connections.
    #[arg(long)]
    no_nmos: bool,
    /// The port of this machine's node service: LunaLux Bench's page port,
    /// not the NMOS node's (ADR 0022). Defaults to the settings file's
    /// `[bench] port`.
    #[arg(long, value_name = "PORT")]
    node_service_port: Option<u16>,
}

impl NmosOpts {
    /// Registers `sdp` on the machine's node for as long as the returned
    /// presence is held, or `None` under `--no-nmos`. `suffix` tells a
    /// second stream from the same run apart (the compressed twin).
    fn advertise(
        &self,
        settings: &Config,
        destination: SocketAddrV4,
        suffix: Option<&str>,
        description: String,
        sdp: String,
        interface: Option<String>,
    ) -> Option<advertise::Presence> {
        let base = self.base_label(destination);
        let label = match suffix {
            Some(suffix) => format!("{base} ({suffix})"),
            None => base,
        };
        self.attach(settings, label, description, sdp, interface)
    }

    /// The sound of a picture advertised with [`NmosOpts::advertise`], as
    /// a sender of its own: `<label>/Audio`, the way a converter names
    /// `SDI 1/Audio` (P-10).
    ///
    /// One sender carrying both essences was what this tool advertised
    /// before, and a converter's audio input routed to it was routed to a
    /// *video* sender: Connections called that route broken while the
    /// sound played (bench day 3), and an audio filter found nothing to
    /// patch. Both halves come from one description, so they share its
    /// `o=` line — the session Connections pairs a picture and its sound
    /// by (N-16).
    fn advertise_sound(
        &self,
        settings: &Config,
        destination: SocketAddrV4,
        description: String,
        sdp: String,
        interface: Option<String>,
    ) -> Option<advertise::Presence> {
        let label = advertise::sound_label(&self.base_label(destination));
        self.attach(settings, label, description, sdp, interface)
    }

    /// What a person calls the picture: `--label`, or where it is going.
    fn base_label(&self, destination: SocketAddrV4) -> String {
        self.label
            .clone()
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| advertise::default_label(destination))
            .trim()
            .to_string()
    }

    fn attach(
        &self,
        settings: &Config,
        label: String,
        description: String,
        sdp: String,
        interface: Option<String>,
    ) -> Option<advertise::Presence> {
        if self.no_nmos {
            return None;
        }
        // Advertised as on the wire, so a stop must take it off the node
        // at once rather than a lease later.
        stop_signal::install();
        Some(advertise::Presence::attach(advertise::Advert {
            label,
            description,
            sdp,
            interface,
            port: settings.bench_port(self.node_service_port),
        }))
    }
}

/// Where this run sends (P-08): `--dest` as given — said once when another
/// sender on this machine already sends to that group — or else the first
/// group of the send range that nothing here sends to. See [`in_use`].
fn destination(
    settings: &Config,
    flag: Option<SocketAddrV4>,
    nmos: &NmosOpts,
    twin: bool,
) -> SocketAddrV4 {
    let engine = settings.bench_port(nmos.node_service_port);
    match flag {
        // Under `--no-nmos` this stream's place on the node, if it has one,
        // is its launcher's: Settings registers each row's sender at the
        // row's group, then starts the pattern there with `--no-nmos`.
        // Asked, the engine would name this very stream as the other one.
        Some(dest) if nmos.no_nmos => dest,
        Some(dest) => {
            let senders = in_use::ask(engine).unwrap_or_default();
            if let Some(line) = in_use::sharing(dest, &senders) {
                lunalux_log::say!("{line}");
            }
            dest
        }
        None => match in_use::ask(engine) {
            Some(senders) => {
                let (dest, line) = in_use::choose(&settings.send.groups, &senders, twin);
                if let Some(line) = line {
                    lunalux_log::say!("{line}");
                }
                dest
            }
            None => settings.send_destination(None),
        },
    }
}

/// Locking this sender's media clock to **the machine's** PTP clock.
///
/// **This is a consumer of the host's clock, not a PTP client.** ADR 0030
/// moved the follower into the machine node service: one follower per
/// host, one PTP port on the network, locked continuously while the
/// operator has PTP switched on. `--ptp` used to mean "run a follower";
/// it now means "use the host clock service", and the sender reads its
/// disciplined estimate out of a shared memory page
/// (`interfaces/ptp-shared-clock.md`).
///
/// **Opt-in, and still deliberately so.** Without the flag a sender is
/// byte-identical to what it always was — the pattern tool is the
/// project's loopback and bench instrument, run constantly on machines
/// with no grandmaster at all, and every one of those invocations should
/// stay exactly what it was (`manual-paths-are-first-class`).
///
/// **With the flag and no service, it refuses** (ADR 0030 §7). That is a
/// change from PTP-02, which ran its own follower and free-ran loudly
/// when it could not lock. There is nothing for this process to try any
/// more: a clock it cannot reach is a switch somebody has to turn on, and
/// silently sending `localmac` to a converter that will accept the video
/// and refuse the audio is exactly the failure the bench day cost a day
/// to find.
#[derive(Args, Clone)]
struct PtpOpts {
    /// Send on this machine's PTP clock. Requires PTP to be switched on
    /// in LunaLux Bench's Settings; the interface and domain are that
    /// service's settings, not this tool's.
    #[arg(long)]
    ptp: bool,
    /// Seconds to wait for the host clock to be locked before
    /// free-running. Normally zero work: the service holds the lock, so a
    /// sender starts instantly (ADR 0030 §2). It matters only when PTP
    /// has just been switched on and is still acquiring.
    #[arg(long, value_name = "S", default_value_t = 10.0)]
    ptp_wait: f64,
}

/// Builds the timebase a sender will run on.
///
/// The clock is returned inside the timebase; there is no follower to
/// keep alive here any more, because there is no follower here.
/// `--sdp-only` (UI-07): the transport file a run with these flags would
/// write, written without starting one.
///
/// Built the way `Engine::add_sender_with_audio` builds it, step for step:
/// the same clock (`--ptp` or not, waited for the same way), one reading of
/// its quality, the same `localmac` fallback, and the `o=`/source-filter
/// address a socket bound the same way actually leaves from. Opening that
/// socket sends nothing. Only the session id in `o=` differs from the real
/// run's file, which no receiver reads.
fn describe_only(config: &SenderConfig, send: &SendOpts) -> Result<(), String> {
    let timebase = build_timebase(&send.ptp)?;
    let mut config = config.clone();
    if config.local_mac.is_none() {
        config.local_mac = lunalux_stream::host_clock_identity(&config.interface);
    }
    let socket = lunalux_net::TxSocket::open(
        &lunalux_net::TxSocketConfig::unicast(config.destination)
            .with_interface(config.interface.clone())
            .with_ttl(config.ttl)
            .with_multicast_loop(config.multicast_loop),
    )
    .map_err(|e| e.to_string())?;
    let origin = *socket.local_addr().ip();
    drop(socket);
    let sdp = config.to_sdp_string(origin, &timebase.quality());
    match send.sdp_out.as_deref() {
        Some("-") | None => print!("{sdp}"),
        Some(path) => std::fs::write(path, &sdp).map_err(|e| format!("{path}: {e}"))?,
    }
    Ok(())
}

fn build_timebase(opts: &PtpOpts) -> Result<Arc<dyn TimeBase>, String> {
    if !opts.ptp {
        return Ok(Arc::new(SystemTimeBase::new()));
    }
    let refusal = |e: lunalux_ptp_clock::ClockError| {
        if e.is_off() {
            format!(
                "ptp: {e}.\n\
                 (--ptp sends on this machine's PTP clock, which the LunaLux node service \
                 keeps locked. Drop --ptp to send free-running.)"
            )
        } else {
            format!(
                "ptp: {e}.\n\
                 (--ptp sends on this machine's PTP clock. Drop --ptp to send free-running.)"
            )
        }
    };
    let clock = HostClock::open().map_err(refusal)?;
    // A region is not a service. One left behind by a follower that was
    // killed rather than switched off still maps, still reads, and still
    // carries its last estimate — and sending on it would be declaring a
    // lock to a grandmaster nobody is talking to any more. So the first
    // read decides: alive is a clock, stale is a refusal, and the
    // difference is a sentence rather than a silence.
    clock.read().map_err(refusal)?;

    // Normally this returns on its first look — the service was already
    // locked long before this process started, which is the whole point
    // of ADR 0030 §2. It waits only when PTP has just been switched on.
    let waited = std::time::Duration::from_secs_f64(opts.ptp_wait.max(0.0));
    if clock.wait_for_lock(waited) {
        let published = clock.read().map_err(refusal)?;
        let gm = lunalux_ptp_clock::grandmaster_of(&published)
            .map(|g| format!("{} domain {}", g.identity, g.domain.unwrap_or(0)))
            .unwrap_or_else(|| "(unnamed)".to_string());
        eprintln!(
            "ptp: host clock locked to {gm}, offset within {:.1} us",
            published.error_ns as f64 / 1000.0
        );
    } else {
        // Loud, and still sends. A pattern that refuses to start because
        // the house clock has not settled yet is worse than one that says
        // what it is and free-runs — and unlike the service being *off*,
        // this is a state that fixes itself.
        eprintln!(
            "ptp: host clock NOT LOCKED after {:.0}s — free-running, SDP will say localmac",
            opts.ptp_wait
        );
    }
    Ok(Arc::new(clock.timebase()))
}

#[derive(Args)]
struct SendOpts {
    /// Frame geometry, WIDTHxHEIGHT. Defaults to 1920x1080, except for
    /// `image`, which defaults to the PNG's own size.
    #[arg(long, value_parser = parse_size)]
    size: Option<(u32, u32)>,
    /// Frame rate, whole frames per second. Fractional rates are out of
    /// scope until the ImagePro arrives to prove them against.
    #[arg(long, default_value_t = DEFAULT_RATE)]
    rate: u32,
    /// Destination: a multicast group or a unicast address, with port.
    /// Defaults to the first group of the settings file's send range that
    /// no sender on this machine already uses.
    #[arg(long)]
    dest: Option<SocketAddrV4>,
    /// Where to write the generated SDP: a file path, or `-` for stdout.
    #[arg(long, value_name = "PATH")]
    sdp_out: Option<String>,
    /// Write the SDP this run would send under, then exit — no session,
    /// no packet. The file is the one a real run with the same flags
    /// writes, so a controller can patch its receivers *before* the stream
    /// starts (Bench's Apply). `--codec`'s compressed twin is not described.
    #[arg(long)]
    sdp_only: bool,
    /// Overlay a moving diagonal band — reassembly stress content whose
    /// payload differs every frame and crosses packet boundaries as it
    /// moves.
    #[arg(long)]
    moving: bool,
    /// Stop after this many seconds (omit to run until interrupted).
    #[arg(long)]
    duration: Option<f64>,
    /// Send on this interface, by kernel name (e.g. `en7`). Defaults to
    /// the settings file's interface.
    #[arg(long)]
    iface: Option<String>,
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Write this run's diagnostics to a JSON Lines file: `--log` for the
    /// default location under this machine's results folder, or
    /// `--log <path>` for a file of your choosing. Off unless asked for,
    /// and costs the transmit path nothing when off.
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    log: Option<Option<PathBuf>>,
    /// Emit stats lines as JSON (one object per line) instead of text.
    #[arg(long)]
    json: bool,
    /// Multicast TTL (ignored for a unicast destination). Defaults to the
    /// settings file's send TTL.
    #[arg(long)]
    ttl: Option<u32>,
    /// Bytes of RTP payload per datagram (default 1208, which fits a
    /// 1500-byte MTU). Raising it is how jumbo frames are tested: at 8000
    /// a 1080p60 stream costs about a sixth of the packet rate. Both ends
    /// and every hop in between must have an MTU that fits it — this
    /// refuses a budget the sending interface cannot carry.
    #[arg(long, value_name = "BYTES")]
    payload_budget: Option<usize>,
    /// Force multicast loopback (`IP_MULTICAST_LOOP`) on. Already on by
    /// default on Linux, so this machine's own walls can show it (LX-13).
    #[arg(long)]
    multicast_loop: bool,
    /// Sender name, used in the generated SDP's `s=` line. Defaults to this
    /// machine and the pattern — `the-brain · Bars` — so that two machines'
    /// patterns on one wall are told apart at a glance (MV-09). The machine
    /// is the node label from the settings file, or the host name.
    #[arg(long)]
    name: Option<String>,
    #[command(flatten)]
    ptp: PtpOpts,
    #[command(flatten)]
    nmos: NmosOpts,
    /// Where to burn in the sender identity and running clock, or `off` to
    /// disable it. `off` reproduces this pattern's pre-overlay pixels
    /// exactly, which is what the golden-vector self-interop tests rely
    /// on.
    #[arg(long, value_enum, default_value_t = OverlayArg::TopLeft)]
    overlay: OverlayArg,
    /// Also send an ST 2110-30 tone, as a second `m=audio` section of the
    /// same description.
    ///
    /// One sender, one media clock: the tone is generated as a function of
    /// the same epoch the video grid is derived from, so picture and sound
    /// stay aligned however long the run lasts. This is the signal an A/V
    /// sync check wants.
    #[arg(long)]
    with_tone: bool,
    /// The `--with-tone` tone's frequency in Hz.
    #[arg(long, value_name = "HZ", default_value_t = tone::DEFAULT_FREQ_HZ)]
    tone_freq: u32,
    /// The `--with-tone` tone's amplitude as a fraction of full scale.
    #[arg(long, value_name = "FRACTION", default_value_t = tone::DEFAULT_AMPLITUDE)]
    tone_amplitude: f64,
    /// Where the `--with-tone` audio goes. Defaults to the video group,
    /// two ports along (the video flow's RTCP owns the port between).
    #[arg(long, value_name = "ADDR:PORT")]
    tone_dest: Option<SocketAddrV4>,
    /// Shape the `--with-tone` essence for SDI-embedding gear: 16 channels
    /// at a 125 us packet time.
    ///
    /// The Blackmagic 2110 converter's receiver *advertises* 2 channels at
    /// 1 ms as acceptable (its NMOS caps, and it returns 200 for the
    /// patch) but only actually embeds audio in its native shape — found
    /// at the bench 2026-09-21 after every 2ch/1ms carve produced silence.
    /// This flag is that finding, spelled as one switch.
    #[arg(long)]
    tone_embed: bool,
    /// Channels in the `--with-tone` essence. Defaults to 2, or 16 under
    /// `--tone-embed`; an explicit value beats both.
    #[arg(long, value_name = "N")]
    tone_channels: Option<u16>,
    /// The `--with-tone` packet time in microseconds. Defaults to 1000
    /// (the 2110-30 default), or 125 under `--tone-embed`; an explicit
    /// value beats both.
    #[arg(long, value_name = "US")]
    tone_ptime_us: Option<u64>,
    /// Put odd channels in antiphase — the wiring diagnostic, where a
    /// channel-order mistake is a sign flip. Off by default because two
    /// antiphase channels summed by a mono monitor are silence, which
    /// reads as "no audio" to anyone doing a presence check; the default
    /// tone is in phase on every channel, like the sync-test's blips.
    #[arg(long, conflicts_with_all = ["tone_ident", "audio_wav"])]
    tone_antiphase: bool,
    /// Make the --with-tone essence the channel identification signal
    /// instead of a steady tone: channel n announces itself as n beeps,
    /// and blinks a big "n" on the picture at the same time.
    ///
    /// Channels take turns, so only one ever sounds at a time. Any
    /// monitor — mono, stereo, one SDI pair at a time — picks each one
    /// out in turn.
    ///
    /// Read the number, do not count the beeps. The numeral in the
    /// middle of the frame IS the stream channel that is sounding, and it
    /// blinks once per beep so you can see they are the same one.
    ///
    /// The scheme: channel n sounds n pips of 60 ms, one every 300 ms.
    /// The first pip of a count is an octave up, so you can hear where a
    /// count begins. Then 0.7 s of rest, and the next channel counts.
    /// After the last channel, 1.5 s of rest and the cycle repeats.
    ///
    /// A whole cycle is about 54 s at 16 channels and 11 minutes at 64,
    /// so that is how long you may wait for one channel to come round.
    /// The banner prints the exact figure at start.
    ///
    /// This is how a converter's channel mapping gets measured instead of
    /// inferred: see "1" on the screen while SDI 3 is the channel
    /// beeping, and the mapping is known.
    /// See scripts/channel-map-check.sh.
    #[arg(long, requires = "with_tone")]
    tone_ident: bool,
    /// Send this WAV file as the audio essence, instead of a generated
    /// signal.
    ///
    /// PCM only, 48 kHz, 16- or 24-bit. The file's own channel count and
    /// bit depth become the essence's.
    ///
    /// Nothing is resampled, re-depthed, fanned out across channels or
    /// folded down. Anything this engine cannot send unaltered is refused
    /// by name, with the fix in the message.
    ///
    /// The file is read into memory at start and loops seamlessly, on the
    /// same media clock as the picture.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["with_tone", "tone_freq", "tone_amplitude"])]
    audio_wav: Option<PathBuf>,
    /// Also send these same frames compressed, as an ST 2110-22 stream
    /// through this codec (by id or media subtype, e.g. `pyrowave`).
    ///
    /// Every frame is rendered once and handed to both senders, so the two
    /// streams carry the same picture in the same frame slot. Show both in
    /// a wall and the compressed path's delay is on the screen — `latency`
    /// is the pattern made for reading it.
    ///
    /// Refused by name if no such codec loads. Without this flag nothing
    /// about the uncompressed stream changes.
    #[arg(long, value_name = "ID")]
    codec: Option<String>,
    /// Where to look for codec plugins, instead of this user's own codec
    /// directory.
    #[arg(long, value_name = "DIR", requires = "codec")]
    codec_dir: Option<PathBuf>,
    /// Where the compressed stream goes. Defaults to the next multicast
    /// group, same port (or, for a unicast --dest, four ports along).
    #[arg(long, value_name = "ADDR:PORT", requires = "codec")]
    codec_dest: Option<SocketAddrV4>,
    /// Where to write the compressed stream's SDP: a path, or `-` for
    /// stdout. Defaults to beside --sdp-out, named for the codec
    /// (`raw.sdp` → `raw-pyrowave.sdp`), or stdout after the raw SDP.
    #[arg(long, value_name = "PATH", requires = "codec")]
    codec_sdp_out: Option<String>,
    /// Target bits per pixel for the codec. C-01 measured generator
    /// content transparent at 0.4–1.1 and camera content usable at 4–6.
    #[arg(long, value_name = "BPP", default_value_t = 4.0)]
    codec_bpp: f64,
    /// Print what each phase of starting and stopping this sender cost, as
    /// one JSON object per line on stderr (P-04's instrument).
    ///
    /// Hidden because it is a measurement, not an operator control: the
    /// numbers only mean anything next to `scripts/p04-sender-startup.sh`
    /// and the evidence in `fixtures/validation/`.
    #[arg(long, hide = true)]
    startup_timing: bool,
}

/// `--overlay`'s CLI spelling. `Off` has no [`OverlayPosition`] counterpart
/// — there is nothing to draw for it, so [`OverlayArg::position`] maps it
/// to `None` rather than growing the position enum with a variant that
/// would have to be rejected everywhere else it's used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OverlayArg {
    Off,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl OverlayArg {
    fn position(self) -> Option<OverlayPosition> {
        match self {
            OverlayArg::Off => None,
            OverlayArg::TopLeft => Some(OverlayPosition::TopLeft),
            OverlayArg::TopRight => Some(OverlayPosition::TopRight),
            OverlayArg::BottomLeft => Some(OverlayPosition::BottomLeft),
            OverlayArg::BottomRight => Some(OverlayPosition::BottomRight),
        }
    }
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("'{s}' is not WIDTHxHEIGHT (e.g. 1920x1080)"))?;
    let width: u32 = w
        .parse()
        .map_err(|_| format!("'{s}': '{w}' is not a valid width"))?;
    let height: u32 = h
        .parse()
        .map_err(|_| format!("'{s}': '{h}' is not a valid height"))?;
    if width == 0 || height == 0 {
        return Err(format!("'{s}': width and height must both be nonzero"));
    }
    Ok((width, height))
}

fn main() -> ExitCode {
    // Before anything else, and before any thread exists: a signal mask
    // survives `exec`, and one inherited with TERM held is a pattern
    // nothing but SIGKILL can stop (N-19).
    stop_signal::accept_stops();
    let cli = Cli::parse();
    if let Some(parent_pid) = cli.watch_parent {
        parent_watch::watch(parent_pid);
    }
    match run(cli.command, cli.config.as_deref()) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("pattern: {msg}");
            ExitCode::FAILURE
        }
    }
}

impl Command {
    /// What this pattern is called when nobody named it, and the options
    /// that name goes into.
    ///
    /// `None` for the tone, which has no picture to be a tile on a wall and
    /// keeps its own name.
    fn naming(&mut self) -> Option<(&'static str, &mut SendOpts)> {
        Some(match self {
            Command::Bars { send, .. } => ("Bars", send),
            Command::Solid { send, .. } => ("Solid", send),
            Command::Gradient { send } => ("Gradient", send),
            Command::Image { send, .. } => ("Image", send),
            Command::Tone { .. } => return None,
            Command::SyncTest { send, .. } => ("Sync test", send),
            Command::Latency { send, .. } => ("Latency", send),
            Command::Grid { send, .. } => ("Grid", send),
        })
    }
}

impl SendOpts {
    /// The name the sender goes by — `--name`, or the default [`run`]
    /// filled in from the settings.
    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("lunalux-pattern")
    }
}

fn run(mut command: Command, config_path: Option<&Path>) -> Result<ExitCode, String> {
    let mut timing = StartupTiming::begin();
    // Read, never written: a CLI tool should not leave a settings file
    // behind as a side effect of sending one test pattern. LunaLux Bench,
    // the operator-facing app, is what creates it on first run.
    let settings = Config::open(config_path).map_err(|e| e.to_string())?;
    for warning in &settings.warnings {
        eprintln!("pattern: {} — {warning}", settings.path.display());
    }
    let settings_path = settings.path.clone();
    let settings = &settings.config;
    timing.mark("settings");

    // MV-09: an unnamed pattern is this machine's pattern, and says so.
    if let Some((kind, send)) = command.naming() {
        if send.name.is_none() {
            send.name = Some(settings.stream_name(kind));
        }
    }

    let (pattern, width, height, send, audio_plan) = match command {
        Command::Bars { level, send } => {
            let (width, height) = geometry_of(&send);
            (
                Pattern::bars(level, width),
                width,
                height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::Solid { color, send } => {
            let (width, height) = geometry_of(&send);
            let (y, cb, cr) = color::parse_color(&color)?;
            (
                Pattern::solid(y, cb, cr, width),
                width,
                height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::Gradient { send } => {
            let (width, height) = geometry_of(&send);
            (
                Pattern::gradient(width),
                width,
                height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::Image { path, send } => {
            let (image_width, image_height, pgroups) = image::load(&path)?;
            if let Some((width, height)) = send.size {
                if (width, height) != (image_width, image_height) {
                    return Err(format!(
                        "--size {width}x{height} does not match {}'s own {image_width}x{image_height}",
                        path.display()
                    ));
                }
            }
            (
                Pattern::image(pgroups),
                image_width,
                image_height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::Tone {
            freq,
            amplitude,
            in_phase,
            audio,
            send,
        } => {
            timing.mark("pattern");
            return run_tone(
                freq,
                amplitude,
                in_phase,
                audio,
                send,
                settings,
                &settings_path,
                timing,
            );
        }
        Command::Latency { steps, send } => {
            let (width, height) = geometry_of(&send);
            let latency = latency::Latency::new(width, height, send.rate, steps)?;
            (
                Pattern::latency(latency, width, height),
                width,
                height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::Grid {
            pitch,
            scroll,
            send,
        } => {
            let (width, height) = geometry_of(&send);
            (
                Pattern::grid(width, pitch, scroll),
                width,
                height,
                send,
                AudioPlan::FromFlags,
            )
        }
        Command::SyncTest {
            period,
            per_bar,
            blip,
            freq,
            accent_freq,
            amplitude,
            bounce,
            audio,
            send,
        } => {
            let (width, height) = geometry_of(&send);
            if let Some(flag) = [
                ("--with-tone", send.with_tone),
                ("--tone-ident", send.tone_ident),
                ("--audio-wav", send.audio_wav.is_some()),
            ]
            .into_iter()
            .find_map(|(flag, given)| given.then_some(flag))
            {
                return Err(format!(
                    "sync-test already sends audio — its beeps *are* the audio essence, and \
                     anything underneath them would drown the onset the test exists to make \
                     audible. Drop {flag}."
                ));
            }
            // The schedule is built here, before anything opens, because
            // it is the one value the picture and the sound must share —
            // and because a signal that cannot be generated honestly
            // should be a sentence, not a sender emitting something
            // almost right.
            let format = audio.format()?;
            let signal = sync_test::SyncSignal::new(
                &format,
                send.rate,
                period,
                per_bar,
                blip,
                freq,
                accent_freq,
                amplitude,
            )?;
            let test = sync_test::SyncTest::new(signal, width, height, bounce)?;
            (
                Pattern::sync_test(width, test),
                width,
                height,
                send,
                AudioPlan::Blips { signal, audio },
            )
        }
    };
    timing.mark("pattern");
    run_send(
        pattern,
        width,
        height,
        send,
        audio_plan,
        settings,
        &settings_path,
        timing,
    )
}

/// Which audio essence a video run carries.
///
/// `--with-tone` is a flag on every video pattern; `sync-test`'s beeps are
/// not a flag but the other half of the picture, so the choice is a value
/// the dispatch makes rather than a boolean [`run_send`] reads.
enum AudioPlan {
    /// Whatever `--with-tone` and its companions asked for, which is
    /// usually nothing.
    FromFlags,
    /// The sync test's blips, on the same schedule as the circles.
    Blips {
        signal: sync_test::SyncSignal,
        audio: AudioOpts,
    },
}

/// The geometry every picture but `image` takes when `--size` is not
/// given (P-10: the owner typed `gradient` and was told, one flag at a
/// time, to add `--size` and then `--rate`).
const DEFAULT_SIZE: (u32, u32) = (1920, 1080);

/// The rate every pattern takes when `--rate` is not given.
const DEFAULT_RATE: u32 = 60;

fn geometry_of(send: &SendOpts) -> (u32, u32) {
    send.size.unwrap_or(DEFAULT_SIZE)
}

/// One essence of a description, cut out as a complete file of its own:
/// the session lines (`o=` included) and that essence's `m=` section.
/// Every LunaLux sender writes its `c=`, `a=source-filter`, `a=ts-refclk`
/// and `a=mediaclk` per media section, so nothing needs rewriting — the
/// shape the OBS output's two cuts have (`lunalux-ffi`'s `only`). `None`
/// when the file carries no such essence, or does not parse.
fn only(sdp: &str, wanted: MediaType) -> Option<String> {
    let mut description = lunalux_sdp::parse(sdp).ok()?.description;
    description.media.retain(|media| media.media_type == wanted);
    (!description.media.is_empty()).then(|| description.to_sdp_string())
}

/// One audio essence, ready to hand to a session.
struct Essence {
    source: Box<dyn lunalux_stream::AudioSource>,
    /// The flow that carries it: a second `m=audio` section of the same
    /// description, on its own port.
    audio: AudioConfig,
    /// One phrase naming it, for the banner.
    note: String,
    /// The blinking channel numeral this essence wants on the picture:
    /// `Some` only for `--tone-ident`, whose whole claim is that what you
    /// see and what you hear are the same channel (AUD-02).
    visual: Option<ChannelIdent>,
}

/// The audio essence `--with-tone`, `--tone-ident` and `--audio-wav` ask
/// for. `None` when none of them was given, which is the usual case — a
/// video pattern sends no audio unless asked.
///
/// Built here, before the session opens, so an essence that cannot be
/// generated or read is a sentence rather than a sender that starts and
/// emits nothing.
fn build_flag_essence(
    send: &SendOpts,
    destination: SocketAddrV4,
) -> Result<Option<Essence>, String> {
    // `--tone-embed` is the SDI-embedding shape — the Blackmagic converter
    // advertises 2ch/1ms and answers 200 to that carve, then only actually
    // embeds its native 16ch/125us (bench, 2026-09-21). An explicit
    // `--tone-channels`/`--tone-ptime-us` beats it either way.
    let (embed_channels, embed_ptime_us) = if send.tone_embed {
        (16u16, 125u64)
    } else {
        (2u16, 1000u64)
    };
    let ptime_us = send.tone_ptime_us.unwrap_or(embed_ptime_us);

    if let Some(path) = &send.audio_wav {
        let file = wav::Wav::read(path)?;
        // The file's own shape is the essence's, which is what makes the
        // samples reach the far end unaltered. Anything on the command
        // line that says otherwise is a disagreement to report, not one to
        // resolve by guessing a fan-out.
        let asked = send
            .tone_channels
            .map(|n| ("--tone-channels", n))
            .or_else(|| send.tone_embed.then_some(("--tone-embed", embed_channels)));
        if let Some((flag, wanted)) = asked {
            if wanted != file.channels() {
                return Err(format!(
                    "--audio-wav {} has {} channel(s) but {flag} asks for {wanted}: this tool does \
                     not fan a file out across channels, or fold one down. Send a {wanted}-channel \
                     WAV instead, or drop {flag} — adding --tone-ptime-us {ptime_us} if you still \
                     want that packet time.",
                    path.display(),
                    file.channels()
                ));
            }
        }
        let opts = AudioOpts {
            depth: file.depth_bits(),
            channels: file.channels(),
            sample_rate: file.sample_rate(),
            ptime_us,
        };
        let audio = opts.config(destination)?;
        let note = file.describe();
        return Ok(Some(Essence {
            source: Box::new(file),
            audio,
            note,
            visual: None,
        }));
    }

    // `--tone-ident` is a modifier on `--with-tone` (clap enforces the
    // `requires`), so this one flag is what turns a generated essence on.
    if !send.with_tone {
        return Ok(None);
    }
    let opts = AudioOpts {
        channels: send.tone_channels.unwrap_or(embed_channels),
        ptime_us,
        ..AudioOpts::default()
    };
    let audio = opts.config(destination)?;
    if send.tone_ident {
        let signal = ident::Ident::new(&audio.format, send.tone_freq, send.tone_amplitude)?;
        let note = signal.describe();
        // The same signal, read for the eye: `Ident` is `Copy`, so the
        // overlay and the samples are one object's two readers and not
        // two schedules that could drift apart.
        let visual = ChannelIdent::new(signal, audio.format.sample_rate, send.rate);
        Ok(Some(Essence {
            source: Box::new(signal),
            audio,
            note,
            visual: Some(visual),
        }))
    } else {
        let mut tone = Tone::new(&audio.format, send.tone_freq, send.tone_amplitude)?;
        if !send.tone_antiphase {
            tone = tone.in_phase();
        }
        let note = format!("{} Hz tone", send.tone_freq);
        Ok(Some(Essence {
            source: Box::new(tone),
            audio,
            note,
            visual: None,
        }))
    }
}

/// Sends the pattern, with everything the command line left unsaid taken
/// from `settings` — the project's precedence rule, applied in the one
/// place this tool needs it.
#[allow(clippy::too_many_arguments)]
fn run_send(
    pattern: Pattern,
    width: u32,
    height: u32,
    send: SendOpts,
    audio_plan: AudioPlan,
    settings: &Config,
    // Where the settings came from, for `--log`'s header: a `Config` does
    // not carry its own path, and a reader on another machine needs to
    // know which file these answers came out of.
    settings_path: &Path,
    mut timing: StartupTiming,
) -> Result<ExitCode, String> {
    let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
    // `--codec`'s twin takes the next group unless told otherwise, so a
    // chosen default must leave that one clear too.
    let twin = send.codec.is_some() && send.codec_dest.is_none();
    let mut config = SenderConfig::new(
        destination(settings, send.dest, &send.nmos, twin),
        format,
        width,
        height,
        Rational::new(send.rate, 1),
    )
    .map_err(|e| e.to_string())?
    .with_name(send.name())
    .with_ttl(settings.send_ttl(send.ttl));
    let interface = settings.interface(send.iface.as_deref());
    if let Some(iface) = &interface {
        config = config.with_interface(InterfaceSelector::Name(iface.clone()));
    }
    if send.multicast_loop {
        config = config.with_multicast_loop(true);
    }
    if let Some(budget) = send.payload_budget {
        refuse_a_budget_the_wire_cannot_carry(budget, interface.as_deref())?;
        config = with_payload_budget(config, budget);
    }
    // The audio essence, if one was asked for. Built before the session so
    // a signal that cannot be generated is a sentence rather than a sender
    // that starts and emits nothing.
    //
    // `sync_reference` is set for the one pattern whose whole claim is
    // that its two essences are aligned. It is what makes the run report
    // a skipped grid slot as the invalidation it would be, below.
    let mut sync_reference = false;
    // One phrase naming whichever essence the flags asked for, so the
    // banner says which of them is on the wire.
    let mut essence_note: Option<String> = None;
    // The blinking channel numeral, when the essence is the channel ident
    // (AUD-02). Burnt into the picture by the same frame loop the
    // identity plate goes through.
    let mut channel_ident: Option<ChannelIdent> = None;
    let audio_source: Box<dyn lunalux_stream::AudioSource> = match &audio_plan {
        AudioPlan::Blips { signal, audio } => {
            sync_reference = true;
            let destination = send
                .tone_dest
                .unwrap_or_else(|| AudioConfig::beside(config.destination).destination);
            let essence = audio.config(destination)?;
            config = config.with_audio(essence);
            Box::new(sync_test::Blips::new(*signal))
        }
        AudioPlan::FromFlags => {
            let destination = send
                .tone_dest
                .unwrap_or_else(|| AudioConfig::beside(config.destination).destination);
            match build_flag_essence(&send, destination)? {
                Some(essence) => {
                    essence_note = Some(essence.note);
                    // A numeral that disagrees with the beeps would be a
                    // wrong channel map believed, so this run makes the
                    // same alignment claim the sync test does — and gets
                    // the same warning if this machine misses a slot.
                    sync_reference = essence.visual.is_some();
                    channel_ident = essence.visual;
                    config = config.with_audio(essence.audio);
                    essence.source
                }
                None => Box::new(lunalux_stream::Silence),
            }
        }
    };
    let queue_capacity = config.frame_queue_capacity;
    // Where the compressed twin goes, worked out before anything opens so
    // the log header can name it.
    let codec_destination = send.codec.as_ref().map(|_| {
        send.codec_dest
            .unwrap_or_else(|| compressed::default_destination(config.destination))
    });
    if send.sdp_only {
        describe_only(&config, &send)?;
        return Ok(ExitCode::SUCCESS);
    }
    // Opened before the session, so the header describes the run from its
    // first moment and the join itself is inside the file.
    if let Some(dest) = &send.log {
        let results = settings.results_dir(None);
        lunalux_log::start_or_say(
            lunalux_log::LogOptions::new(
                lunalux_log::log_dir(&results),
                "pattern",
                lunalux_log::BUILD,
            )
            .at(dest.clone())
            .setting("results", results.display().to_string())
            .setting("settings_file", settings_path.display().to_string())
            .maybe_setting("interface", interface.clone())
            .setting("destination", config.destination.to_string())
            .setting("geometry", format!("{width}x{height}@{}", send.rate))
            .setting("ttl", settings.send_ttl(send.ttl).to_string())
            .maybe_setting("codec", send.codec.clone())
            .maybe_setting(
                "codec_destination",
                codec_destination.map(|d| d.to_string()),
            ),
        );
    }
    timing.mark("config");

    let timebase = build_timebase(&send.ptp)?;
    let mut engine = Engine::new(timebase);
    timing.mark("engine");
    // Sockets, the packet pool, the frame pool, the TX thread and the
    // packetizing thread, and both real-time reservations — everything
    // between "a configuration" and "a session that could send".
    let sender = engine
        .add_sender_with_audio(config, audio_source)
        .map_err(|e| e.to_string())?;
    timing.mark("add_sender");
    // The compressed twin (LAT-01), on the same engine and so the same
    // timebase: frame N goes in slot N on both. Started after the raw
    // sender so a codec that cannot be found is refused before a single
    // frame of either stream goes out — `engine` is dropped on the error
    // path, which stops the raw session it already holds.
    let compressed = match (&send.codec, codec_destination) {
        (Some(codec), Some(destination)) => Some(Compressed::start(
            &mut engine,
            &CompressedOpts {
                codec,
                codec_dir: send.codec_dir.as_deref(),
                destination,
                interface: interface.as_deref(),
                ttl: settings.send_ttl(send.ttl),
                multicast_loop: send.multicast_loop,
                bpp: send.codec_bpp,
                name: send.name(),
                format,
                width,
                height,
                rate: send.rate,
            },
        )?),
        _ => None,
    };

    let overlay = send.overlay.position().map(|position| {
        let lines = [
            send.name().to_string(),
            format!("{} {}", hostname(), sender.local_addr().ip()),
            format!("TO {}", sender.destination()),
            format!("{width}X{height} @ {}  {}", send.rate, format.pixel),
        ];
        Overlay::new(position, lines)
    });

    let sdp = sender.sdp();
    match send.sdp_out.as_deref() {
        Some("-") | None => print!("{sdp}"),
        Some(path) => std::fs::write(path, &sdp).map_err(|e| format!("{path}: {e}"))?,
    }
    // Held for the whole run: dropping it is what takes the stream off the
    // machine's node when the pattern stops. The picture and its sound are
    // two senders, each with its own essence's half of the file (P-10).
    let advertised = send.nmos.advertise(
        settings,
        sender.destination(),
        None,
        format!(
            "LunaLux test pattern, {width}x{height}@{} to {}",
            send.rate,
            sender.destination()
        ),
        only(&sdp, MediaType::Video).unwrap_or_else(|| sdp.clone()),
        interface.clone(),
    );
    let advertised_sound = match (sender.audio(), only(&sdp, MediaType::Audio)) {
        (Some(audio), Some(sound)) => send.nmos.advertise_sound(
            settings,
            sender.destination(),
            format!(
                "The sound of a LunaLux test pattern, {} to {}",
                audio.format, audio.destination
            ),
            sound,
            interface.clone(),
        ),
        _ => None,
    };
    lunalux_log::say!(
        "pattern: sending {width}x{height}@{} to {} as '{}'",
        send.rate,
        sender.destination(),
        sender.name()
    );
    let mut advertised_coded = None;
    if let Some(compressed) = &compressed {
        let path = send.codec_sdp_out.clone().unwrap_or_else(|| {
            compressed::default_sdp_out(send.sdp_out.as_deref(), &compressed.subtype)
        });
        let coded_sdp = compressed.sender.sdp();
        match path.as_str() {
            "-" => print!("{coded_sdp}"),
            path => std::fs::write(path, &coded_sdp).map_err(|e| format!("{path}: {e}"))?,
        }
        // Its own source, beside the raw one: the pair is two streams, and
        // a wall reading the delay routes each of them separately.
        advertised_coded = send.nmos.advertise(
            settings,
            compressed.sender.destination(),
            Some(&compressed.subtype),
            format!(
                "LunaLux test pattern, compressed ({}), to {}",
                compressed.subtype,
                compressed.sender.destination()
            ),
            coded_sdp.clone(),
            interface.clone(),
        );
        lunalux_log::say!(
            "pattern: + the same frames compressed, {} at {} bpp, to {} as '{}'{}",
            compressed.subtype,
            send.codec_bpp,
            compressed.sender.destination(),
            compressed.sender.name(),
            if path == "-" {
                String::new()
            } else {
                format!(" (SDP: {path})")
            }
        );
    }
    if let Some(audio) = sender.audio() {
        // Named separately because it is a separate flow on a separate
        // port: an operator pointing a receiver at this stream needs both
        // addresses, and the SDP that carries them is printed below.
        match &audio_plan {
            AudioPlan::Blips { signal, .. } => lunalux_log::say!(
                "pattern: + sync blips, {} of {} to {}",
                signal.describe(),
                audio.format,
                audio.destination
            ),
            AudioPlan::FromFlags => lunalux_log::say!(
                "pattern: + {}, {} to {}",
                essence_note.as_deref().unwrap_or("audio"),
                audio.format,
                audio.destination
            ),
        }
    }
    // TEST-05: this thread — the frame loop below — is on the real-time
    // path as surely as the sender threads it feeds, and until now it was
    // the only one of them at ordinary priority. A frame this loop hands
    // over late is a slot skipped (the two-frame queue is 66 ms of slack
    // at 30 Hz), so on a busy machine it alone missed slots, raw and
    // compressed by the same count, and the run declared itself no
    // reference. Measured with the latency pair beside 24 busy loops,
    // alternating binaries: 0 of 8 clean without this, 8 of 8 with it.
    // The sender session thread's reservation, for the sender's reason
    // (`lunalux-stream`'s `sender.rs`): a floor on CPU share, not a wakeup
    // timer; it blocks every period, waiting on the queue. Read back from
    // the kernel, never assumed (ADR 0011). On Linux, `SCHED_FIFO` below
    // the pacer (LX-14), which needs `cap_sys_nice` on this binary.
    let producer_reservation = lunalux_net::reserve_realtime(
        PRODUCER_RESERVATION_PERIOD.as_nanos() as u64,
        PRODUCER_RESERVATION_COMPUTATION.as_nanos() as u64,
    );
    if lunalux_log::is_on() {
        lunalux_log::event("session_start")
            .about(sender.name())
            .message(format!("sending to {}", sender.destination()))
            .field("destination", sender.destination().to_string())
            .field("local_addr", sender.local_addr().to_string())
            .field("width", u64::from(width))
            .field("height", u64::from(height))
            .field("rate", u64::from(send.rate))
            .field(
                "producer_reservation",
                producer_reservation
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "none".to_string()),
            )
            .field(
                "session_reservation",
                reservation_text(sender.thread_policy()),
            )
            .field(
                "pacer_reservation",
                reservation_text(sender.tx_thread_policy()),
            )
            .emit();
    }
    let realtime = say_if_ordinary_priority(sender.tx_thread_policy());
    timing.mark("sdp");

    let stats_interval = Duration::from_secs_f64(send.interval.max(0.01));
    let deadline = send
        .duration
        .map(|secs| Instant::now() + Duration::from_secs_f64(secs.max(0.0)));
    let start = Instant::now();
    let mut last_print = start;
    let mut tick: u64 = 0;
    // The bare pattern, packed once for the whole run. Everything a frame
    // costs after this is the part of it that moves (P-01) — and, with the
    // overlay's still rows packed in too, its clock line and sweep (LX-14).
    let mut cache = patterns::FrameCache::with_overlay(&pattern, width, height, overlay.as_ref());
    timing.mark("frame_cache");
    let mut first_frame_marked = false;
    let mut slots_warned = false;
    // LAT-01: what the two streams' frame-slot accounting looked like the
    // last time it was checked. The pair is only a reference while the
    // two agree; see `pair_misaligned`.
    let mut pair_warned = false;
    // S-01: a late wave has an onset, a peak and a duration, none of which
    // survives being rounded to the next stats line. Watched from this
    // loop — the tool's own frame loop, not the pacer thread — and only
    // when a log is open.
    let mut glitches = lunalux_log::SenderWatch::new(sender.name());

    loop {
        stop_signal::at(stop_signal::Stage::Sending);
        let Some(mut buf) = wait_for(deadline, stop_signal::Stage::WaitingForBuffer, || {
            sender.acquire()
        }) else {
            break;
        };
        let ctx = FrameContext {
            tick,
            elapsed: Instant::now().duration_since(start),
            moving: send.moving,
            overlay: overlay.as_ref(),
            ident: channel_ident.as_ref(),
        };
        patterns::render_frame(&pattern, buf.fill_mut(), &ctx, &mut cache);
        if let Some(compressed) = &compressed {
            // The same frame, byte for byte, into the compressed sender —
            // and **waited for, never skipped**. A frame this loop failed
            // to hand over would not leave a gap on that stream: its
            // sender would put the next frame in this one's slot, and from
            // then on the two streams would be one frame apart at the
            // source — exactly the offset this exists to measure, made up.
            let coded = &compressed.sender;
            let Some(mut copy) = wait_for(deadline, stop_signal::Stage::WaitingForBuffer, || {
                coded.acquire()
            }) else {
                break;
            };
            copy.fill_mut().copy_from_slice(buf.fill_mut());
            // Paced on its own queue as well as the raw one's, for the
            // same reason: newest-wins would evict a frame rather than
            // wait, and an evicted frame is a shifted stream.
            if wait_for(deadline, stop_signal::Stage::WaitingForQueue, || {
                (coded.queued() < queue_capacity).then_some(())
            })
            .is_none()
            {
                break;
            }
            let _ = coded.submit(copy);
        }
        if wait_for(deadline, stop_signal::Stage::WaitingForQueue, || {
            (sender.queued() < queue_capacity).then_some(())
        })
        .is_none()
        {
            break;
        }
        let _ = sender.submit(buf);
        if !first_frame_marked {
            // The moment the sender has something to send: everything
            // before this is the transition P-04 exists to characterise.
            timing.mark("first_frame");
            first_frame_marked = true;
        }
        tick += 1;

        let now = Instant::now();
        if lunalux_log::is_on() {
            glitches.observe(&sender.stats(), now);
        }
        if now.duration_since(last_print) >= stats_interval {
            let stats = sender.stats();
            // The one thing that can make a sync reference lie, said as
            // soon as it happens and exactly once.
            //
            // Both essences are functions of the sender's epoch, so they
            // cannot drift — *unless* this producer falls behind the frame
            // grid, because then the frame it calls `tick` is sent in slot
            // `tick + slots_skipped` and the picture has moved forward
            // without the sound. `slots_skipped` is the sender's own name
            // for that (M4-02), it is zero on a healthy run, and a signal
            // that quietly misreported its own alignment would be worse
            // than no signal at all.
            if sync_reference && stats.slots_skipped > 0 && !slots_warned {
                slots_warned = true;
                lunalux_log::say!(
                    "pattern: WARNING — this machine missed {} frame slot(s), so the picture is \
                     that many frames ahead of the beeps. This run is not a valid sync reference; \
                     use a smaller --size or --rate and start again.",
                    stats.slots_skipped
                );
            }
            print_stats(
                send.json,
                now.duration_since(start),
                sender.name(),
                &stats,
                &sender.pacer(),
                realtime,
            );
            if let Some(compressed) = &compressed {
                let coded = compressed.sender.stats();
                // The one thing that can make the pair lie about the
                // compressed path's latency, said as soon as it happens and
                // exactly once — the same promise the sync test makes.
                if !pair_warned {
                    if let Some(why) = pair_misaligned(&stats, &coded) {
                        pair_warned = true;
                        lunalux_log::say!(
                            "pattern: WARNING — {why}, so the raw and compressed streams are no \
                             longer the same frame in the same slot. A delay read off the wall \
                             from now on includes this machine's own slip. Use a smaller --size \
                             or --rate and start again."
                        );
                    }
                }
                compressed::print_stats(
                    send.json,
                    now.duration_since(start).as_secs_f64(),
                    compressed.sender.name(),
                    &coded,
                );
            }
            last_print = now;
        }
        if deadline.is_some_and(|dl| now >= dl) || stop_signal::requested() {
            break;
        }
    }

    // Closes the run out, so `shutdown` below measures the stop and not
    // the whole session that preceded it.
    timing.mark("run");
    if lunalux_log::is_on() {
        // A wave the run ended in the middle of is still a wave with a
        // duration, so it is closed before the file is.
        glitches.finish(&sender.stats(), Instant::now());
        lunalux_log::event("session_stop")
            .about(sender.name())
            .message("the sender was shut down")
            .field("elapsed_ms", start.elapsed().as_millis() as u64)
            .field("frames_submitted", sender.stats().frames_submitted)
            .emit();
    }
    // Off the node first, then the session down (N-19): the lease is what
    // tells a controller this stream is gone, so it goes back before
    // anything that could take longer.
    stop_signal::at(stop_signal::Stage::LeavingNode);
    drop((advertised, advertised_sound, advertised_coded));
    stop_signal::at(stop_signal::Stage::ShuttingDown);
    engine.shutdown();
    timing.mark("shutdown");
    if send.startup_timing {
        lunalux_log::say!("{}", timing.render_json());
    }
    // Closed here rather than left to the process exiting, so the file an
    // operator carries away is complete the moment `pattern` returns.
    lunalux_log::stop();
    Ok(ExitCode::SUCCESS)
}

/// Spin (politely) until `get` hands something over, or the run's
/// deadline passes. `None` only at the deadline: the caller is stopping
/// anyway, and a frame loop that could not end would be worse than one
/// missing its last frame. `stage` is what the run is doing meanwhile,
/// for the line a stop's own deadline says (N-19).
fn wait_for<T>(
    deadline: Option<Instant>,
    stage: stop_signal::Stage,
    mut get: impl FnMut() -> Option<T>,
) -> Option<T> {
    if let Some(value) = get() {
        return Some(value);
    }
    stop_signal::at(stage);
    loop {
        if let Some(value) = get() {
            return Some(value);
        }
        // A stop asked for by signal is a deadline that has already passed.
        if deadline.is_some_and(|dl| Instant::now() >= dl) || stop_signal::requested() {
            return None;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Why a raw/compressed pair is no longer frame-aligned at the source, or
/// `None` while it still is.
///
/// Both senders put the producer's `N`th frame in slot `N` — until one of
/// them does not. A skipped slot (this machine late to the grid) moves
/// every later frame of that stream one slot on; a frame evicted from a
/// full queue does the same. Either on one stream and not identically on
/// the other is an offset the generator made, not the codec, and the
/// pattern would show it as latency. Identical skips on both would leave
/// the pair aligned, but "identical" cannot be proven from two counters
/// taken at slightly different instants, so any slip at all is reported.
fn pair_misaligned(raw: &SenderStatsSnapshot, coded: &CodedSenderStatsSnapshot) -> Option<String> {
    if raw.slots_skipped > 0 || coded.slots_skipped > 0 {
        return Some(format!(
            "this machine missed frame slots (raw {}, compressed {})",
            raw.slots_skipped, coded.slots_skipped
        ));
    }
    // MV-25: a compressed frame handed over with less lead than its encode
    // goes out a slot later, which moves the pair apart just as a skip does.
    if coded.slots_deferred > 0 {
        return Some(format!(
            "the compressed sender moved {} frames to the next slot: they reached it with less \
             lead than the encode takes",
            coded.slots_deferred
        ));
    }
    let raw_evicted = raw.frames_dropped();
    if raw_evicted > 0 || coded.frames_dropped_queue_full > 0 {
        return Some(format!(
            "frames were dropped before sending (raw {raw_evicted}, compressed {})",
            coded.frames_dropped_queue_full
        ));
    }
    // A frame the codec refused is not here: its slot is spent all the
    // same, so the stream shows a repeated picture for a frame and stays
    // aligned. It is on the stats line as `refused`, which is where a
    // codec's health is read.
    None
}

/// Sends an audio tone and nothing else.
///
/// The mirror of [`run_send`] with the picture taken out: there is no
/// frame loop, because a 2110-30 sender has nothing to submit — the
/// session pulls its samples from the [`Tone`] on its own schedule (see
/// `lunalux_stream::AudioSource`). This function's whole job after
/// starting the session is to print stats until the duration is up.
#[allow(clippy::too_many_arguments)]
fn run_tone(
    freq: u32,
    amplitude: f64,
    in_phase: bool,
    audio_opts: AudioOpts,
    send: ToneSendOpts,
    settings: &Config,
    settings_path: &Path,
    mut timing: StartupTiming,
) -> Result<ExitCode, String> {
    let destination = destination(settings, send.dest, &send.nmos, false);
    let audio = audio_opts.config(destination)?;
    let mut tone = Tone::new(&audio.format, freq, amplitude)?;
    if in_phase {
        tone = tone.in_phase();
    }
    let format = audio.format;

    let mut config = SenderConfig::audio_only(audio)
        .map_err(|e| e.to_string())?
        .with_name(&send.name)
        .with_ttl(settings.send_ttl(send.ttl));
    let interface = settings.interface(send.iface.as_deref());
    if let Some(iface) = &interface {
        config = config.with_interface(InterfaceSelector::Name(iface.clone()));
    }
    if send.multicast_loop {
        config = config.with_multicast_loop(true);
    }
    // Opened before the session, so the header describes the run from its
    // first moment and the join itself is inside the file.
    if let Some(dest) = &send.log {
        let results = settings.results_dir(None);
        lunalux_log::start_or_say(
            lunalux_log::LogOptions::new(
                lunalux_log::log_dir(&results),
                "pattern",
                lunalux_log::BUILD,
            )
            .at(dest.clone())
            .setting("results", results.display().to_string())
            .setting("settings_file", settings_path.display().to_string())
            .maybe_setting("interface", interface.clone())
            .setting("destination", config.destination.to_string())
            .setting("essence", format.to_string())
            .setting("tone_hz", freq.to_string())
            .setting("ptime_us", audio_opts.ptime_us.to_string())
            .setting("ttl", settings.send_ttl(send.ttl).to_string()),
        );
    }
    timing.mark("config");

    let timebase = build_timebase(&send.ptp)?;
    let mut engine = Engine::new(timebase);
    timing.mark("engine");
    let sender = engine
        .add_sender_with_audio(config, Box::new(tone))
        .map_err(|e| e.to_string())?;
    timing.mark("add_sender");

    let sdp = sender.sdp();
    match send.sdp_out.as_deref() {
        Some("-") | None => print!("{sdp}"),
        Some(path) => std::fs::write(path, &sdp).map_err(|e| format!("{path}: {e}"))?,
    }
    let advertised = send.nmos.advertise(
        settings,
        sender.destination(),
        None,
        format!(
            "LunaLux {freq} Hz tone, {format}, to {}",
            sender.destination()
        ),
        sdp.clone(),
        interface.clone(),
    );
    lunalux_log::say!(
        "pattern: sending a {freq} Hz tone, {format}, to {} as '{}'",
        sender.destination(),
        sender.name()
    );
    if lunalux_log::is_on() {
        lunalux_log::event("session_start")
            .about(sender.name())
            .message(format!("sending to {}", sender.destination()))
            .field("destination", sender.destination().to_string())
            .field("local_addr", sender.local_addr().to_string())
            .field("tone_hz", u64::from(freq))
            .field("sample_rate", u64::from(format.sample_rate))
            .field("channels", u64::from(format.channels))
            .field(
                "pacer_reservation",
                reservation_text(sender.tx_thread_policy()),
            )
            .emit();
    }
    let realtime = say_if_ordinary_priority(sender.tx_thread_policy());
    timing.mark("sdp");
    // An audio-only session has no first frame, so the moment it could
    // send is the moment it exists. Marked all the same, so a `tone` run's
    // startup timing lines up with a video run's.
    timing.mark("first_frame");

    let stats_interval = Duration::from_secs_f64(send.interval.max(0.01));
    let deadline = send
        .duration
        .map(|secs| Instant::now() + Duration::from_secs_f64(secs.max(0.0)));
    let start = Instant::now();
    let mut last_print = start;
    let mut glitches = lunalux_log::SenderWatch::new(sender.name());
    stop_signal::at(stop_signal::Stage::Sending);
    loop {
        // Nothing to do between stats lines: the session thread is the one
        // generating and pacing. Sleeping short keeps `--duration` and the
        // stats interval honest without a spinning core.
        std::thread::sleep(Duration::from_millis(5));
        let now = Instant::now();
        if lunalux_log::is_on() {
            glitches.observe(&sender.stats(), now);
        }
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                send.json,
                now.duration_since(start),
                sender.name(),
                &sender.stats(),
                &sender.pacer(),
                realtime,
            );
            last_print = now;
        }
        if deadline.is_some_and(|dl| now >= dl) || stop_signal::requested() {
            break;
        }
    }

    timing.mark("run");
    if lunalux_log::is_on() {
        glitches.finish(&sender.stats(), Instant::now());
        lunalux_log::event("session_stop")
            .about(sender.name())
            .message("the sender was shut down")
            .field("elapsed_ms", start.elapsed().as_millis() as u64)
            .field("packets_queued", sender.stats().packets_queued)
            .emit();
    }
    // Off the node first, as `run_send` does.
    stop_signal::at(stop_signal::Stage::LeavingNode);
    drop(advertised);
    stop_signal::at(stop_signal::Stage::ShuttingDown);
    engine.shutdown();
    timing.mark("shutdown");
    lunalux_log::stop();
    Ok(ExitCode::SUCCESS)
}

/// What each phase of starting (and stopping) this sender cost.
///
/// P-04's first question is "where does the time go, and for how long?",
/// and it is asked about a span that no counter in the running sender can
/// see: the sender's own `elapsed_s` clock starts *after* the session
/// exists, so every stats line it prints is already steady state. This
/// measures the part before that — and, at the other end, the teardown the
/// brief suspects is as disruptive as the start.
///
/// Deliberately dumb: one `Instant` and a list of `(name, cumulative)`
/// pairs, all of it off the hot path and none of it allocated per frame.
struct StartupTiming {
    start: Instant,
    marks: Vec<(&'static str, Duration)>,
}

impl StartupTiming {
    fn begin() -> Self {
        Self {
            start: Instant::now(),
            marks: Vec::new(),
        }
    }

    /// Record that `phase` has just finished.
    fn mark(&mut self, phase: &'static str) {
        self.marks.push((phase, self.start.elapsed()));
    }

    /// One JSON object: each phase's own cost in milliseconds, plus the
    /// two spans a reader actually compares — how long until the first
    /// frame was submitted, and how long the stop took.
    fn render_json(&self) -> String {
        let mut out = String::from("{");
        let mut previous = Duration::ZERO;
        let mut first_frame_ms = 0.0;
        let mut shutdown_ms = 0.0;
        for (phase, at) in &self.marks {
            let cost = at.saturating_sub(previous);
            previous = *at;
            if *phase == "run" {
                // How long the sender ran is the caller's own `--duration`,
                // not a cost; it is marked only so `shutdown` starts here.
                continue;
            }
            out.push_str(&format!(
                "\"{phase}_ms\":{:.3},",
                cost.as_secs_f64() * 1000.0
            ));
            match *phase {
                "first_frame" => first_frame_ms = at.as_secs_f64() * 1000.0,
                "shutdown" => shutdown_ms = cost.as_secs_f64() * 1000.0,
                _ => {}
            }
        }
        out.push_str(&format!(
            "\"to_first_frame_ms\":{first_frame_ms:.3},\"teardown_ms\":{shutdown_ms:.3}}}"
        ));
        out
    }
}

/// The frame loop's real-time reservation (TEST-05): the same 500 µs /
/// 100 µs shape the sender session thread asks for, since it is the same
/// kind of thread — a burst of work per frame, then a wait on the queue.
const PRODUCER_RESERVATION_PERIOD: Duration = Duration::from_micros(500);
const PRODUCER_RESERVATION_COMPUTATION: Duration = Duration::from_micros(100);

/// What an IPv4 datagram costs on the wire before any of its payload: a
/// 20-byte IPv4 header (no options — nothing this sender emits carries
/// any) and an 8-byte UDP header. Added to the RTP header and the payload
/// budget, this is the frame the interface has to be able to carry.
const IPV4_UDP_HEADER_LEN: usize = 20 + 8;

/// Apply a payload budget, and give the TX pool buffers large enough to
/// hold what it produces — `SenderConfig::with_scaled_payload_budget`,
/// which this tool's TR-05 scaling moved into so a wall's output (N-20)
/// sizes its pool the same way.
fn with_payload_budget(config: SenderConfig, budget: usize) -> SenderConfig {
    config.with_scaled_payload_budget(budget)
}

/// Refuse a budget whose datagrams the sending interface cannot carry.
///
/// This is the first mistake a jumbo experiment meets: the payload goes up
/// and the MTU does not, and what an operator sees is a stream that starts
/// cleanly and arrives nowhere. Saying so before a socket is opened, with
/// both numbers in the sentence, costs one ioctl.
///
/// Silence when the interface is unknown or will not report an MTU is
/// deliberate: refusing on a number we could not read would block a run
/// over a perfectly good link because `SIOCGIFMTU` was declined.
fn refuse_a_budget_the_wire_cannot_carry(
    budget: usize,
    interface: Option<&str>,
) -> Result<(), String> {
    let Some(name) = interface else {
        return Ok(());
    };
    let Ok(Some(found)) = lunalux_net::find_interface(name) else {
        return Ok(());
    };
    let Some(mtu) = found.mtu else {
        return Ok(());
    };
    budget_against_mtu(budget, name, mtu)
}

/// The refusal itself, with the interface's MTU already in hand — separate
/// from the lookup so the sentence an operator reads can be tested on a
/// machine with no jumbo-capable NIC in it.
fn budget_against_mtu(budget: usize, name: &str, mtu: u32) -> Result<(), String> {
    let overhead = st2110_core::rtp::FIXED_HEADER_LEN + IPV4_UDP_HEADER_LEN;
    let datagram = budget + overhead;
    if datagram <= mtu as usize {
        return Ok(());
    }
    let largest = (mtu as usize).saturating_sub(overhead);
    Err(format!(
        "--payload-budget {budget} puts {datagram}-byte datagrams on {name}, whose MTU is {mtu}: \
         raise the MTU on both machines and every switch between them (`sudo ifconfig {name} mtu \
         9000`), or use a payload budget of at most {largest}"
    ))
}

/// This host's name, for the overlay's identity block. `gethostname(3)` has
/// no std equivalent (std deliberately stays off raw syscalls it can't make
/// portable), so this is the one FFI call in an otherwise pure-std binary —
/// the same justification `lunalux-net` already gives `libc` for
/// `getifaddrs`.
fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid, correctly-sized `c_char` buffer for the
    // duration of the call; `gethostname` writes at most `buf.len()` bytes
    // into it and nothing else.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) == 0 };
    if !ok {
        return "unknown-host".to_string();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// A readback for the run log: the reservation in force, or `none`.
fn reservation_text(reservation: Option<lunalux_net::ThreadReservation>) -> String {
    reservation.map_or_else(|| "none".to_string(), |r| r.to_string())
}

/// LX-14: whether the pacer — the thread that holds the sender's 1 ms
/// marks — runs at real-time priority, as the kernel reports it. When it
/// does not, say so once, with what to do: on the-brain a pacer at
/// ordinary priority missed a quarter of its marks and sent 1.8 % of its
/// packets late while every counter beside it looked healthy. The answer
/// also rides on every `--json` line as `realtime`, which is how the
/// engine puts it on the row in Settings.
fn say_if_ordinary_priority(pacer: Option<lunalux_net::ThreadReservation>) -> bool {
    if pacer.is_some() {
        return true;
    }
    let grant = if cfg!(target_os = "linux") {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "lunalux-pattern".to_string());
        format!(" Installing LunaLux again grants it, or: sudo setcap cap_sys_nice=ep {exe}")
    } else {
        String::new()
    };
    lunalux_log::say!(
        "pattern: WARNING — this sender runs at ordinary priority: the system refused its pacer \
         real-time priority, so on a busy machine its packets leave late.{grant}"
    );
    false
}

/// One stats line. `pacer` is reported alongside the stream counters
/// because P-01 made the sender's *cost* part of what a run has to show:
/// `tx_send_calls` is what proves the datagrams are leaving in batches
/// rather than one syscall at a time, and it is a fact about this machine
/// rather than about the stream — hence a separate argument, not a field
/// of the snapshot.
fn print_stats(
    json: bool,
    elapsed: Duration,
    name: &str,
    stats: &SenderStatsSnapshot,
    pacer: &TxPacerSnapshot,
    realtime: bool,
) {
    // The gate first, and nothing built behind it when it is closed: with
    // `--log` off this is one relaxed atomic load, which is all L-01 lets
    // logging cost a run that did not ask for it. Both snapshots are
    // `Copy`, so an open gate costs a memcpy and no allocation.
    if lunalux_log::is_on() {
        lunalux_log::log(lunalux_log::Record::SenderTick {
            name: lunalux_log::Name::new(name),
            elapsed_ms: elapsed.as_millis() as u64,
            stats: *stats,
            pacer: *pacer,
        });
    }
    let per_syscall = pacer.datagrams_per_syscall(&stats.tx).unwrap_or(0.0);
    if json {
        println!(
            "{{\"elapsed_s\":{:.3},\"name\":\"{name}\",\"frames_sent\":{},\"frames_dropped\":{},\
             \"slots_skipped\":{},\"packets_queued\":{},\"payload_bytes\":{},\"tx_packets\":{},\
             \"tx_drops\":{},\"tx_packets_late\":{},\"tx_send_calls\":{},\
             \"tx_datagrams_per_syscall\":{:.2},\"rtcp_reports\":{},\"rtcp_dropped\":{},\
             \"tx_send_errors\":{},\"tx_last_send_errno\":{},\
             \"unexplained_drops\":{},\"realtime\":{realtime}}}",
            elapsed.as_secs_f64(),
            stats.frames_sent,
            stats.frames_dropped(),
            stats.slots_skipped,
            stats.packets_queued,
            stats.payload_bytes,
            stats.tx.packets,
            stats.tx.drops(),
            stats.tx.packets_late,
            pacer.send_calls,
            per_syscall,
            stats.rtcp_reports,
            stats.rtcp_dropped,
            stats.tx.drops_send_error,
            stats.tx.last_send_errno,
            stats.has_unexplained_drops(),
        );
    } else {
        println!(
            "[{:>8.2}s] {name}: frames {} sent / {} dropped / {} skipped | packets {} queued, \
             {} bytes | tx {} sent, {} late, {} drops, {:.1}/syscall | rtcp {} sent, \
             {} dropped{}",
            elapsed.as_secs_f64(),
            stats.frames_sent,
            stats.frames_dropped(),
            stats.slots_skipped,
            stats.packets_queued,
            stats.payload_bytes,
            stats.tx.packets,
            stats.tx.packets_late,
            stats.tx.drops(),
            per_syscall,
            stats.rtcp_reports,
            stats.rtcp_dropped,
            if stats.has_unexplained_drops() {
                " [unexplained drops]"
            } else {
                ""
            },
        );
        // **Why the sends failed, not just how many** (C-08). A count of
        // `drops_send_error` reads identically whether the kernel said
        // "permission denied" or "no route", and the 2026-09-16 bench day
        // spent an evening on that ambiguity. On its own line rather than
        // appended to the tick: it is a sentence, the tick is a table,
        // and it only appears when there is something to say.
        if let Some(note) = stats.tx.send_error_note() {
            println!(
                "[{:>8.2}s] {name}: {} send errors (last: {note})",
                elapsed.as_secs_f64(),
                stats.tx.drops_send_error,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The operator raising the payload without raising the MTU is the
    /// first mistake this flag will meet, so the refusal has to name both
    /// numbers — the size of what would go on the wire, and what the wire
    /// will take — rather than say "too large".
    #[test]
    fn a_budget_larger_than_the_mtu_is_refused_naming_both_numbers() {
        let err = budget_against_mtu(8000, "en7", 1500).unwrap_err();
        assert!(err.contains("8040"), "{err}");
        assert!(err.contains("1500"), "{err}");
        assert!(err.contains("en7"), "{err}");
        // And what to do about it, in the same sentence: the largest
        // budget this MTU does carry.
        assert!(err.contains("1460"), "{err}");
    }

    /// The default budget on a standard MTU is the case that must never
    /// be refused, and the jumbo pairing TR-04 is built around is the case
    /// that must be allowed.
    #[test]
    fn a_budget_that_fits_is_allowed() {
        assert!(budget_against_mtu(lunalux_stream::DEFAULT_PAYLOAD_BUDGET, "en7", 1500).is_ok());
        assert!(budget_against_mtu(8000, "en7", 9000).is_ok());
        // Exactly full is not too large.
        assert!(budget_against_mtu(1460, "en7", 1500).is_ok());
        assert!(budget_against_mtu(1461, "en7", 1500).is_err());
    }

    /// An interface nobody named, or one the kernel would not report an
    /// MTU for, is not grounds to refuse: the run may be perfectly fine
    /// and we simply cannot say.
    #[test]
    fn an_unknown_interface_is_not_a_refusal() {
        assert!(refuse_a_budget_the_wire_cannot_carry(8000, None).is_ok());
        assert!(refuse_a_budget_the_wire_cannot_carry(8000, Some("no-such-if0")).is_ok());
    }

    /// The pool and queue are sized in packets for a span of time, so a
    /// bigger budget needs fewer of them — and the buffers themselves have
    /// to fit a whole datagram or the session declines to start.
    #[test]
    fn a_larger_budget_gets_larger_buffers_and_fewer_of_them() {
        let base = SenderConfig::new(
            "239.100.0.1:5004".parse().expect("a valid destination"),
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            1920,
            1080,
            Rational::new(60, 1),
        )
        .expect("1080p60 is sendable");
        let jumbo = with_payload_budget(base.clone(), 8000);

        assert_eq!(jumbo.payload_budget, 8000);
        assert!(
            jumbo.packet_buffer_bytes >= 8000 + st2110_core::rtp::FIXED_HEADER_LEN,
            "a packet buffer must hold a whole datagram: {jumbo:#?}"
        );
        assert!(jumbo.packet_pool_buffers < base.packet_pool_buffers);
        assert!(jumbo.packet_queue_capacity < base.packet_queue_capacity);
        // Roughly constant memory, not six times as much.
        assert!(
            jumbo.packet_pool_buffers * jumbo.packet_buffer_bytes
                < 2 * base.packet_pool_buffers * base.packet_buffer_bytes,
            "{jumbo:#?}"
        );
        // And it is a configuration a session will actually accept.
        let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
        let mut engine = Engine::new(timebase);
        let sender = engine.add_sender(jumbo).expect("a jumbo sender starts");
        assert!(sender.sdp().contains("MAXUDP=8020"), "{}", sender.sdp());
        engine.shutdown();
    }

    /// P-04's instrument reports each phase's *own* cost, and the two
    /// spans a reader compares: how long until the first frame went out,
    /// and how long the stop took. The `run` mark is bookkeeping — it
    /// exists so `shutdown` measures the teardown rather than the whole
    /// session — and must not appear as a phase, which is the bug the
    /// first version of this shipped with (a 2-second "teardown" that was
    /// really the run).
    #[test]
    fn startup_timing_reports_phases_without_counting_the_run_as_one() {
        let mut timing = StartupTiming {
            start: Instant::now(),
            marks: Vec::new(),
        };
        timing
            .marks
            .push(("add_sender", Duration::from_micros(4000)));
        timing
            .marks
            .push(("first_frame", Duration::from_micros(6000)));
        timing.marks.push(("run", Duration::from_secs(30)));
        timing
            .marks
            .push(("shutdown", Duration::from_millis(30_035)));

        let json = timing.render_json();
        assert!(json.contains("\"add_sender_ms\":4.000"), "{json}");
        assert!(
            !json.contains("run_ms"),
            "the run is the caller's --duration, not a startup cost: {json}"
        );
        // To the first frame is measured from the start, not summed.
        assert!(json.contains("\"to_first_frame_ms\":6.000"), "{json}");
        // The teardown is the stop alone — 35 ms, not the 30 s before it.
        assert!(json.contains("\"teardown_ms\":35.000"), "{json}");
        assert!(json.starts_with('{') && json.ends_with('}'), "{json}");
    }
}
