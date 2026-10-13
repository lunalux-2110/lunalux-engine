//! The Test Pattern Sender: a continuous `lunalux-pattern` sender, started
//! from the browser or by a controller over IS-05, optionally patched onto
//! a box's receiver, and torn down the same way — the sending half of the
//! loop the bench used to leave to a terminal.
//!
//! (Called "Demo mode" until M6-07. The owner renamed it: *"Demo" was a
//! working name that stuck; the panel sends test patterns.*)
//!
//! Two complaints drove this (owner, 2026-08-24): sending from this machine
//! to the Blackmagic never worked from the web page alone, and a pattern
//! started with `--duration` (the flag every example command in this
//! project's own docs shows) stopped on its own during a demo. Both come
//! from the same gap — the bench could point the box at a stream but could
//! not start one — so this does what an operator used to type by hand:
//!
//! 1. start `lunalux-pattern` **with no `--duration`** — continuous by
//!    construction, never a time limit this module has to remember to
//!    lift;
//! 2. wait until the stream is actually on the wire ([`arrival::sample`],
//!    the same check `run.rs` gates a measurement on);
//! 3. patch the box's receiver onto it and say what the box resolved to.
//!
//! Stop reverses that order — disconnect the receiver, then stop the
//! sender — and a sender that dies on its own gets the same disconnect, so
//! the box is never left locked to a group nothing is feeding any more
//! (the exact failure mode that prompted this brief).
//!
//! # A session owns its processes (G-02, after R-35)
//!
//! The generator and the optional viewer window belong to
//! [`DemoHandle`], not to [`run`]'s stack frame, so any thread can end
//! them — see [`OwnedProcesses`]. A row's Stop kills on the caller's
//! thread and waits, which is what makes restarting a row safe: two
//! `lunalux-pattern` processes on one multicast group interleave their
//! packets into one another's stream, and a Start that landed while the
//! previous generator was still winding down would do exactly that.
//!
//! Step 3 is skipped entirely when nothing was named to patch, which is
//! how a controller starts this: it has already decided where the stream
//! is going, and patching a box on top of that would be this machine
//! routing on its own account (M6-07).
//!
//! # One sender per row, whichever door it came through
//!
//! While a session is sending, it *is* one of this machine's standing NMOS
//! senders ([`crate::pattern_sender`]) — the same key, the same UUID, the
//! same row in everybody's controller — rather than a second sender that
//! appears beside it. Which one is [`DemoContext::row`]. So starting from
//! the page tells the node that row is transmitting, and stopping tells it
//! that too; the sender resource itself stands either way, because a
//! destination nobody can route from between runs is not a source.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunalux_config::MulticastRange;
use lunalux_nmos::{NmosClient, StreamSource, TcpTransport};
use lunalux_nmos_node::{Node, SenderRegistration};
use lunalux_sdp::model::MediaType;
use serde_json::{json, Value};

use crate::arrival;
use crate::launcher::{ignore, Binary, LaunchedProcess, ProcessLauncher, ProcessState};
use crate::receiving::{Receiving, ReceivingGuard};
use crate::results::ResultsStore;
use crate::watch::{self, ViewerArgs};

/// How patient the demo's wait for the sender to reach the wire is: how
/// long a single arrival sample listens for (longer than the status
/// panel's recurring one — this gates whether a patch is attempted at all,
/// the same tradeoff `run.rs`'s own `ARRIVAL_SAMPLE` makes) and how many
/// samples to try before giving up on the sender ever reaching the wire.
///
/// A field on [`DemoContext`] rather than a `const` (R-09): a test driving
/// a [`crate::launcher::ProcessLauncher`] fake has its "sender" on the wire
/// within microseconds, so it should not have to sit out
/// [`ArrivalBudget::production`]'s multi-second patience for a `cargo
/// build`'s process startup that, in a test, never happens.
#[derive(Debug, Clone, Copy)]
pub struct ArrivalBudget {
    pub sample: Duration,
    pub attempts: u32,
}

impl ArrivalBudget {
    /// What production waits: `lunalux-pattern` starts sending within its
    /// first frame period once its socket and pacer are up, so this is
    /// patience for a fresh `cargo build`'s process startup, not for the
    /// stream itself.
    pub const fn production() -> Self {
        Self {
            sample: Duration::from_secs(1),
            attempts: 8,
        }
    }
}

impl Default for ArrivalBudget {
    fn default() -> Self {
        Self::production()
    }
}

/// How often the demo's own loop checks on the sender (and, if open, the
/// viewer) once live.
const POLL_INTERVAL: Duration = Duration::from_millis(400);

/// How long a row with nothing leaving it is still called sending (N-15):
/// the wall's own no-signal rule, from the sending end.
const NOT_SENDING_AFTER_S: f64 = 2.0;

/// How long a PTP row waits for this machine's clock to lock before it
/// starts free-running instead (N-15). Long enough for a follower that
/// started with Bench to lock — about 4 s on the bench — and short enough
/// that a machine whose grandmaster has gone still gets a picture.
pub const PTP_LOCK_WAIT: Duration = Duration::from_secs(20);

/// The pattern an operator picked, and what it needs to be generated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternRequest {
    Bars {
        level: u8,
    },
    Solid {
        color: String,
    },
    Gradient,
    /// A static PNG this machine can read; `lunalux-pattern` takes its
    /// geometry from the file itself, so a demo request for this pattern
    /// carries no width/height of its own.
    Image {
        path: String,
    },
    /// A grid of lines scrolling down a dark field (G-01) — the pattern
    /// that makes a repeated or dropped frame visible on the screen
    /// instead of only in a counter.
    ///
    /// Both knobs are optional because both have a default, and the
    /// default lives in `lunalux-pattern`: `None` reaches the command
    /// line as a flag that is simply not passed.
    /// The beep-and-flash A/V sync reference (G-03): three circles and
    /// three beeps, then a fourth of each that is visibly and audibly
    /// different, off one media clock.
    ///
    /// The only pattern here that sends **sound as well as picture**, and
    /// the only one whose point is the relationship between the two — so
    /// a receiver watching it needs to be playing the audio for it to
    /// mean anything.
    SyncTest {
        /// Milliseconds between blips.
        period: Option<u64>,
        /// Add the falling ball that lands on each blip.
        bounce: bool,
    },
    Grid {
        /// Pixels between grid lines.
        pitch: Option<u32>,
        /// Rows the picture moves down per frame; negative scrolls up,
        /// and zero — a real answer, not a missing one — holds it still.
        scroll: Option<i32>,
    },
    /// LAT-01's large frame counter and stepping bar — the picture for
    /// reading the delay between two tiles of the same source. `None`
    /// leaves the ruler's length to `lunalux-pattern`.
    Latency {
        steps: Option<u32>,
    },
}

/// Which shape a row's audio takes on the wire (UI-04).
///
/// Two shapes, because two kinds of receiver: LunaLux and most software
/// take the 2110-30 default, and the Blackmagic converter only *embeds*
/// its native 16 channels at 125 µs whatever its caps advertise (bench,
/// 2026-09-21) — `--tone-embed` on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToneShape {
    /// Stereo at a 1 ms packet time.
    #[default]
    Standard,
    /// 16 channels at 125 µs, for SDI-embedding gear.
    Embed,
}

impl ToneShape {
    fn as_str(self) -> &'static str {
        match self {
            ToneShape::Standard => "standard",
            ToneShape::Embed => "embed",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            ToneShape::Standard => "stereo, 1 ms",
            ToneShape::Embed => "SDI embed, 16 ch, 125 µs",
        }
    }

    fn from_page(value: Option<&str>) -> ToneShape {
        match value {
            Some("embed") => ToneShape::Embed,
            _ => ToneShape::Standard,
        }
    }
}

/// A row's audio, which is orthogonal to its picture (UI-04, the owner:
/// *"in my mind tone should be a checkbox on every pattern"*). `None` on
/// [`DemoRequest::tone`] is tone off — a picture and no sound, which is
/// what every row sent before this existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToneRequest {
    /// The channel identification signal instead of a steady tone: channel
    /// n beeps n times while the numeral n blinks on whichever picture was
    /// chosen (AUD-01/AUD-02). The check that settled the converter's
    /// channel map, with no terminal.
    pub ident: bool,
    pub shape: ToneShape,
    /// Odd channels in antiphase — the wiring diagnostic. Meaningless with
    /// `ident`, whose channels never sound at once.
    pub antiphase: bool,
}

impl ToneRequest {
    fn describe(&self) -> String {
        let what = if self.ident { "channel ID" } else { "tone" };
        let antiphase = if self.antiphase && !self.ident {
            ", antiphase"
        } else {
            ""
        };
        format!("{what} ({}{antiphase})", self.shape.describe())
    }
}

impl PatternRequest {
    /// One phrase naming the pattern, for the state a browser polls.
    fn describe(&self, width: u32, height: u32, rate: u32) -> String {
        match self {
            PatternRequest::Bars { level } => {
                format!("{level}% colour bars, {width}x{height}@{rate}")
            }
            PatternRequest::Solid { color } => format!("solid {color}, {width}x{height}@{rate}"),
            PatternRequest::Gradient => format!("gradient, {width}x{height}@{rate}"),
            PatternRequest::Image { path } => format!("{path}, at its own size, @{rate}"),
            PatternRequest::SyncTest { period, bounce } => {
                let mut how = String::new();
                if let Some(period) = period {
                    how.push_str(&format!("{period} ms apart, "));
                }
                if *bounce {
                    how.push_str("bouncing ball, ");
                }
                format!("A/V sync test, {how}{width}x{height}@{rate}")
            }
            PatternRequest::Grid { pitch, scroll } => {
                // Only what was actually asked for is named. Printing
                // "default" in place of a number the sender has not
                // chosen yet would be this panel guessing at it.
                let mut how = String::new();
                if let Some(pitch) = pitch {
                    how.push_str(&format!("{pitch}px pitch, "));
                }
                if let Some(scroll) = scroll {
                    how.push_str(&format!("{scroll} rows/frame, "));
                }
                format!("scrolling grid, {how}{width}x{height}@{rate}")
            }
            PatternRequest::Latency { .. } => {
                format!("latency counter, {width}x{height}@{rate}")
            }
        }
    }
}

/// What the Test Pattern Sender panel asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoRequest {
    pub pattern: PatternRequest,
    pub width: u32,
    pub height: u32,
    pub rate: u32,
    pub moving: bool,
    /// Which of the settings file's configured send groups to use — an
    /// index into `send.groups`, the same range the Settings panel shows
    /// as "Multicast groups we send on". Used only when `destination` is
    /// `None`.
    pub group_index: u32,
    /// Where the operator typed that this row should send, when it is not
    /// one of the range's groups (UI-05). `Some` wins over `group_index`.
    pub destination: Option<SocketAddrV4>,
    /// The box's receiver to patch, e.g. `"SDI 1"` — freeform, the same
    /// way "Point a receiver at a stream" already takes it, because the
    /// bench has no list of the box's receivers to offer as a picker (only
    /// its senders, which `status.channels` already shows).
    ///
    /// **Empty means patch nothing.** A stream started by a controller
    /// (M6-07) is already going where the controller said, and the
    /// Connections panel routes it without this machine typing a channel
    /// name anywhere.
    pub channel: String,
    /// Also open a viewer window on this machine, on the same stream — the
    /// full loop the brief calls "the demo worth showing someone".
    pub watch: bool,
    /// "Large packets (LunaLux receivers only)" (ADR 0035 decision 2): an
    /// 8000-byte payload budget ([`lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET`])
    /// instead of `lunalux-pattern`'s standard 1208. Off by default, and
    /// never automatic.
    ///
    /// The machine's MTU is checked twice: the engine refuses it on a
    /// media interface at 1500 before anything starts (the page greys it
    /// with the same sentence), and `lunalux-pattern` refuses a datagram
    /// its interface cannot carry.
    pub large_packets: bool,
    /// The row's audio, whatever the picture (UI-04). `None` is tone off.
    ///
    /// For the A/V sync test the beeps *are* the audio, so there this is
    /// always `Some`, carries only a [`ToneShape`], and never asks for the
    /// ident or antiphase — `lunalux-pattern` refuses a second essence
    /// under the blips, and so does [`DemoRequest::from_page`].
    pub tone: Option<ToneRequest>,
}

impl DemoRequest {
    /// The picture's phrase with the sound's after it, for the line the
    /// page and a controller's description show.
    pub fn describe(&self) -> String {
        let picture = self.pattern.describe(self.width, self.height, self.rate);
        match (&self.pattern, &self.tone) {
            (PatternRequest::SyncTest { .. }, Some(tone)) if tone.shape == ToneShape::Embed => {
                format!("{picture}, beeps in {}", tone.shape.describe())
            }
            (PatternRequest::SyncTest { .. }, _) | (_, None) => picture,
            (_, Some(tone)) => format!("{picture} + {}", tone.describe()),
        }
    }

    /// The sound that goes out as a stream of its own (P-10): a tone under
    /// any picture but the sync test. Its process and its sender come and
    /// go with Tone, and the picture's are never touched by it — the owner
    /// at bench day 3: *"stopping audio on a test pattern need not stop the
    /// video and vice versa."*
    ///
    /// `None` for the two sounds that belong to their picture: the sync
    /// test's beeps, whose whole point is their alignment with its flashes,
    /// and the channel ident, whose numeral blinks on the picture with
    /// each beep. Those stay in the picture's own process.
    pub fn separate_sound(&self) -> Option<ToneRequest> {
        match (&self.pattern, self.tone) {
            (PatternRequest::SyncTest { .. }, _) => None,
            (_, Some(tone)) if !tone.ident => Some(tone),
            _ => None,
        }
    }

    /// What the picture's own process is asked for: this request less the
    /// sound that is sent apart from it.
    pub fn picture(&self) -> DemoRequest {
        let mut picture = self.clone();
        if self.separate_sound().is_some() {
            picture.tone = None;
        }
        picture
    }

    /// Whether `other` asks for exactly this picture and differs only in
    /// its separate sound — a change Apply makes without restarting the
    /// picture (P-10).
    pub fn only_sound_differs(&self, other: &DemoRequest) -> bool {
        self != other && self.picture() == other.picture()
    }

    /// A request for row `row`, read from the JSON the Test Pattern Sender
    /// panel's Start sends.
    ///
    /// Also how a restart reads back what a row was started with (N-11,
    /// [`crate::started`]): that file is this shape written down by
    /// [`DemoRequest::to_page`], so there is one reader for both.
    pub(crate) fn from_page(body: &Value, row: usize) -> Result<Self, String> {
        Self::from_page_on(body, row, lunalux_config::MulticastRange::default().port)
    }

    /// [`DemoRequest::from_page`], with the port a destination typed as a
    /// bare group takes — the send range's, so a row typed `239.21.155.7`
    /// sends on the same port as every other row on this machine (UI-05).
    pub(crate) fn from_page_on(
        body: &Value,
        row: usize,
        default_port: u16,
    ) -> Result<Self, String> {
        // UI-05: any group the operator typed. Blank or absent is the row's
        // own group from the send range, which is what `group_index` says.
        let destination = match body.get("destination").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => {
                Some(crate::groups::parse(text, default_port)?)
            }
            _ => None,
        };
        // Blank is a real answer, not a missing one: it means patch nothing,
        // which is how this is started when the stream's destination is
        // somebody else's to decide (M6-07).
        let channel = body
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let pattern = match body.get("pattern").and_then(Value::as_str) {
            Some("bars") => PatternRequest::Bars {
                level: body
                    .get("level")
                    .and_then(Value::as_u64)
                    .map(|v| v as u8)
                    .unwrap_or(100),
            },
            Some("solid") => {
                let color = body
                    .get("color")
                    .and_then(Value::as_str)
                    .filter(|c| !c.trim().is_empty())
                    .ok_or("Solid needs a colour.")?
                    .to_string();
                PatternRequest::Solid { color }
            }
            Some("gradient") => PatternRequest::Gradient,
            Some("sync-test") => PatternRequest::SyncTest {
                // Zero is how the page spells a blank box; the blip period
                // has a default in `lunalux-pattern` and a blank field means
                // "whatever that is".
                period: body
                    .get("period")
                    .and_then(Value::as_u64)
                    .filter(|period| *period > 0),
                bounce: body.get("bounce").and_then(Value::as_bool).unwrap_or(false),
            },
            Some("grid") => PatternRequest::Grid {
                // What the request leaves out stays out, all the way to the
                // command line: `lunalux-pattern` holds the grid's defaults,
                // and a copy of them here would be a second opinion free to
                // drift from it. A zero pitch is how the page spells a blank
                // box; a zero *scroll* is a real answer ("hold it still"),
                // which is why only one of the two is filtered.
                pitch: body
                    .get("pitch")
                    .and_then(Value::as_u64)
                    .filter(|pitch| *pitch > 0)
                    .map(|pitch| pitch as u32),
                scroll: body
                    .get("scroll")
                    .and_then(Value::as_i64)
                    .map(|scroll| scroll as i32),
            },
            Some("latency") => PatternRequest::Latency {
                // Blank is zero on the page, and means the tool's own ruler.
                steps: body
                    .get("steps")
                    .and_then(Value::as_u64)
                    .filter(|steps| *steps > 0)
                    .map(|steps| steps as u32),
            },
            Some("image") => {
                let path = body
                    .get("image_path")
                    .and_then(Value::as_str)
                    .filter(|p| !p.trim().is_empty())
                    .ok_or("Image needs a file path on this machine.")?
                    .to_string();
                PatternRequest::Image { path }
            }
            _ => return Err("No such pattern.".to_string()),
        };
        // Channel ID implies tone: the ident *is* a tone, one channel at a
        // time, so ticking it alone is the same request as ticking both.
        let ident = body
            .get("channel_id")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tone_on = ident || body.get("tone").and_then(Value::as_bool).unwrap_or(false);
        let shape = ToneShape::from_page(body.get("shape").and_then(Value::as_str));
        let tone = match &pattern {
            // The sync test's beeps are its audio and its whole point; the
            // only thing about them the page may choose is their shape.
            PatternRequest::SyncTest { .. } => Some(ToneRequest {
                ident: false,
                shape,
                antiphase: false,
            }),
            _ if tone_on => Some(ToneRequest {
                ident,
                shape,
                antiphase: !ident
                    && body
                        .get("antiphase")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
            }),
            _ => None,
        };
        Ok(DemoRequest {
            tone,
            pattern,
            width: body.get("width").and_then(Value::as_u64).unwrap_or(1920) as u32,
            height: body.get("height").and_then(Value::as_u64).unwrap_or(1080) as u32,
            rate: body.get("rate").and_then(Value::as_u64).unwrap_or(60) as u32,
            moving: body.get("moving").and_then(Value::as_bool).unwrap_or(false),
            // Blank means this row's own group — row 1 to group 1, row 2 to
            // group 2 — never the first one twice, which would be two
            // generators interleaving their packets into one stream.
            group_index: body
                .get("group_index")
                .and_then(Value::as_u64)
                .unwrap_or(row as u64) as u32,
            destination,
            channel,
            watch: body.get("watch").and_then(Value::as_bool).unwrap_or(false),
            large_packets: large_packets_on_page(body),
        })
    }

    /// This request in the page's own JSON shape — what
    /// [`DemoRequest::from_page`] reads back unchanged.
    ///
    /// What the request leaves out stays out, for the reason `from_page`
    /// gives: `lunalux-pattern` holds those defaults.
    pub(crate) fn to_page(&self) -> Value {
        let mut page = json!({
            "width": self.width,
            "height": self.height,
            "rate": self.rate,
            "moving": self.moving,
            "group_index": self.group_index,
            "destination": self.destination.map(|d| d.to_string()),
            "channel": self.channel,
            "watch": self.watch,
            "large_packets": self.large_packets,
        });
        let fields = match &self.pattern {
            PatternRequest::Bars { level } => json!({ "pattern": "bars", "level": level }),
            PatternRequest::Solid { color } => json!({ "pattern": "solid", "color": color }),
            PatternRequest::Gradient => json!({ "pattern": "gradient" }),
            PatternRequest::Image { path } => json!({ "pattern": "image", "image_path": path }),
            PatternRequest::SyncTest { period, bounce } => {
                json!({ "pattern": "sync-test", "period": period, "bounce": bounce })
            }
            PatternRequest::Grid { pitch, scroll } => {
                json!({ "pattern": "grid", "pitch": pitch, "scroll": scroll })
            }
            PatternRequest::Latency { steps } => json!({ "pattern": "latency", "steps": steps }),
        };
        if let (Some(page), Some(fields)) = (page.as_object_mut(), fields.as_object()) {
            page.extend(fields.clone());
        }
        // Only written when there is sound, so a row started before UI-04
        // reads back — and is written back — exactly as it was.
        if let (Some(page), Some(tone)) = (page.as_object_mut(), &self.tone) {
            let sync = matches!(self.pattern, PatternRequest::SyncTest { .. });
            page.insert("tone".into(), json!(!sync));
            page.insert("channel_id".into(), json!(tone.ident));
            page.insert("shape".into(), json!(tone.shape.as_str()));
            page.insert("antiphase".into(), json!(tone.antiphase));
        }
        page
    }
}

/// Where a demo session has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoPhase {
    /// Starting the sender, waiting for the wire, or patching the box.
    Starting,
    /// Sending continuously, and the box is patched onto it.
    Live,
    /// The operator pressed Stop.
    Stopped,
    /// Could not start, or the sender stopped on its own.
    Failed,
}

impl DemoPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            DemoPhase::Starting => "starting",
            DemoPhase::Live => "live",
            DemoPhase::Stopped => "stopped",
            DemoPhase::Failed => "failed",
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self, DemoPhase::Stopped | DemoPhase::Failed)
    }
}

/// The sender's own counters, read back from `lunalux-pattern --json`'s
/// stats lines on its stdout — the numbers `SenderStatsSnapshot` already
/// has, not re-measured here.
#[derive(Debug, Clone, Copy, Default)]
pub struct DemoStats {
    pub elapsed_s: f64,
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub slots_skipped: u64,
    pub packets_queued: u64,
    pub payload_bytes: u64,
    pub tx_packets: u64,
    pub tx_drops: u64,
    pub tx_packets_late: u64,
    pub rtcp_reports: u64,
    pub rtcp_dropped: u64,
    pub unexplained_drops: bool,
    /// Whether the sender's pacer runs at real-time priority, as the
    /// kernel reports it (LX-14). `None` from a pattern too old to say.
    pub realtime: Option<bool>,
}

/// The row's line when a sender's pacer runs at ordinary priority (LX-14):
/// what happened, what it costs, and the one thing that fixes it. The
/// installers grant `cap_sys_nice` to `lunalux-pattern`; nothing else an
/// operator can do from Settings grants it.
pub const ORDINARY_PRIORITY_WARNING: &str = "Sending at ordinary priority.\n\
     This machine refused LunaLux real-time priority, so packets leave late when it is busy.\n\
     Installing LunaLux again grants it.";

/// Everything the UI shows about the one Demo session there can be.
#[derive(Debug, Clone)]
pub struct DemoState {
    pub phase: DemoPhase,
    /// What is happening, or what went wrong — one sentence.
    pub message: String,
    /// What to do about it, when there is something to do.
    pub advice: Option<String>,
    pub started_unix_ms: u64,
    pub pattern: String,
    pub channel: String,
    /// `address:port` this session is sending to.
    pub destination: String,
    /// What the box's `active` document said once patched.
    pub resolved: Option<String>,
    /// The SDP `lunalux-pattern` wrote for this stream, verbatim — the file
    /// the owner spent an evening not having (R-20). Present from the
    /// moment the sender is on the wire, so the page can show it copyable
    /// and offer to keep it in the saved-streams folder.
    pub sdp: Option<String>,
    /// The file this row's sound is advertised with while it has one: an
    /// audio sender of its own, in the picture's session (P-10).
    pub sound_sdp: Option<String>,
    pub watch: bool,
    pub stats: Option<DemoStats>,
    pub log: Vec<String>,
    /// What this session was started with — so the page shows a row the
    /// operator did not start this time (a restart, a controller) with
    /// its own settings, and Apply changes only what they change (N-15).
    pub request: DemoRequest,
    /// Why this session is not sending although its generator is running
    /// — nothing has left it for [`NOT_SENDING_AFTER_S`] — or `None` while
    /// it is. Judged from the generator's own byte counter, not from
    /// whether it was started (N-15).
    pub not_sending: Option<String>,
}

impl DemoState {
    fn starting(request: &DemoRequest) -> Self {
        Self {
            phase: DemoPhase::Starting,
            message: "Starting lunalux-pattern…".to_string(),
            advice: None,
            started_unix_ms: crate::clock::unix_ms(),
            // Large packets belong in the line an operator reads while the
            // row runs: only LunaLux receivers on a jumbo network take them.
            pattern: described(request),
            channel: request.channel.clone(),
            destination: String::new(),
            resolved: None,
            sdp: None,
            sound_sdp: None,
            watch: request.watch,
            stats: None,
            log: Vec::new(),
            request: request.clone(),
            not_sending: None,
        }
    }
}

/// How long [`DemoHandle::stop_and_wait`] gives a session to tear itself
/// down in order — disconnect the box, then stop the sender — before
/// reaping what is left regardless. Long enough for a device that answers
/// slowly; the caller is a button press or an IS-05 disable, not a hot
/// path.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// The processes one session owns, and whether the session has already
/// been reaped.
///
/// The shape R-35 gave [`crate::watch::WatchHandle`], for the same reason
/// and now on the sending side. Before, both children lived in [`run`]'s
/// own stack frame: the only thing on this machine that could stop a
/// `lunalux-pattern` was the demo thread coming round to noticing a flag,
/// and anything else could ask and hope. That was survivable while there
/// was exactly one sender and one Stop button. G-02 gives every sender row
/// its own process and its own start/stop, so *restarting a row* is now an
/// ordinary gesture — and a restart that leaves the previous generator
/// alive puts two `lunalux-pattern` processes on one multicast group, each
/// interleaving its packets into the other's stream. That is the sending
/// side's version of R-35's orphan, and it is worse: an orphaned viewer
/// only wastes a machine, while an orphaned sender corrupts a stream.
///
/// So the handle holds the children and any thread can end them.
/// `reaped` closes the other half of the race — a stop that lands while a
/// process is still being *spawned*, where there is nothing yet to kill.
/// The spawner offers its newborn to [`DemoHandle::hold_sender`] (or
/// [`hold_viewer`](DemoHandle::hold_viewer)), which hands it straight back
/// if the session is already over, and the spawner kills what it just
/// started rather than walking away from it.
#[derive(Default)]
struct OwnedProcesses {
    sender: Option<Box<dyn LaunchedProcess>>,
    /// The viewer window this session was asked to open, if any. Owned
    /// here too so that reaping a session is one act rather than two.
    viewer: Option<Box<dyn LaunchedProcess>>,
    /// The row's sound, when it is a stream of its own
    /// ([`DemoRequest::separate_sound`]): a `lunalux-pattern tone` beside
    /// the picture's process, started and stopped without it (P-10).
    sound: Option<Box<dyn LaunchedProcess>>,
    /// Set by [`DemoHandle::reap`] and never cleared: a session that has
    /// been reaped stays reaped, so nothing spawned afterwards can be
    /// installed into it.
    reaped: bool,
}

/// A demo in flight: shared state, the processes it owns, and the flag the
/// UI can set.
pub struct DemoHandle {
    state: Mutex<DemoState>,
    stop: AtomicBool,
    processes: Mutex<OwnedProcesses>,
    /// Where this session keeps its files — the run folder its picture's
    /// SDP is written to, and its sound's beside it. Set once by [`run`].
    folder: Mutex<Option<std::path::PathBuf>>,
    /// Held while the row's sound is being started or stopped, so an Apply
    /// and the session's own thread never do it at once.
    sound_change: Mutex<()>,
}

impl DemoHandle {
    fn new(request: &DemoRequest) -> Self {
        Self {
            state: Mutex::new(DemoState::starting(request)),
            stop: AtomicBool::new(false),
            processes: Mutex::new(OwnedProcesses::default()),
            folder: Mutex::new(None),
            sound_change: Mutex::new(()),
        }
    }

    pub fn snapshot(&self) -> DemoState {
        self.state.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Ask this session to stop, and do not return until it has.
    ///
    /// The wait is what makes a restart safe: when this returns, this
    /// row's `lunalux-pattern` is gone from this machine and cannot come
    /// back, so a replacement started a moment later is the only thing
    /// sending on that group.
    ///
    /// The *order* matters as much as the fact, which is why this waits
    /// for the session's own thread first instead of reaping straight
    /// away: that thread disconnects the box's receiver before it stops
    /// the sender, so a box is never left locked to a group nothing is
    /// feeding any more. The reap afterwards is the backstop for the case
    /// the wait exists to survive — a thread wedged on a device that has
    /// been unplugged must not wedge the button that stops it, and must
    /// not leave a generator running either.
    /// Adds a line to this session's log, for what happens to it from
    /// outside its own thread — a restart putting its routes back (UI-04).
    pub fn note(&self, line: impl Into<String>) {
        self.log(line);
    }

    pub fn stop_and_wait(&self) {
        self.stop();
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !self.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.reap();
    }

    /// Kills this session's processes now, from whichever thread asks, and
    /// bars any later spawn from installing one.
    ///
    /// Idempotent, and safe to call before either process exists or after
    /// both have gone: the point is that when this returns, this session
    /// has nothing running on this machine and cannot acquire anything.
    pub fn reap(&self) {
        // Set first, so the demo thread reads its processes disappearing
        // underneath it as the stop it is, rather than as a sender that
        // died on its own.
        self.stop();
        let (mut sender, mut viewer, mut sound) = {
            let mut owned = self.processes.lock().unwrap();
            owned.reaped = true;
            (owned.sender.take(), owned.viewer.take(), owned.sound.take())
        };
        // Killing outside the lock: `kill` waits for the child, and a
        // spawner arriving meanwhile must be able to read `reaped` and
        // deal with its own newborn rather than block behind this.
        if let Some(process) = viewer.as_mut() {
            process.kill();
        }
        if let Some(process) = sound.as_mut() {
            process.kill();
        }
        if let Some(process) = sender.as_mut() {
            process.kill();
        }
    }

    /// Hands this session's generator to the handle. `Some` back means the
    /// session was already reaped while this was starting, and the caller
    /// must kill what it just started.
    #[must_use]
    fn hold_sender(&self, process: Box<dyn LaunchedProcess>) -> Option<Box<dyn LaunchedProcess>> {
        let mut owned = self.processes.lock().unwrap();
        if owned.reaped {
            return Some(process);
        }
        owned.sender = Some(process);
        None
    }

    /// The same, for the viewer window a session was asked to open.
    #[must_use]
    fn hold_viewer(&self, process: Box<dyn LaunchedProcess>) -> Option<Box<dyn LaunchedProcess>> {
        let mut owned = self.processes.lock().unwrap();
        if owned.reaped {
            return Some(process);
        }
        owned.viewer = Some(process);
        None
    }

    /// The same, for the row's sound.
    #[must_use]
    fn hold_sound(&self, process: Box<dyn LaunchedProcess>) -> Option<Box<dyn LaunchedProcess>> {
        let mut owned = self.processes.lock().unwrap();
        if owned.reaped {
            return Some(process);
        }
        owned.sound = Some(process);
        None
    }

    /// Hands the row's sound back to be killed, if it has one.
    fn take_sound(&self) -> Option<Box<dyn LaunchedProcess>> {
        self.processes.lock().unwrap().sound.take()
    }

    /// The row's sound process, if it has one, and what it is doing.
    fn poll_sound(&self) -> Option<ProcessState> {
        self.processes
            .lock()
            .unwrap()
            .sound
            .as_mut()
            .map(|p| p.poll())
    }

    /// Non-blocking: what this session's generator is doing. One reaped
    /// out from under the demo thread reads as exited, which is what it is.
    fn poll_sender(&self) -> ProcessState {
        self.processes
            .lock()
            .unwrap()
            .sender
            .as_mut()
            .map_or(ProcessState::Exited { code: None }, |p| p.poll())
    }

    /// The same for the viewer, and `None` when this session never opened
    /// one — which is different from one that has exited.
    fn poll_viewer(&self) -> Option<ProcessState> {
        self.processes
            .lock()
            .unwrap()
            .viewer
            .as_mut()
            .map(|p| p.poll())
    }

    /// Forgets a viewer that closed on its own. The sender keeps going;
    /// only the window is gone.
    fn drop_viewer(&self) {
        self.processes.lock().unwrap().viewer = None;
    }

    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().phase.is_finished()
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn update(&self, edit: impl FnOnce(&mut DemoState)) {
        edit(&mut self.state.lock().unwrap());
    }

    fn log(&self, line: impl Into<String>) {
        let line = line.into();
        self.update(|s| s.log.push(line));
    }
}

/// What a demo needs from the rest of the tool.
pub struct DemoContext {
    /// Which of this machine's pattern sender rows this session *is*
    /// (G-02, named at ADR 0024). It carries the row's key and label
    /// rather than only its position, so a row's stream is advertised as
    /// that row's source and no other — and so a session already running
    /// keeps speaking for the row it started as even if the operator
    /// reshapes the list underneath it.
    pub row: crate::pattern_sender::Row,
    pub device: NmosClient<TcpTransport>,
    pub interface: String,
    pub interface_address: Option<Ipv4Addr>,
    pub results: ResultsStore,
    pub receiving: Receiving,
    pub launcher: Arc<dyn ProcessLauncher>,
    /// The groups this machine is configured to send on — the choices a
    /// `group_index` picks from.
    pub send_groups: MulticastRange,
    /// How long to wait for the sender to reach the wire before giving up.
    pub arrival_budget: ArrivalBudget,
    /// This machine's NMOS node (ADR 0018): while this demo is sending, its
    /// stream is one of the node's senders.
    pub node: Arc<Node>,
    /// The node interfaces this machine's senders leave by, for the
    /// registration's `interface_bindings`.
    pub interface_bindings: Vec<String>,
    /// Whether this machine's clock setting is PTP (UI-04): a row follows
    /// it rather than carrying a flag of its own, so the stream is
    /// launched with `--ptp` exactly when Settings says PTP is on and the
    /// clock is locked by the time it starts (N-15).
    pub ptp: bool,
    /// How long to wait for that clock to lock before starting
    /// free-running instead — [`PTP_LOCK_WAIT`] outside tests.
    pub ptp_lock_wait: Duration,
}

/// Marks this machine's standing pattern sender as no longer sending,
/// however this session ends.
///
/// A guard rather than a call on each exit path, for the same reason
/// [`crate::receiving::ReceivingGuard`] is one: `run` returns from five
/// places and a stop that forgot this would leave the node claiming to
/// send something that is not on the wire — precisely the silent lie
/// M4-06 spent a session chasing on the box's receivers.
///
/// The sender resource itself **stays**. Until M6-07 this removed it,
/// because a sender that existed only while it ran was the honest shape
/// for one nobody could start remotely. Now that a controller can start
/// it, taking it off the network between runs would take away the very
/// thing they would use to do so.
struct NodeRegistration {
    node: Arc<Node>,
    key: String,
}

impl Drop for NodeRegistration {
    fn drop(&mut self) {
        self.node.sender_transmitting(&self.key, false);
    }
}

/// Takes a row's sound off the node however its session ends (P-10): the
/// sound is on the wire only while the session is, so its sender is too.
struct SoundLeaves {
    node: Arc<Node>,
    key: String,
}

impl Drop for SoundLeaves {
    fn drop(&mut self) {
        self.node.remove_sender(&self.key);
    }
}

/// Starts a demo on its own thread and hands back its handle.
pub fn spawn(context: DemoContext, request: DemoRequest) -> Arc<DemoHandle> {
    let handle = Arc::new(DemoHandle::new(&request));
    let thread_handle = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("bench-demo".into())
        .spawn(move || run(&context, &request, &thread_handle))
        .expect("a thread for the demo");
    handle
}

fn run(context: &DemoContext, request: &DemoRequest, handle: &Arc<DemoHandle>) {
    let Some(destination) = request
        .destination
        .or_else(|| context.send_groups.socket(request.group_index))
    else {
        return fail(
            handle,
            &format!(
                "there is no group {} configured to send on",
                request.group_index + 1
            ),
            "Pick a different destination group, or add more groups to \"Multicast groups we \
             send on\" in System.",
        );
    };
    handle.update(|s| s.destination = destination.to_string());

    let folder = match context.results.create_run() {
        Ok(f) => f,
        Err(e) => {
            return fail(
                handle,
                "this demo could not be saved",
                &format!(
                    "check that {} exists and can be written to: {e}",
                    context.results.root().display()
                ),
            )
        }
    };
    if handle.stopping() {
        return stopped(handle);
    }

    // N-15: a stream declares its clock once, in the file it starts with,
    // so a PTP row waits for the clock it is going to declare. A row that
    // started first and let the clock lock under it would say `localmac`
    // for the rest of its life.
    let ptp = match context.ptp.then(|| wait_for_ptp_lock(context, handle)) {
        None => false,
        Some(ClockWait::Locked) => true,
        Some(ClockWait::NotLocked) => {
            handle.log(format!(
                "This machine's PTP clock did not lock within {} s, so this row is sending \
                 free-running (its SDP says localmac). When the clock locks it restarts on PTP \
                 by itself, and every receiver it feeds is patched again.",
                context.ptp_lock_wait.as_secs()
            ));
            false
        }
        Some(ClockWait::Stopped) => return stopped(handle),
    };
    let sdp_path = folder.path.join("pattern.sdp");
    *handle.folder.lock().unwrap() = Some(folder.path.clone());
    // The picture's own process. A tone is a process of its own beside it
    // (P-10), started once the picture is on the node.
    let args = pattern_args(
        &request.picture(),
        destination,
        &sdp_path,
        &context.interface,
        &context.row.stream,
        ptp,
    );

    let stats_handle = Arc::clone(handle);
    let on_stdout = Arc::new(move |line: String| {
        if let Some(stats) = parse_stats(&line) {
            stats_handle.update(|s| s.stats = Some(stats));
        }
    });
    let stderr_handle = Arc::clone(handle);
    let on_stderr = Arc::new(move |line: String| stderr_handle.log(format!("pattern: {line}")));

    let process =
        match context
            .launcher
            .spawn(Binary::Pattern, &args, on_stderr, on_stdout)
        {
            Ok(p) => p,
            Err(message) => return fail(
                handle,
                &message,
                "run `cargo build --release -p lunalux-pattern` by hand to see why, or check the \
             log below for what it already said.",
            ),
        };
    // The handle owns it from here, so this row's Stop — or a restart of
    // the row from another thread — can reap it without waiting for the
    // loop below (R-35's rule, on the sending side). A stop that landed
    // while the spawn was in flight gets the process handed back, and it
    // goes now: a generator belonging to a session that is already over is
    // a second process on somebody's multicast group.
    if let Some(mut late) = handle.hold_sender(process) {
        late.kill();
        return stopped(handle);
    }
    handle.log("Started lunalux-pattern — sending continuously.".to_string());

    // The SDP is published before anything can go wrong with *receiving*,
    // because the case where nothing arrives here is exactly the case an
    // operator needs it for: sending to another machine, or to a box this
    // Mac cannot see its own multicast on. R-20 put this after the arrival
    // check, so the two-machine workflow it was written to enable was the
    // one workflow that never showed an SDP.
    let sdp_text = match read_sdp_when_written(&sdp_path) {
        Ok(text) => text,
        Err(e) => {
            handle.reap();
            return fail(
                handle,
                &format!("lunalux-pattern did not leave an SDP file behind: {e}"),
                "Check the log below for what it said on its own.",
            );
        }
    };
    handle.update(|s| s.sdp = Some(sdp_text.clone()));

    // The stream is on the wire and its transport file exists, so from here
    // until this demo ends it is one of this machine's NMOS senders — and a
    // controller can find it without anybody typing an address. Registered
    // before the arrival check for the same reason the SDP is published
    // before it: a stream sent to another machine is not expected to come
    // back to this one, and that is exactly the case where being findable
    // matters most.
    let key = context.row.key.clone();
    let registration = match context.node.register_sender(&SenderRegistration {
        key: key.clone(),
        // The label a controller reads stays put across every pattern this
        // ever sends: it is the name of the *source on this machine*, and
        // a source that renamed itself whenever its picture changed would
        // break every saved route pointing at it. What it is sending goes
        // in the description, where a change is information rather than a
        // new identity.
        label: context.row.label.clone(),
        description: format!(
            "LunaLux test pattern on {destination} — {}",
            request.describe()
        ),
        // The picture's half: its sound, when it has any, is a sender of
        // its own (P-10). One sender carrying both left a converter's audio
        // input routed to a *video* sender — broken, as Connections read it,
        // while the sound played.
        sdp: picture_part(&sdp_text),
        interface_bindings: context.interface_bindings.clone(),
        controllable: true,
    }) {
        Ok(id) => {
            // Whichever door started this, the node now says the same
            // thing as the wire.
            context.node.sender_transmitting(&key, true);
            handle.log(format!(
                "Advertised as NMOS sender {id} on this machine's node — a controller can find \
                 it without being told an address."
            ));
            Some(NodeRegistration {
                node: Arc::clone(&context.node),
                key: key.clone(),
            })
        }
        // Not fatal, and deliberately so: the sender is sending, the SDP is
        // on screen, and everything an operator can do by hand still works.
        // Only the finding-it-automatically part is missing, so that is
        // what the message says.
        Err(e) => {
            handle.log(format!(
                "Sending, but not advertised over NMOS — {e} {}",
                e.what_to_do()
            ));
            None
        }
    };

    // The row's sound, as a sender of its own beside the picture (P-10):
    // the picture's own beeps or ident cut out of its file, or a tone of
    // its own started now. It leaves the node with the session, however
    // the session ends.
    let _sound_leaves = SoundLeaves {
        node: Arc::clone(&context.node),
        key: context.row.sound_key(),
    };
    if only(&sdp_text, MediaType::Audio).is_some() {
        if let Err(problem) = advertise_sound(context, handle, request, &sdp_text, &sdp_text) {
            handle.log(format!("Its sound is not advertised: {problem}"));
        }
    } else if request.separate_sound().is_some() {
        if let Err(problem) = start_sound(context, handle, request) {
            handle.log(format!(
                "Its sound did not start: {problem}. The picture is sending."
            ));
        }
    }

    match wait_for_arrival(context, handle, destination) {
        Arrival::Fatal => {
            handle.reap();
            return;
        }
        Arrival::Seen => {}
        // Not an error. A stream sent to another machine is not expected to
        // come back to this one — multicast loopback is off by default
        // project-wide — so this is a note, and the sender keeps sending.
        Arrival::NotSeen => {
            handle.log(format!(
                "Nothing arrived back on {destination} via {} — expected when the receiver is \
                 another machine. Still sending; the SDP above is what to give it.",
                context.interface
            ));
        }
    }

    // Patching the configured box is what Demo *offers*, not what the
    // sender depends on. On a bench where the box is unreachable — a
    // Thunderbolt bridge between two Macs being the live example — killing
    // the sender because the patch failed takes down the exact stream the
    // operator is about to hand the SDP for. The sender only dies for
    // sender reasons; a patch that cannot happen is reported and skipped.
    // With no control address configured there is nothing to even try —
    // attempting it produced "cannot reach the video device at :8090", an
    // empty address rendering as a bare port, which sends an operator
    // looking for a network fault that does not exist (2026-08-30).
    let resolved = if request.channel.trim().is_empty() {
        // Nothing was named to patch. A controller started this and has
        // already decided where the stream goes (M6-07), or the operator
        // left the field blank because this machine is the source and
        // somewhere else is the destination.
        handle.log("Sending. Route it from Connections, or use the SDP above.".to_string());
        None
    } else if !crate::status::names_a_device(&context.device.endpoint()) {
        handle.log(
            "Not patched: no device control address is set. Still sending — \
             use the SDP above to point a receiver here yourself."
                .to_string(),
        );
        None
    } else {
        let patched = context
            .device
            .find_video_receiver(&request.channel)
            .and_then(|receiver| {
                context
                    .device
                    .patch_receiver(&receiver, StreamSource::Sdp(&sdp_text), true)
                    .map(|()| receiver)
            });
        match patched {
            Ok(receiver) => {
                std::thread::sleep(Duration::from_millis(400));
                let resolved = confirm_patch(&context.device, &request.channel, &receiver);
                handle.log(resolved.clone());
                Some(resolved)
            }
            Err(e) => {
                handle.log(format!(
                    "{} was not patched — {e}. {} Still sending; use the SDP above to \
                     point a receiver here yourself.",
                    request.channel.trim(),
                    e.what_to_do()
                ));
                None
            }
        }
    };
    handle.update(|s| {
        s.phase = DemoPhase::Live;
        s.message = match &resolved {
            Some(text) => text.clone(),
            // Who is receiving it is the node's to say (P-10): the page
            // reads it from Connections, beside this.
            None => String::new(),
        };
        s.resolved = resolved;
    });

    let mut receiving_guard: Option<ReceivingGuard> = None;
    if request.watch {
        receiving_guard = Some(context.receiving.begin());
        let viewer_args = ViewerArgs {
            sdp_paths: vec![sdp_path.clone()],
            iface: context.interface.clone(),
            snapshot_path: folder.path.join("snapshot.png"),
            identity: None,
        };
        let progress_handle = Arc::clone(handle);
        match watch::spawn_viewer(context.launcher.as_ref(), &viewer_args, move |line| {
            progress_handle.log(format!("viewer: {line}"));
        }) {
            Ok(p) => match handle.hold_viewer(p) {
                None => handle.log("Opened a viewer window on the pattern stream.".to_string()),
                // Stopped while the window was opening. Kill it here
                // rather than leave a viewer nothing on this machine knows
                // about — R-35's orphan, exactly.
                Some(mut late) => {
                    late.kill();
                    drop(receiving_guard.take());
                    return stopped(handle);
                }
            },
            Err(message) => {
                handle.log(format!(
                    "Could not open a viewer window: {message} — sending anyway."
                ));
            }
        }
    }

    let mut rate = RateWatch::default();
    loop {
        match rate.judge(handle.snapshot().stats) {
            Some(Judged::Stopped(reason)) => {
                handle.log(format!("Not sending: {reason}"));
                handle.update(|s| s.not_sending = Some(reason));
            }
            Some(Judged::Resumed) => {
                handle.log("Sending again.".to_string());
                handle.update(|s| s.not_sending = None);
                if registration.is_some() {
                    context.node.sender_transmitting(&context.row.key, true);
                }
            }
            None => {}
        }
        // Every pass, not once: a controller enabling the row meanwhile
        // would otherwise leave the node saying it sends. A no-op when
        // the node already agrees.
        if rate.stopped {
            context.node.sender_transmitting(&context.row.key, false);
        }
        if handle.stopping() {
            if let Some(outcome) = disconnect(&context.device, &request.channel) {
                handle.log(format!("Disconnecting {}…", request.channel));
                handle.log(outcome);
            }
            handle.log("Stopping lunalux-pattern…".to_string());
            handle.reap();
            drop(receiving_guard.take());
            return stopped(handle);
        }
        if let ProcessState::Exited { code } = handle.poll_sender() {
            // Reaped from another thread between the check above and this
            // one: a stop, not a generator that died, and it must not be
            // reported to the operator as a crash.
            if handle.stopping() {
                drop(receiving_guard.take());
                return stopped(handle);
            }
            // The sender is gone but the box may still be patched onto its
            // now-dead group — exactly the silent gap M4-11 exists to
            // close, so this disconnects it rather than leaving the box
            // locked to nothing.
            if let Some(outcome) = disconnect(&context.device, &request.channel) {
                handle.log(outcome);
            }
            handle.reap();
            drop(receiving_guard.take());
            return fail(
                handle,
                &format!(
                    "lunalux-pattern stopped sending on its own ({})",
                    exit_description(code)
                ),
                "Check the log below for why, and press Start again.",
            );
        }
        // The row's sound dying on its own is not the picture's business:
        // it leaves the node and says so, and the picture keeps sending.
        // A stop is noticed at the top of the next pass instead.
        if let (Some(ProcessState::Exited { code }), false) =
            (handle.poll_sound(), handle.stopping())
        {
            let _changing = handle.sound_change.lock().unwrap();
            if matches!(handle.poll_sound(), Some(ProcessState::Exited { .. })) {
                let _ = handle.take_sound();
                withdraw_sound(context, handle);
                handle.log(format!(
                    "Its sound stopped on its own ({}), and {} is off the node. The picture is \
                     still sending; Apply with Tone ticked starts the sound again.",
                    exit_description(code),
                    context.row.sound_label()
                ));
                handle.update(|s| {
                    s.request.tone = None;
                    s.pattern = described(&s.request);
                });
            }
        }
        if let Some(ProcessState::Exited { code }) = handle.poll_viewer() {
            handle.log(format!(
                "The viewer window closed on its own ({}) — still sending.",
                exit_description(code)
            ));
            handle.drop_viewer();
            drop(receiving_guard.take());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Waits until `destination` is actually carrying video, polling the
/// sender process meanwhile so a build that starts and immediately exits
/// is reported as that rather than as a timeout.
/// Whether this machine could see the stream it is sending.
enum Arrival {
    /// Seen locally — the sender is definitely on the wire.
    Seen,
    /// Nothing arrived where this machine listened. **Not a failure**: a
    /// stream aimed at another machine or at a box does not come back here.
    NotSeen,
    /// The sender died, or the check could not run at all.
    Fatal,
}

fn wait_for_arrival(
    context: &DemoContext,
    handle: &Arc<DemoHandle>,
    destination: SocketAddrV4,
) -> Arrival {
    handle.update(|s| {
        s.message = format!("Checking that video is arriving on {destination}…");
    });
    let Some(local) = context.interface_address else {
        fail(
            handle,
            &format!(
                "this machine has no network address on {}",
                context.interface
            ),
            "Plug the network cable in, or choose the right interface in System.",
        );
        return Arrival::Fatal;
    };

    for _ in 0..context.arrival_budget.attempts {
        if handle.stopping() {
            stopped(handle);
            return Arrival::Fatal;
        }
        if let ProcessState::Exited { code } = handle.poll_sender() {
            fail(
                handle,
                &format!(
                    "lunalux-pattern stopped on its own before any video arrived ({})",
                    exit_description(code)
                ),
                "Check the log below for what it said.",
            );
            return Arrival::Fatal;
        }
        match arrival::sample(
            *destination.ip(),
            destination.port(),
            local,
            context.arrival_budget.sample,
        ) {
            Ok(sample) if sample.is_arriving() => {
                handle.log(format!(
                    "Video is arriving on {destination} ({} packets a second while sampling).",
                    sample.packets_per_second
                ));
                return Arrival::Seen;
            }
            Ok(_) => {}
            Err(e) => {
                fail(
                    handle,
                    &format!("could not check whether video is arriving: {e}"),
                    "Check that nothing else is already using that port, and that the \
                     interface is the right one.",
                );
                return Arrival::Fatal;
            }
        }
    }
    // Timing out here is information, not a verdict. It was a real fault
    // once (a sender pointed at the wrong wire), but it is also the normal
    // result of sending to anything other than this machine — so it is
    // reported by the caller and the stream stays up.
    Arrival::NotSeen
}

/// What waiting for this machine's PTP clock came to.
enum ClockWait {
    Locked,
    NotLocked,
    Stopped,
}

/// Waits up to `context.ptp_lock_wait` for this machine's PTP clock to be
/// locked, saying so on the row while it does. Normally the clock is
/// already locked and this returns on its first look (ADR 0030 §2); it
/// waits when Bench and its follower have just started together — the
/// N-11 restart the bench day caught declaring `localmac`.
fn wait_for_ptp_lock(context: &DemoContext, handle: &Arc<DemoHandle>) -> ClockWait {
    let deadline = Instant::now() + context.ptp_lock_wait;
    let mut waited = false;
    loop {
        if handle.stopping() {
            return ClockWait::Stopped;
        }
        if host_clock_locked() {
            if waited {
                handle.log("This machine's PTP clock is locked — sending on it.".to_string());
            }
            return ClockWait::Locked;
        }
        if Instant::now() >= deadline {
            return ClockWait::NotLocked;
        }
        if !waited {
            waited = true;
            handle.update(|s| {
                s.message = format!(
                    "Waiting up to {} s for this machine's PTP clock to lock…",
                    context.ptp_lock_wait.as_secs()
                );
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether this machine's PTP clock is locked right now — the region's own
/// answer ([`lunalux_ptp_clock::PublishedClock::is_locked`]), read the slow
/// way so a region left by a dead service is not taken for a lock.
pub(crate) fn host_clock_locked() -> bool {
    lunalux_ptp_clock::HostClock::open()
        .and_then(|clock| clock.read())
        .is_ok_and(|clock| clock.is_locked())
}

/// What [`RateWatch`] concluded from a new stats line.
#[derive(Debug, PartialEq)]
enum Judged {
    /// Nothing has left for [`NOT_SENDING_AFTER_S`]; the reason, in words.
    Stopped(String),
    /// Bytes are leaving again.
    Resumed,
}

/// Whether a running generator is actually putting anything on the wire,
/// judged from its own byte counter (N-15). A process that is alive and
/// advertised is not a stream: the bench day had one at 10% CPU sending
/// nothing, still called sending.
///
/// Measured on the generator's own clock (`elapsed_s`), so a stats line
/// that reaches Bench late is not mistaken for a stream that stopped.
#[derive(Debug, Default)]
struct RateWatch {
    /// `(elapsed_s, payload_bytes)` when the counter last moved.
    moved: Option<(f64, u64)>,
    stopped: bool,
}

impl RateWatch {
    fn judge(&mut self, stats: Option<DemoStats>) -> Option<Judged> {
        let stats = stats?;
        let (since, bytes) = *self.moved.get_or_insert((0.0, 0));
        if stats.payload_bytes > bytes {
            self.moved = Some((stats.elapsed_s, stats.payload_bytes));
            return std::mem::take(&mut self.stopped).then_some(Judged::Resumed);
        }
        let idle = stats.elapsed_s - since;
        if self.stopped || idle < NOT_SENDING_AFTER_S {
            return None;
        }
        self.stopped = true;
        Some(Judged::Stopped(format!(
            "lunalux-pattern is running but nothing has left it for {idle:.0} s."
        )))
    }
}

/// Read the SDP `lunalux-pattern` writes at startup, giving it a moment to
/// appear: the file lands a beat after the process does, and this is now on
/// the path before any other wait.
/// The transport file `request` will send under on this row, before
/// anything is sending it (UI-07).
///
/// Asked of `lunalux-pattern` itself, with exactly the arguments the real
/// run gets plus `--sdp-only`: the file comes from the code that writes the
/// real one, so what receivers are patched with is what arrives — not a
/// second description of the stream kept in step by hand. It opens a
/// socket to learn its source address and sends nothing, so it is safe
/// while the old stream is still on the group.
///
/// The clock is the one [`run`] will choose if nothing changes before it
/// starts: PTP when the setting says so and the clock is locked now. If it
/// locks or loses lock in between, the real file differs and Apply patches
/// again with it (see `App::apply_demo`).
pub(crate) fn predict_sdp(context: &DemoContext, request: &DemoRequest) -> Result<String, String> {
    let destination = request
        .destination
        .or_else(|| context.send_groups.socket(request.group_index))
        .ok_or_else(|| format!("there is no group {} to send on", request.group_index + 1))?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lunalux-apply-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join("predicted.sdp");
    let ptp = context.ptp && host_clock_locked();
    let mut args = pattern_args(
        &request.picture(),
        destination,
        &path,
        &context.interface,
        &context.row.stream,
        ptp,
    );
    args.push("--sdp-only".to_string());
    let predicted = context
        .launcher
        .spawn(Binary::Pattern, &args, ignore(), ignore())
        .and_then(|mut process| {
            let text = read_sdp_when_written(&path).map_err(|e| e.to_string());
            // Already gone for a real `--sdp-only`; reaped either way.
            process.kill();
            text
        });
    let _ = std::fs::remove_dir_all(&dir);
    predicted.map_err(|e| format!("lunalux-pattern could not describe the new stream: {e}"))
}

/// Whether two transport files describe the same stream to a receiver:
/// equal but for the `o=` line, whose session id is new on every run and
/// which no receiver fits itself to.
pub(crate) fn same_stream(a: &str, b: &str) -> bool {
    fn body(sdp: &str) -> impl Iterator<Item = &str> {
        sdp.lines()
            .map(str::trim_end)
            .filter(|line| !line.starts_with("o=") && !line.is_empty())
    }
    body(a).eq(body(b))
}

/// One essence of a transport file, cut out as a complete file of its own:
/// the session lines and that essence's `m=` section. Nothing is rewritten
/// — every LunaLux sender writes its `c=`, `a=source-filter`, `a=ts-refclk`
/// and `a=mediaclk` per media section, the reason the OBS output's two
/// cuts work (`lunalux-ffi`'s `only`). `None` when there is no such
/// essence, or the file does not parse.
pub(crate) fn only(sdp: &str, wanted: MediaType) -> Option<String> {
    let mut description = lunalux_sdp::parse(sdp).ok()?.description;
    description.media.retain(|media| media.media_type == wanted);
    (!description.media.is_empty()).then(|| description.to_sdp_string())
}

/// The picture's half of a row's transport file: what its sender is
/// advertised with and its receivers are patched with (P-10). The whole
/// file when it does not parse, so nothing is lost to a cut that failed.
pub(crate) fn picture_part(sdp: &str) -> String {
    only(sdp, MediaType::Video).unwrap_or_else(|| sdp.to_string())
}

/// `sound`'s audio, described in `picture`'s session: the picture's
/// session lines — its `o=` above all — with the sound's `m=` section.
///
/// The `o=` is what pairs the two (N-16): Connections carries a picture's
/// sound to a converter's audio input by finding the audio sender, on the
/// same device, whose file shares the picture's session. A row's sound
/// that comes from a process of its own has a session of its own, so it
/// is described in the picture's — the two are one source, sent apart.
fn in_session_of(sound: &str, picture: &str) -> Option<String> {
    let mut described = lunalux_sdp::parse(picture).ok()?.description;
    let audio: Vec<_> = lunalux_sdp::parse(sound)
        .ok()?
        .description
        .media
        .into_iter()
        .filter(|media| media.media_type == MediaType::Audio)
        .collect();
    if audio.is_empty() {
        return None;
    }
    described.media = audio;
    Some(described.to_sdp_string())
}

/// Advertises row's sound, `sound` being any file carrying it, as an audio
/// sender of its own in the session of `picture` (P-10).
///
/// Not controllable: it is on the wire from the moment it exists, and
/// leaves the node when it stops — Tone off, the row stopping — the way a
/// terminal pattern's senders do. A controller routes from it like any
/// converter's audio output, and audio follows video onto it.
fn advertise_sound(
    context: &DemoContext,
    handle: &Arc<DemoHandle>,
    request: &DemoRequest,
    picture: &str,
    sound: &str,
) -> Result<String, String> {
    let sdp = in_session_of(sound, picture)
        .ok_or_else(|| "its transport file carries no sound to advertise".to_string())?;
    let what = match (&request.pattern, &request.tone) {
        (PatternRequest::SyncTest { .. }, _) => "the A/V sync test's beeps".to_string(),
        (_, Some(tone)) => tone.describe(),
        (_, None) => "sound".to_string(),
    };
    context
        .node
        .register_sender(&SenderRegistration {
            key: context.row.sound_key(),
            label: context.row.sound_label(),
            description: format!(
                "The sound of LunaLux test pattern {}: {what}",
                context.row.name
            ),
            sdp: sdp.clone(),
            interface_bindings: context.interface_bindings.clone(),
            controllable: false,
        })
        .map_err(|e| format!("{e} {}", e.what_to_do()))?;
    handle.update(|s| s.sound_sdp = Some(sdp.clone()));
    Ok(sdp)
}

/// Takes row's sound off the node, if it was there.
fn withdraw_sound(context: &DemoContext, handle: &DemoHandle) {
    context.node.remove_sender(&context.row.sound_key());
    handle.update(|s| s.sound_sdp = None);
}

/// Where `request`'s picture goes, or why it has nowhere to go.
fn destination_of(context: &DemoContext, request: &DemoRequest) -> Result<SocketAddrV4, String> {
    request
        .destination
        .or_else(|| context.send_groups.socket(request.group_index))
        .ok_or_else(|| format!("there is no group {} to send on", request.group_index + 1))
}

/// Starts `request`'s separate sound beside its running picture, and
/// advertises it (P-10). Returns the file its sender is advertised with.
///
/// The picture is not touched: this is how Tone on reaches the wire
/// without the half second of black the bench day saw. The sound sends to
/// the picture's group two ports along — where `--with-tone` always put
/// it — and on the clock the picture's own file declares, so the two
/// carry one timeline.
pub(crate) fn start_sound(
    context: &DemoContext,
    handle: &Arc<DemoHandle>,
    request: &DemoRequest,
) -> Result<String, String> {
    let _changing = handle.sound_change.lock().unwrap();
    let tone = request
        .separate_sound()
        .ok_or_else(|| "this request has no sound of its own to start".to_string())?;
    let picture = handle
        .snapshot()
        .sdp
        .ok_or_else(|| "the picture is not on the wire yet".to_string())?;
    if let Some(mut old) = handle.take_sound() {
        old.kill();
    }
    let destination =
        lunalux_stream::AudioConfig::beside(destination_of(context, request)?).destination;
    let folder = handle
        .folder
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sdp_path = folder.join(format!(
        "sound-{}.sdp",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let ptp = picture.contains("a=ts-refclk:ptp=");
    let args = sound_args(
        &tone,
        destination,
        &sdp_path,
        &context.interface,
        &context.row.stream,
        ptp,
    );
    let log_handle = Arc::clone(handle);
    let on_stderr = Arc::new(move |line: String| log_handle.log(format!("tone: {line}")));
    let process = context
        .launcher
        .spawn(Binary::Pattern, &args, on_stderr, ignore())?;
    if let Some(mut late) = handle.hold_sound(process) {
        late.kill();
        return Err("the row stopped while its sound was starting".to_string());
    }
    let sound = match read_sdp_when_written(&sdp_path) {
        Ok(text) => text,
        Err(e) => {
            if let Some(mut process) = handle.take_sound() {
                process.kill();
            }
            return Err(format!("its tone did not leave an SDP file behind: {e}"));
        }
    };
    let advertised = advertise_sound(context, handle, request, &picture, &sound);
    // A stop that landed meanwhile has already reaped the process; the
    // sender must not outlive it.
    if handle.stopping() || advertised.is_err() {
        if let Some(mut process) = handle.take_sound() {
            process.kill();
        }
        withdraw_sound(context, handle);
    }
    let sdp = advertised?;
    if handle.stopping() {
        return Err("the row stopped while its sound was starting".to_string());
    }
    handle.update(|s| {
        s.request.tone = request.tone;
        s.pattern = described(&s.request);
    });
    handle.log(format!(
        "Its sound is on the wire as {}, a sender of its own on {destination}: {}.",
        context.row.sound_label(),
        tone.describe()
    ));
    Ok(sdp)
}

/// Stops row's separate sound and takes it off the node, leaving the
/// picture exactly as it was (P-10). Nothing to do when it has none.
pub(crate) fn stop_sound(context: &DemoContext, handle: &Arc<DemoHandle>) {
    let _changing = handle.sound_change.lock().unwrap();
    let had = handle
        .take_sound()
        .map(|mut process| process.kill())
        .is_some();
    withdraw_sound(context, handle);
    handle.update(|s| {
        if s.request.separate_sound().is_some() {
            s.request.tone = None;
        }
        s.pattern = described(&s.request);
    });
    if had {
        handle.log(format!(
            "Its sound stopped, and {} is off the node. The picture was not touched.",
            context.row.sound_label()
        ));
    }
}

/// The line a row shows for what it sends.
fn described(request: &DemoRequest) -> String {
    if request.large_packets {
        format!("{} · large packets", request.describe())
    } else {
        request.describe()
    }
}

fn read_sdp_when_written(path: &Path) -> std::io::Result<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => return Ok(text),
            Ok(_) | Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// What to tell the operator once a patch has actually been sent — the box's
/// own `active` document, read back, the same honesty
/// `App::patch_receiver` gives the manual panel.
fn confirm_patch(
    device: &NmosClient<TcpTransport>,
    channel: &str,
    receiver: &lunalux_nmos::Receiver,
) -> String {
    match device.receiver_active(receiver) {
        Ok(state) if state.enabled => match state.listening_to {
            Some(dest) => format!("{channel} is now receiving {dest}."),
            None => format!(
                "{channel} was patched, but the device has not resolved a destination for it \
                 yet — check the device itself."
            ),
        },
        Ok(_) => format!(
            "{channel} was patched, but the device reports it is not receiving — check the device \
             itself."
        ),
        Err(e) => format!(
            "{channel} was patched, but that could not be confirmed: {} {}",
            e,
            e.what_to_do()
        ),
    }
}

/// Switches a receiver off and says what the box now reports — the same
/// shape `App::disconnect_receiver` gives the manual panel, as a free
/// function here because a demo tears itself down from its own thread, not
/// from an `App` method call.
/// `None` when nothing was patched in the first place — a session started
/// by a controller, or one the operator left the channel blank for. There
/// is a real difference between "put back as it was" and "there was
/// nothing to put back", and a log line claiming the first when the second
/// is true sends an operator looking at the wrong box.
fn disconnect(device: &NmosClient<TcpTransport>, channel: &str) -> Option<String> {
    if channel.trim().is_empty() {
        return None;
    }
    let receiver = match device.find_video_receiver(channel) {
        Ok(r) => r,
        Err(e) => {
            return Some(format!(
                "{channel} could not be found to disconnect: {} {}",
                e,
                e.what_to_do()
            ))
        }
    };
    if let Err(e) = device.disconnect_receiver(&receiver) {
        return Some(format!(
            "{channel} could not be disconnected: {} {}",
            e,
            e.what_to_do()
        ));
    }
    std::thread::sleep(Duration::from_millis(400));
    Some(match device.receiver_active(&receiver) {
        Ok(state) if !state.enabled => format!("{channel} disconnected."),
        Ok(_) => format!(
            "{channel} was told to disconnect, but the device still reports it as receiving — \
             check the device itself."
        ),
        Err(e) => format!(
            "{channel} was told to disconnect, but that could not be confirmed: {} {}",
            e,
            e.what_to_do()
        ),
    })
}

/// `lunalux-pattern`'s command-line spelling of `request`, sending to
/// `destination` with its SDP written to `sdp_path` — deliberately with no
/// `--duration`, so the process this starts runs until it is killed.
fn pattern_args(
    request: &DemoRequest,
    destination: SocketAddrV4,
    sdp_path: &Path,
    iface: &str,
    name: &str,
    ptp: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    match &request.pattern {
        PatternRequest::Bars { level } => {
            args.push("bars".to_string());
            args.push("--level".to_string());
            args.push(level.to_string());
        }
        PatternRequest::Solid { color } => {
            args.push("solid".to_string());
            args.push("--color".to_string());
            args.push(color.clone());
        }
        PatternRequest::Gradient => args.push("gradient".to_string()),
        PatternRequest::Image { path } => {
            args.push("image".to_string());
            args.push(path.clone());
        }
        PatternRequest::SyncTest { period, bounce } => {
            args.push("sync-test".to_string());
            // What the panel did not ask for stays out, all the way to
            // the command line: `lunalux-pattern` holds this signal's
            // defaults, and a copy of them here would be a second opinion
            // free to drift from it — the same rule the grid follows.
            if let Some(period) = period {
                args.push("--period".to_string());
                args.push(period.to_string());
            }
            if *bounce {
                args.push("--bounce".to_string());
            }
        }
        PatternRequest::Grid { pitch, scroll } => {
            args.push("grid".to_string());
            if let Some(pitch) = pitch {
                args.push("--pitch".to_string());
                args.push(pitch.to_string());
            }
            if let Some(scroll) = scroll {
                args.push("--scroll".to_string());
                args.push(scroll.to_string());
            }
        }
        PatternRequest::Latency { steps } => {
            args.push("latency".to_string());
            if let Some(steps) = steps {
                args.push("--steps".to_string());
                args.push(steps.to_string());
            }
        }
    }
    match (&request.pattern, &request.tone) {
        // The blips' own essence, reshaped. Standard is the tool's own
        // default and is not spelled, so a sync test with nothing chosen
        // is the command line it always was.
        (PatternRequest::SyncTest { .. }, Some(tone)) => {
            if tone.shape == ToneShape::Embed {
                args.extend(["--channels", "16", "--ptime-us", "125"].map(String::from));
            }
        }
        (PatternRequest::SyncTest { .. }, None) | (_, None) => {}
        (_, Some(tone)) => {
            args.push("--with-tone".to_string());
            if tone.shape == ToneShape::Embed {
                args.push("--tone-embed".to_string());
            }
            if tone.ident {
                args.push("--tone-ident".to_string());
            } else if tone.antiphase {
                args.push("--tone-antiphase".to_string());
            }
        }
    }
    if ptp {
        // The machine's clock, which the node service keeps locked
        // (ADR 0030) and which the session has already waited for (N-15),
        // so the generator's own wait returns on its first look.
        args.push("--ptp".to_string());
        args.push("--ptp-wait".to_string());
        args.push("2".to_string());
    }
    // This row is already one of this machine's senders — Bench registers
    // it under the row's own key — so the generator must not register a
    // second one beside it.
    args.push("--no-nmos".to_string());
    if !matches!(request.pattern, PatternRequest::Image { .. }) {
        args.push("--size".to_string());
        args.push(format!("{}x{}", request.width, request.height));
    }
    args.push("--rate".to_string());
    args.push(request.rate.to_string());
    args.push("--dest".to_string());
    args.push(destination.to_string());
    args.push("--sdp-out".to_string());
    args.push(sdp_path.display().to_string());
    args.push("--iface".to_string());
    args.push(iface.to_string());
    args.push("--json".to_string());
    // The row's own stream name, which the node already advertised in its
    // predicted SDP — the file the real sender writes must say the same.
    args.push("--name".to_string());
    args.push(name.to_string());
    if request.moving {
        args.push("--moving".to_string());
    }
    if request.large_packets {
        args.push("--payload-budget".to_string());
        args.push(lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET.to_string());
    }
    args
}

/// `lunalux-pattern tone`'s command line for a row's separate sound
/// (P-10): the same essence `--with-tone` would have sent beside the
/// picture — in phase unless antiphase was asked for, in the shape chosen
/// — sent by a process of its own, so it can stop and start alone.
fn sound_args(
    tone: &ToneRequest,
    destination: SocketAddrV4,
    sdp_path: &Path,
    iface: &str,
    name: &str,
    ptp: bool,
) -> Vec<String> {
    let mut args = vec!["tone".to_string()];
    if !tone.antiphase {
        args.push("--in-phase".to_string());
    }
    if tone.shape == ToneShape::Embed {
        args.extend(["--channels", "16", "--ptime-us", "125"].map(String::from));
    }
    if ptp {
        args.extend(["--ptp", "--ptp-wait", "2"].map(String::from));
    }
    // Its sender is Bench's, registered in the picture's session.
    args.push("--no-nmos".to_string());
    args.push("--dest".to_string());
    args.push(destination.to_string());
    args.push("--sdp-out".to_string());
    args.push(sdp_path.display().to_string());
    args.push("--iface".to_string());
    args.push(iface.to_string());
    args.push("--json".to_string());
    args.push("--name".to_string());
    args.push(name.to_string());
    args
}

/// Whether a page-shaped request asks for large packets: `large_packets`,
/// or — in a row remembered before N-20 ([`crate::started`]) — a
/// `payload_budget` whose datagrams are over the standard's 1460. That
/// old field was a free number; ADR 0035 has one size, so any such budget
/// comes back as large packets and anything smaller as standard.
fn large_packets_on_page(body: &Value) -> bool {
    if let Some(on) = body.get("large_packets").and_then(Value::as_bool) {
        return on;
    }
    body.get("payload_budget")
        .and_then(Value::as_u64)
        .is_some_and(|budget| {
            // Payload + RTP header + UDP header, as `MAXUDP` counts it.
            budget + 12 + 8 > u64::from(lunalux_nmos::STANDARD_UDP_SIZE_LIMIT)
        })
}

/// Which clock a transport file declares, in the words a row shows beside
/// its stream (UI-04: *the row says which clock the stream declares*).
///
/// Read off the file the running sender wrote rather than off the clock
/// setting, because the two can differ — PTP switched on and not yet
/// locked is a free-running stream, and saying "PTP" there would be the
/// claim this project never makes about timing.
pub fn declared_clock(sdp: &str) -> String {
    let refclk = sdp
        .lines()
        .find_map(|line| line.trim().strip_prefix("a=ts-refclk:"));
    match refclk {
        Some(clock) => match clock.strip_prefix("ptp=") {
            Some("traceable") => "PTP (traceable)".to_string(),
            Some(ptp) => {
                // `IEEE1588-2008:<grandmaster>:<domain>`
                let mut parts = ptp.splitn(3, ':');
                let _version = parts.next();
                match (parts.next(), parts.next()) {
                    (Some(gm), Some(domain)) => {
                        format!("PTP · grandmaster {gm} · domain {domain}")
                    }
                    (Some(gm), None) => format!("PTP · grandmaster {gm}"),
                    _ => "PTP".to_string(),
                }
            }
            None => "free-running (this machine's own clock)".to_string(),
        },
        None => "free-running (no clock named)".to_string(),
    }
}

/// One `--json` stats line from `lunalux-pattern`, or `None` for a line
/// that is not one (its one startup line goes to stderr, never here, but a
/// future warning on stdout should not be mistaken for stats and shown as
/// zeroes).
fn parse_stats(line: &str) -> Option<DemoStats> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    Some(DemoStats {
        elapsed_s: value.get("elapsed_s")?.as_f64()?,
        frames_sent: value.get("frames_sent")?.as_u64()?,
        frames_dropped: value.get("frames_dropped")?.as_u64()?,
        slots_skipped: value.get("slots_skipped")?.as_u64()?,
        packets_queued: value.get("packets_queued")?.as_u64()?,
        payload_bytes: value.get("payload_bytes")?.as_u64()?,
        tx_packets: value.get("tx_packets")?.as_u64()?,
        tx_drops: value.get("tx_drops")?.as_u64()?,
        tx_packets_late: value.get("tx_packets_late")?.as_u64()?,
        rtcp_reports: value.get("rtcp_reports")?.as_u64()?,
        rtcp_dropped: value.get("rtcp_dropped")?.as_u64()?,
        unexplained_drops: value
            .get("unexplained_drops")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        realtime: value.get("realtime").and_then(serde_json::Value::as_bool),
    })
}

fn exit_description(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit code {code}"),
        None => "no exit code".to_string(),
    }
}

fn fail(handle: &Arc<DemoHandle>, problem: &str, advice: &str) {
    handle.update(|s| {
        s.phase = DemoPhase::Failed;
        s.message = capitalize(problem);
        s.advice = Some(advice.to_string());
    });
}

fn stopped(handle: &Arc<DemoHandle>) {
    handle.update(|s| {
        s.phase = DemoPhase::Stopped;
        // The phase says it (P-10: "Stopped — Stopped" was the owner's
        // "unnecessarily wordy").
        s.message = String::new();
        s.advice = None;
    });
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars.collect();
            let mut out = first.to_uppercase().to_string();
            out.push_str(&rest);
            if !out.ends_with('.') {
                out.push('.');
            }
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UI-07: a new run's file differs from its prediction only in the
    /// session id, and that is the same stream; a changed raster or clock
    /// is not.
    #[test]
    fn same_stream_ignores_only_the_session_id() {
        let a = "v=0\r\no=- 1 1 IN IP4 10.0.0.100\r\ns=P\r\nm=video 5004 RTP/AVP 96\r\n\
                 a=fmtp:96 width=1280;height=720\r\na=ts-refclk:localmac=64-4B-F0-14-1F-50\r\n";
        let rerun = a.replace("o=- 1 1", "o=- 99 1");
        assert!(same_stream(a, &rerun));
        assert!(
            same_stream(a, &rerun.replace("\r\n", "\n")),
            "line endings are not a stream"
        );
        assert!(!same_stream(a, &a.replace("height=720", "height=1080")));
        assert!(!same_stream(
            a,
            &a.replace(
                "localmac=64-4B-F0-14-1F-50",
                "ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127"
            )
        ));
    }

    /// N-11: what a restart reads back is what the page sent, for every
    /// pattern the page can start — so a row comes back with the picture
    /// the operator chose, not a default one.
    #[test]
    fn every_request_survives_the_page_shape_unchanged() {
        let base = DemoRequest {
            pattern: PatternRequest::Gradient,
            width: 1280,
            height: 720,
            rate: 50,
            moving: true,
            group_index: 3,
            destination: None,
            channel: "SDI 2".into(),
            watch: true,
            large_packets: true,
            tone: None,
        };
        for pattern in [
            PatternRequest::Bars { level: 75 },
            PatternRequest::Solid {
                color: "#ff0000".into(),
            },
            PatternRequest::Gradient,
            PatternRequest::Image {
                path: "/tmp/slate.png".into(),
            },
            PatternRequest::SyncTest {
                period: Some(500),
                bounce: true,
            },
            PatternRequest::SyncTest {
                period: None,
                bounce: false,
            },
            PatternRequest::Grid {
                pitch: Some(64),
                scroll: Some(0),
            },
            PatternRequest::Grid {
                pitch: None,
                scroll: Some(-2),
            },
            PatternRequest::Latency { steps: Some(40) },
            PatternRequest::Latency { steps: None },
        ] {
            let sync = matches!(pattern, PatternRequest::SyncTest { .. });
            // UI-04: every picture with every sound it can carry. The sync
            // test's beeps are always its sound, so it is never `None`.
            let tones: Vec<Option<ToneRequest>> = if sync {
                vec![
                    Some(ToneRequest::default()),
                    Some(ToneRequest {
                        shape: ToneShape::Embed,
                        ..ToneRequest::default()
                    }),
                ]
            } else {
                vec![
                    None,
                    Some(ToneRequest::default()),
                    Some(ToneRequest {
                        ident: true,
                        shape: ToneShape::Embed,
                        antiphase: false,
                    }),
                    Some(ToneRequest {
                        ident: false,
                        shape: ToneShape::Standard,
                        antiphase: true,
                    }),
                ]
            };
            for tone in tones {
                let request = DemoRequest {
                    pattern: pattern.clone(),
                    tone,
                    ..base.clone()
                };
                let back = DemoRequest::from_page(&request.to_page(), 0).expect("readable");
                assert_eq!(back, request);
            }
        }
        let quiet = DemoRequest {
            large_packets: false,
            tone: None,
            ..base
        };
        assert_eq!(
            DemoRequest::from_page(&quiet.to_page(), 0).expect("readable"),
            quiet
        );
    }

    #[test]
    fn pattern_args_name_the_stream_as_the_row_advertised_it() {
        let request = DemoRequest {
            pattern: PatternRequest::Bars { level: 100 },
            width: 1920,
            height: 1080,
            rate: 60,
            moving: false,
            group_index: 0,
            destination: None,
            channel: "SDI 1".into(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.21.10.1:5004".parse().unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "the-brain · Pattern 1",
            false,
        );
        let at = args.iter().position(|a| a == "--name").expect("--name");
        assert_eq!(args[at + 1], "the-brain · Pattern 1");
    }

    #[test]
    fn pattern_args_never_carry_a_duration_flag() {
        let request = DemoRequest {
            pattern: PatternRequest::Bars { level: 100 },
            width: 1920,
            height: 1080,
            rate: 60,
            moving: true,
            group_index: 0,
            destination: None,
            channel: "SDI 1".into(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.20.20.1:6000".parse().unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert!(
            !args.iter().any(|a| a == "--duration"),
            "a demo sender must run until killed: {args:?}"
        );
        assert_eq!(args[0], "bars");
        assert!(args.contains(&"--moving".to_string()));
        assert!(args.contains(&"1920x1080".to_string()));
        assert!(args.contains(&"239.20.20.1:6000".to_string()));
    }

    #[test]
    fn an_image_pattern_carries_no_size_flag() {
        let request = DemoRequest {
            pattern: PatternRequest::Image {
                path: "/tmp/test.png".into(),
            },
            width: 0,
            height: 0,
            rate: 30,
            moving: false,
            group_index: 0,
            destination: None,
            channel: "SDI 1".into(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.20.20.1:6000".parse().unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "image");
        assert_eq!(args[1], "/tmp/test.png");
        assert!(!args.contains(&"--size".to_string()));
    }

    /// The sync test is the one pattern whose command line the panel
    /// must get right *and* whose value depends on a second essence the
    /// panel never mentions — so what reaches `lunalux-pattern` is worth
    /// pinning: the subcommand, the ball, and nothing invented.
    #[test]
    fn a_sync_test_carries_its_period_and_its_ball() {
        let mut request = DemoRequest {
            pattern: PatternRequest::SyncTest {
                period: Some(750),
                bounce: true,
            },
            width: 1280,
            height: 720,
            rate: 60,
            moving: false,
            group_index: 0,
            destination: None,
            channel: String::new(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.20.20.1:6000".parse().unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "sync-test");
        assert!(args.contains(&"--period".to_string()));
        assert!(args.contains(&"750".to_string()));
        assert!(args.contains(&"--bounce".to_string()));
        assert!(args.contains(&"1280x720".to_string()));

        // A blank period and no ball leave both out, so the sender's own
        // defaults decide — this panel does not hold a second copy of
        // them.
        request.pattern = PatternRequest::SyncTest {
            period: None,
            bounce: false,
        };
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "sync-test");
        assert!(!args.contains(&"--period".to_string()), "{args:?}");
        assert!(!args.contains(&"--bounce".to_string()), "{args:?}");
    }

    /// What a controller reads about the stream says it has sound in it,
    /// because that is the whole difference between this pattern and
    /// every other one here.
    #[test]
    fn a_sync_test_describes_itself_as_a_sync_test() {
        let described = PatternRequest::SyncTest {
            period: Some(500),
            bounce: true,
        }
        .describe(1920, 1080, 60);
        assert!(described.contains("A/V sync test"), "{described}");
        assert!(described.contains("500 ms apart"), "{described}");
        assert!(described.contains("bouncing ball"), "{described}");
        assert!(described.contains("1920x1080@60"), "{described}");
    }

    /// The grid's two knobs are the first pattern options the panel has
    /// that are not a single value, and both have to reach the sender —
    /// a scroll rate that silently fell back to the default would look
    /// like the panel working.
    #[test]
    fn a_grid_carries_its_pitch_and_scroll() {
        let mut request = DemoRequest {
            pattern: PatternRequest::Grid {
                pitch: Some(96),
                scroll: Some(-3),
            },
            width: 1920,
            height: 1080,
            rate: 60,
            moving: false,
            group_index: 0,
            destination: None,
            channel: String::new(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.20.20.1:6000".parse().unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "grid");
        let pitch = args.iter().position(|a| a == "--pitch").expect("--pitch");
        assert_eq!(args[pitch + 1], "96");
        let scroll = args.iter().position(|a| a == "--scroll").expect("--scroll");
        assert_eq!(args[scroll + 1], "-3");
        assert!(args.contains(&"1920x1080".to_string()));

        // ...and a request that named neither says neither, so the grid's
        // defaults stay `lunalux-pattern`'s to define.
        request.pattern = PatternRequest::Grid {
            pitch: None,
            scroll: None,
        };
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/pattern.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "grid");
        assert!(
            !args.iter().any(|a| a == "--pitch" || a == "--scroll"),
            "an unspecified grid must not invent numbers: {args:?}"
        );
    }

    /// ADR 0035 decision 2: large packets are one size, handed to
    /// `lunalux-pattern` as its budget only when the row asked for them.
    #[test]
    fn large_packets_reach_the_sender_as_the_one_budget_only_when_asked_for() {
        let mut request = DemoRequest {
            pattern: PatternRequest::Bars { level: 100 },
            width: 1920,
            height: 1080,
            rate: 60,
            moving: false,
            group_index: 0,
            destination: None,
            channel: String::new(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        let dest: SocketAddrV4 = "239.20.20.1:6000".parse().unwrap();
        let sdp = Path::new("/tmp/pattern.sdp");

        let args = pattern_args(&request, dest, sdp, "en5", "test · Pattern 1", false);
        assert!(
            !args.iter().any(|a| a == "--payload-budget"),
            "standard size must not become a flag: {args:?}"
        );

        request.large_packets = true;
        let args = pattern_args(&request, dest, sdp, "en5", "test · Pattern 1", false);
        let at = args
            .iter()
            .position(|a| a == "--payload-budget")
            .expect("large packets reach lunalux-pattern");
        assert_eq!(args[at + 1], "8000");

        // And the row says so while it runs.
        let state = DemoState::starting(&request);
        assert!(state.pattern.contains("large packets"), "{state:?}");
    }

    /// A row remembered before N-20 carried a free-number budget. It reads
    /// back as large packets when its datagrams were over 1460, and as
    /// standard otherwise; the new field wins when both are there.
    #[test]
    fn a_remembered_payload_budget_reads_back_as_large_packets_or_not() {
        let read = |extra: Value| {
            let mut body = json!({ "pattern": "bars" });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            DemoRequest::from_page(&body, 0).unwrap().large_packets
        };
        assert!(!read(json!({})));
        assert!(read(json!({ "payload_budget": 8000 })));
        assert!(!read(json!({ "payload_budget": 1208 })));
        assert!(!read(json!({ "payload_budget": 0 })));
        assert!(read(json!({ "large_packets": true })));
        assert!(!read(
            json!({ "large_packets": false, "payload_budget": 8000 })
        ));
    }

    #[test]
    fn a_json_stats_line_reads_back_the_fields_lunalux_pattern_writes() {
        let line = r#"{"elapsed_s":5.2,"name":"lunalux-pattern","frames_sent":300,
            "frames_dropped":0,"slots_skipped":0,"packets_queued":90000,"payload_bytes":123456,
            "tx_packets":90001,"tx_drops":0,"tx_packets_late":2,"rtcp_reports":5,
            "rtcp_dropped":0,"unexplained_drops":false}"#;
        let stats = parse_stats(line).expect("a well-formed stats line must parse");
        assert_eq!(stats.frames_sent, 300);
        assert_eq!(stats.tx_packets_late, 2);
        assert!(!stats.unexplained_drops);
        assert_eq!(
            stats.realtime, None,
            "a pattern from before LX-14 says nothing"
        );
    }

    /// LX-14: the pacer's priority rides on every stats line, and a
    /// refusal becomes the row's amber line with what to do about it.
    #[test]
    fn a_sender_refused_real_time_priority_says_so_on_its_row() {
        let line = |realtime: bool| {
            format!(
                r#"{{"elapsed_s":1.0,"frames_sent":60,"frames_dropped":0,"slots_skipped":0,
                "packets_queued":1,"payload_bytes":1,"tx_packets":1,"tx_drops":0,
                "tx_packets_late":0,"rtcp_reports":1,"rtcp_dropped":0,"realtime":{realtime}}}"#
            )
        };
        assert_eq!(parse_stats(&line(true)).unwrap().realtime, Some(true));
        assert_eq!(parse_stats(&line(false)).unwrap().realtime, Some(false));
        assert!(ORDINARY_PRIORITY_WARNING.contains("Installing LunaLux again"));
        assert!(
            !ORDINARY_PRIORITY_WARNING.contains("sudo"),
            "no terminal command on an operator's screen"
        );
    }

    #[test]
    fn a_line_that_is_not_stats_is_not_mistaken_for_zeroes() {
        assert!(parse_stats("pattern: sending 1920x1080@60 to 239.20.20.1:6000").is_none());
        assert!(parse_stats("").is_none());
    }

    // --- G-02: a sender row owns its processes, and reaping is not a
    // request (R-35's rule, applied to the sending side)

    /// A process whose death is observable from outside it, for asserting
    /// that something *was* killed rather than merely dropped.
    struct TrackedProcess {
        killed: Arc<AtomicBool>,
    }

    impl LaunchedProcess for TrackedProcess {
        fn poll(&mut self) -> ProcessState {
            if self.killed.load(Ordering::Relaxed) {
                ProcessState::Exited { code: Some(0) }
            } else {
                ProcessState::Running
            }
        }
        fn kill(&mut self) {
            self.killed.store(true, Ordering::Relaxed);
        }
    }

    fn handle_for_test() -> Arc<DemoHandle> {
        let request = DemoRequest {
            pattern: PatternRequest::Bars { level: 100 },
            width: 1920,
            height: 1080,
            rate: 60,
            moving: false,
            group_index: 0,
            destination: None,
            channel: String::new(),
            watch: false,
            large_packets: false,
            tone: None,
        };
        Arc::new(DemoHandle::new(&request))
    }

    fn tracked() -> (Box<dyn LaunchedProcess>, Arc<AtomicBool>) {
        let killed = Arc::new(AtomicBool::new(false));
        (
            Box::new(TrackedProcess {
                killed: Arc::clone(&killed),
            }),
            killed,
        )
    }

    /// The whole point, in one assertion: whoever needs this row's
    /// generator gone can end it themselves, rather than setting a flag
    /// and trusting the demo thread to come round to it. Two
    /// `lunalux-pattern` processes on one multicast group is a corrupted
    /// stream, not merely a wasted core.
    #[test]
    fn reaping_a_session_kills_the_generator_and_the_window_it_holds() {
        let handle = handle_for_test();
        let (sender, sender_killed) = tracked();
        let (viewer, viewer_killed) = tracked();
        assert!(handle.hold_sender(sender).is_none());
        assert!(handle.hold_viewer(viewer).is_none());

        handle.reap();

        assert!(
            sender_killed.load(Ordering::Relaxed),
            "the generator was not killed"
        );
        assert!(
            viewer_killed.load(Ordering::Relaxed),
            "the viewer window was not killed"
        );
        assert_eq!(
            handle.poll_sender(),
            ProcessState::Exited { code: None },
            "a reaped session must read as having no generator"
        );
        assert_eq!(handle.poll_viewer(), None);
    }

    /// The race the old shape could not close: a row is restarted while
    /// the generator for its *previous* settings is still being spawned,
    /// so there is nothing to kill at the moment the stop is asked for.
    /// The spawner must not walk away from what it then starts.
    #[test]
    fn a_generator_that_finishes_starting_after_a_reap_is_handed_back_to_be_killed() {
        let handle = handle_for_test();
        handle.reap();

        let (process, killed) = tracked();
        let mut late = handle
            .hold_sender(process)
            .expect("a session that has been reaped must not accept a process");
        late.kill();

        assert!(killed.load(Ordering::Relaxed));
        assert_eq!(
            handle.poll_sender(),
            ProcessState::Exited { code: None },
            "the late generator was installed into a session that was already over"
        );

        // And the same for the window, which is spawned later still and so
        // has an even wider race to lose.
        let (process, killed) = tracked();
        let mut late = handle.hold_viewer(process).expect("still reaped");
        late.kill();
        assert!(killed.load(Ordering::Relaxed));
        assert_eq!(handle.poll_viewer(), None);
    }

    /// A viewer an operator closed by hand is not a stop: the row keeps
    /// sending, and only the window is forgotten.
    #[test]
    fn forgetting_a_closed_window_leaves_the_generator_alone() {
        let handle = handle_for_test();
        let (sender, sender_killed) = tracked();
        let (viewer, _) = tracked();
        assert!(handle.hold_sender(sender).is_none());
        assert!(handle.hold_viewer(viewer).is_none());

        handle.drop_viewer();

        assert_eq!(handle.poll_viewer(), None);
        assert_eq!(handle.poll_sender(), ProcessState::Running);
        assert!(!sender_killed.load(Ordering::Relaxed));
        assert!(!handle.stopping(), "forgetting a window is not a stop");
    }

    /// Both are ordinary: a row stopped before its generator ever started,
    /// and a stop that arrives twice because the operator pressed twice.
    #[test]
    fn reaping_is_idempotent_and_safe_before_anything_has_been_spawned() {
        let handle = handle_for_test();
        handle.reap();
        handle.reap();
        assert!(handle.stopping());
    }

    /// `stop_and_wait` is what a restart depends on, and a session whose
    /// thread is wedged (a device that has been unplugged mid-disconnect)
    /// must still come back with nothing running — late, but certain.
    #[test]
    fn stop_and_wait_returns_with_the_generator_dead_even_if_nothing_marks_the_session_finished() {
        let handle = handle_for_test();
        let (sender, killed) = tracked();
        assert!(handle.hold_sender(sender).is_none());

        // No demo thread here at all, so nothing will ever set the phase —
        // the deadline is the only thing that ends this wait.
        let started = Instant::now();
        handle.stop_and_wait();

        assert!(killed.load(Ordering::Relaxed), "the generator survived");
        assert!(
            started.elapsed() >= STOP_TIMEOUT,
            "it did not actually wait for the orderly teardown first"
        );
    }

    // --- UI-04: tone is a checkbox on every pattern -------------------

    fn page(extra: Value) -> Value {
        let mut body = json!({ "pattern": "bars", "level": 100 });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    }

    /// Channel ID is a kind of tone, so ticking it alone asks for tone;
    /// and antiphase means nothing when only one channel sounds at a time.
    #[test]
    fn channel_id_implies_tone_and_drops_antiphase() {
        let request = DemoRequest::from_page(
            &page(json!({ "channel_id": true, "antiphase": true, "shape": "embed" })),
            0,
        )
        .unwrap();
        assert_eq!(
            request.tone,
            Some(ToneRequest {
                ident: true,
                shape: ToneShape::Embed,
                antiphase: false,
            })
        );
        // Tone off, whatever else the page left ticked underneath it.
        let quiet =
            DemoRequest::from_page(&page(json!({ "tone": false, "antiphase": true })), 0).unwrap();
        assert_eq!(quiet.tone, None);
    }

    /// Every picture carries the audio flags the same way, and the numeral
    /// goes on whichever picture it is — the CLI draws it on any of them.
    #[test]
    fn every_picture_takes_the_tone_flags() {
        let dest: SocketAddrV4 = "239.1.1.1:5004".parse().unwrap();
        for pattern in ["bars", "grid", "gradient", "latency"] {
            let request = DemoRequest::from_page(
                &json!({ "pattern": pattern, "channel_id": true, "shape": "embed" }),
                0,
            )
            .unwrap();
            let args = pattern_args(
                &request,
                dest,
                Path::new("/tmp/p.sdp"),
                "en5",
                "test · Pattern 1",
                false,
            );
            for flag in ["--with-tone", "--tone-embed", "--tone-ident"] {
                assert!(args.iter().any(|a| a == flag), "{pattern}: {args:?}");
            }
            assert!(!args.iter().any(|a| a == "--tone-antiphase"), "{args:?}");
        }
        let steady = DemoRequest::from_page(
            &json!({ "pattern": "solid", "color": "red", "tone": true, "antiphase": true }),
            0,
        )
        .unwrap();
        let args = pattern_args(
            &steady,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert!(args.iter().any(|a| a == "--with-tone"), "{args:?}");
        assert!(args.iter().any(|a| a == "--tone-antiphase"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--tone-embed"), "{args:?}");
    }

    /// The acceptance line: an A/V sync row with nothing new chosen sends
    /// exactly what it sent before UI-04. The only new word on its command
    /// line is `--no-nmos`, which changes nothing on the wire — it stops a
    /// second, duplicate registration of a row Bench already advertises.
    #[test]
    fn a_sync_test_with_no_tone_choice_is_the_command_line_it_always_was() {
        let dest: SocketAddrV4 = "239.1.1.1:5004".parse().unwrap();
        let request = DemoRequest::from_page(
            &json!({ "pattern": "sync-test", "period": 500, "bounce": true }),
            0,
        )
        .unwrap();
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        let before: Vec<String> = [
            "sync-test",
            "--period",
            "500",
            "--bounce",
            "--size",
            "1920x1080",
            "--rate",
            "60",
            "--dest",
            "239.1.1.1:5004",
            "--sdp-out",
            "/tmp/p.sdp",
            "--iface",
            "en5",
            "--json",
        ]
        .map(String::from)
        .to_vec();
        // UI-04 added --no-nmos (registration, not the wire) and MV-09 added
        // --name (the SDP's s=, not the wire): strip both, the rest is pinned.
        let mut without_new = Vec::new();
        let mut skip = false;
        for a in &args {
            if skip {
                skip = false;
                continue;
            }
            if a == "--no-nmos" {
                continue;
            }
            if a == "--name" {
                skip = true;
                continue;
            }
            without_new.push(a.clone());
        }
        assert_eq!(without_new, before);
        assert!(args.iter().any(|a| a == "--no-nmos"));
        assert!(args.iter().any(|a| a == "--name"));

        // Ticking tone on a sync test cannot add a second essence under the
        // beeps (the CLI refuses one); the shape is all it may change.
        let embedded = DemoRequest::from_page(
            &json!({ "pattern": "sync-test", "tone": true, "channel_id": true, "shape": "embed" }),
            0,
        )
        .unwrap();
        let args = pattern_args(
            &embedded,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert!(!args
            .iter()
            .any(|a| a.starts_with("--with-tone") || a == "--tone-ident"));
        let channels = args
            .iter()
            .position(|a| a == "--channels")
            .expect("--channels");
        assert_eq!(args[channels + 1], "16");
        let ptime = args
            .iter()
            .position(|a| a == "--ptime-us")
            .expect("--ptime-us");
        assert_eq!(args[ptime + 1], "125");
    }

    /// A row never carries a clock flag of its own: it follows Settings.
    #[test]
    fn ptp_follows_the_clock_setting() {
        let dest: SocketAddrV4 = "239.1.1.1:5004".parse().unwrap();
        let request = DemoRequest::from_page(&page(json!({})), 0).unwrap();
        let free = pattern_args(
            &request,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert!(!free.iter().any(|a| a == "--ptp"), "{free:?}");
        let locked = pattern_args(
            &request,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            true,
        );
        assert!(locked.iter().any(|a| a == "--ptp"), "{locked:?}");
    }

    #[test]
    fn the_latency_picture_is_in_the_list() {
        let dest: SocketAddrV4 = "239.1.1.1:5004".parse().unwrap();
        let request =
            DemoRequest::from_page(&json!({ "pattern": "latency", "steps": 30 }), 0).unwrap();
        assert_eq!(request.pattern, PatternRequest::Latency { steps: Some(30) });
        let args = pattern_args(
            &request,
            dest,
            Path::new("/tmp/p.sdp"),
            "en5",
            "test · Pattern 1",
            false,
        );
        assert_eq!(args[0], "latency");
        assert_eq!(args[1..3], ["--steps".to_string(), "30".to_string()]);
        assert!(args.iter().any(|a| a == "--size"));
    }

    /// The clock line reads the file, not the setting.
    #[test]
    fn a_row_says_which_clock_its_stream_declares() {
        assert_eq!(
            declared_clock("v=0\r\na=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r\n"),
            "PTP · grandmaster 7C-2E-0D-FF-FE-1B-A4-74 · domain 127"
        );
        assert_eq!(
            declared_clock("a=ts-refclk:localmac=64-4B-F0-14-1F-50\n"),
            "free-running (this machine's own clock)"
        );
        assert_eq!(
            declared_clock("a=ts-refclk:ptp=traceable"),
            "PTP (traceable)"
        );
        assert_eq!(declared_clock("v=0\n"), "free-running (no clock named)");
    }

    #[test]
    fn the_row_line_names_the_sound_after_the_picture() {
        let request =
            DemoRequest::from_page(&page(json!({ "channel_id": true, "shape": "embed" })), 0)
                .unwrap();
        assert_eq!(
            request.describe(),
            "100% colour bars, 1920x1080@60 + channel ID (SDI embed, 16 ch, 125 µs)"
        );
    }

    #[test]
    fn messages_from_errors_are_sentences() {
        assert_eq!(capitalize("no such receiver"), "No such receiver.");
        assert_eq!(capitalize("already a sentence."), "Already a sentence.");
    }

    fn at(elapsed_s: f64, payload_bytes: u64) -> Option<DemoStats> {
        Some(DemoStats {
            elapsed_s,
            payload_bytes,
            ..DemoStats::default()
        })
    }

    /// N-15, the bench day's shape: 1.17 Gb/s for four seconds, then
    /// nothing, the process alive. Two seconds of nothing is not sending;
    /// bytes again is sending again.
    #[test]
    fn a_generator_that_stops_putting_bytes_out_is_not_sending() {
        let mut watch = RateWatch::default();
        assert_eq!(watch.judge(None), None, "no stats yet is no verdict");
        for (s, bytes) in [(1.0, 146), (2.0, 292), (3.0, 438), (4.0, 584)] {
            assert_eq!(watch.judge(at(s, bytes)), None);
        }
        assert_eq!(watch.judge(at(5.0, 584)), None, "one quiet second");
        let Some(Judged::Stopped(reason)) = watch.judge(at(6.0, 584)) else {
            panic!("two quiet seconds are not sending");
        };
        assert!(reason.contains("2 s"), "{reason}");
        assert_eq!(watch.judge(at(7.0, 584)), None, "said once");
        assert_eq!(watch.judge(at(8.0, 730)), Some(Judged::Resumed));
        assert_eq!(watch.judge(at(9.0, 876)), None);
    }

    /// A generator that never sent a byte is judged the same way, from
    /// its own start.
    #[test]
    fn a_generator_that_never_sends_is_not_sending() {
        let mut watch = RateWatch::default();
        assert_eq!(watch.judge(at(1.0, 0)), None);
        assert!(matches!(watch.judge(at(2.0, 0)), Some(Judged::Stopped(_))));
    }

    /// Measured on the generator's own clock: stats that reach Bench in a
    /// clump after a stall on this side are not a stream that stopped.
    #[test]
    fn late_stats_lines_are_not_a_stopped_stream() {
        let mut watch = RateWatch::default();
        assert_eq!(watch.judge(at(1.0, 100)), None);
        // The same line read again several polls later: nothing new has
        // been said, and nothing on the generator's clock has passed.
        for _ in 0..10 {
            assert_eq!(watch.judge(at(1.0, 100)), None);
        }
    }
}
