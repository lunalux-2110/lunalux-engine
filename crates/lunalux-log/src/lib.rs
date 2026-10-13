//! One run's diagnostics as one file you can hand to someone else.
//!
//! Task brief: `../lunalux-meta/workflow/task-briefs/archive/`L-01. The owner ran
//! a three-stream performance test, got a good result, and had no way to
//! keep the evidence except a screenshot. This crate is the answer: a
//! **run** — one process lifetime — writes **one JSON Lines file** that is
//! self-contained enough to be read on a machine that has never seen this
//! one, and it is **off unless someone turns it on**.
//!
//! ```text
//!   probe live stream.sdp --log        the default location
//!   probe live stream.sdp --log run.jsonl
//! ```
//!
//! ## What is in the file
//!
//! One JSON object per line, `kind` first. The first line is always
//! `header` — build, machine, resolved configuration, every interface as
//! it stood at start — so nothing afterwards has to be reconstructed from
//! memory (which is exactly what R-28 and P-05 had to do). After it come
//! `receiver_tick` / `sender_tick` / `viewer_tick` records carrying the
//! counters a tool already samples once a second, and `event` records for
//! the transitions between them and for anything that also reached
//! stderr. The last line is `closed`.
//!
//! Ticks record the *snapshot struct*, field for field, not the line a
//! tool rendered from it. A reader gets numbers to compute with rather
//! than prose to parse, and the field names are the ratified counter names
//! `SessionStatsSnapshot` and friends already fix. Each one also carries a
//! `delta` object — what those counters did since this stream's previous
//! tick — so finding the interesting second is reading a column rather
//! than diffing every pair of lines (S-01).
//!
//! ## A glitch has to leave a trace
//!
//! Totals once a second can say a run went wrong but not *when*, and
//! "when" is the whole of a diagnosis: it is what lines a glitch up
//! against a late wave, a box hiccup or the display chain. So the things a
//! glitch could be get an `event` of their own, at the moment they happen:
//! a damaged frame with the size of the gap that damaged it, a frame the
//! consumer never saw, a sequence resync, a stream that stopped arriving
//! and came back, and on the sending side a *late wave* with its onset,
//! peak and duration.
//!
//! A tool does not hunt for these itself. It hands each pass's snapshot to
//! a [`ReceiverWatch`] or a [`SenderWatch`], which say what they cost,
//! where they may run, and why a link losing half its packets still
//! produces a readable file rather than a firehose.
//!
//! ## What it costs
//!
//! Off by default, and off has to mean free. Every call site is written
//!
//! ```no_run
//! # use lunalux_log::{Record, ViewerCounters, Name};
//! # let (name, elapsed_ms, view) = (Name::new("SDI 1"), 0, ViewerCounters::default());
//! if lunalux_log::is_on() {
//!     lunalux_log::log(Record::ViewerTick { name, elapsed_ms, view });
//! }
//! ```
//!
//! so that a closed gate costs one `Ordering::Relaxed` load and builds
//! nothing. That is the whole reason [`is_on`] is public: a tool must be
//! able to skip *building the record*, not just skip writing it.
//!
//! With the gate open, a producer copies a `Copy` snapshot onto a
//! **bounded** queue and returns. It never blocks, never takes a lock,
//! never allocates, and never touches the disk:
//!
//! - **Bounded, drop-and-count.** If the writer cannot keep up, records
//!   are discarded and counted — a media thread waiting on a log queue is
//!   a media thread that has stopped being a media thread. The count is
//!   written into the file as a `log_dropped` record as soon as there is
//!   room again, so a gappy file says out loud that it is gappy rather
//!   than quietly reading as a clean run.
//! - **No allocation on the producer.** `tests/no_alloc_logging.rs` holds
//!   that to zero with a counting allocator, and
//!   `lunalux-net`'s `no_alloc_steady_state.rs` re-proves it with logging
//!   *on* against the real receive and transmit paths.
//! - **Tick cadence only.** Per-packet logging is out of scope by design
//!   (the brief's words: "the owner asked for a switch, not a firehose").
//!
//! ## Where the file goes
//!
//! `<results>/<tool>/<tool>-<stamp>.jsonl`, where `<results>` is the
//! results location this machine's settings already name. Starting a run
//! creates a new file and rotates older ones away, keeping the last
//! [`DEFAULT_KEEP`]: a file is a complete account of one run, never a
//! sediment of several.

mod clock;
mod happened;
mod header;
mod json;
mod name;
mod record;
mod watch;
mod writer;

pub use happened::{happened, recent, Happened, HAPPENED, KEPT};
pub use header::{Header, MachineFacts};
pub use name::{Name, NAME_BYTES};
pub use record::{Event, Record, Value, ViewerCounters};
pub use watch::{
    ReceiverWatch, SenderWatch, COALESCE, LATE_WAVE_FRACTION, LATE_WAVE_QUIET_WINDOWS,
    LATE_WAVE_WINDOW, SIGNAL_LOST_AFTER,
};

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use writer::Message;

/// The build every tool records in its log header: `git describe` at
/// compile time, falling back to the crate version where there is no git.
///
/// One string for the whole workspace, so two tools logging the same run
/// cannot disagree about which build they are.
pub const BUILD: &str = env!("LUNALUX_GIT_VERSION");

/// How many of a tool's log files survive rotation, including the one
/// about to be written. The brief's "keep the last few, say 5".
pub const DEFAULT_KEEP: usize = 5;

/// How many records may be waiting for the writer before they start being
/// dropped.
///
/// Sized for the shape of the traffic rather than for a memory budget:
/// ticks arrive once a second per session, and events in bursts of a few
/// when something changes. 256 absorbs any plausible burst while the
/// writer is blocked on a slow disk, and costs a fixed allocation once, at
/// startup, on the thread that turned logging on.
pub const QUEUE_CAPACITY: usize = 256;

/// The gate. One relaxed load is the entire cost of logging being off.
///
/// Relaxed is right and not a shortcut: the only thing being published is
/// "somebody turned this on", the queue's own synchronisation orders
/// everything that follows, and a producer that misses the flip by a few
/// nanoseconds loses at most one record from the start of a run.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Records discarded because the queue was full, for the life of the
/// process. Written into the file by the writer as soon as it catches up.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// How many logs this process has opened. Bumped by [`start`], never reset.
///
/// A [`ReceiverWatch`] holds a baseline of the counters it last saw, and a
/// baseline taken before an off-and-on-again is worthless: the counters
/// went on climbing while nothing was watching them, and reporting that
/// whole gap as one glitch would put it at the wrong moment and at the
/// wrong size. Comparing this number is how a watch knows to start again
/// from what is true now — one relaxed load per pass, on the same terms as
/// [`is_on`].
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The queue to the writer thread. Created once and kept for the life of
/// the process, so [`log`] reaches it with one atomic load and no lock —
/// turning logging off closes the *file*, it does not tear this down.
static SENDER: OnceLock<SyncSender<Message>> = OnceLock::new();

/// Serialises [`start`] and [`stop`] against each other. Never touched by
/// [`log`], which is the path that has a cost rule.
static CONTROL: Mutex<Option<PathBuf>> = Mutex::new(None);

/// How long [`stop`] waits for the writer to finish the file before
/// giving up and letting the process exit anyway. A tool must not hang on
/// its own diagnostics.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What went wrong opening a log.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("cannot use {} for logs: {source}", .path.display())]
    Directory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot create the log file {}: {source}", .path.display())]
    Create {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Where a log should be written and what to say in its header.
pub struct LogOptions {
    /// The directory logs live under — normally this machine's results
    /// location. The file lands in a `<tool>` subfolder of it.
    pub dir: PathBuf,
    /// An exact file to write instead, from `--log <path>`. Bypasses the
    /// subfolder and the rotation: an operator who names a file means that
    /// file.
    pub path: Option<PathBuf>,
    /// How many of this tool's files to keep, including the new one.
    pub keep: usize,
    /// The header, minus the machine facts and interfaces this crate
    /// gathers itself.
    pub header: Header,
}

impl LogOptions {
    /// Options for `tool` at `build`, writing under `dir`.
    pub fn new(
        dir: impl Into<PathBuf>,
        tool: impl Into<Cow<'static, str>>,
        build: impl Into<String>,
    ) -> LogOptions {
        LogOptions {
            dir: dir.into(),
            path: None,
            keep: DEFAULT_KEEP,
            header: Header::new(tool, build),
        }
    }

    /// Writes to exactly this path instead of the default location.
    pub fn at(mut self, path: Option<PathBuf>) -> LogOptions {
        self.path = path;
        self
    }

    /// Records a resolved setting in the header.
    pub fn setting(mut self, key: impl Into<String>, value: impl Into<String>) -> LogOptions {
        self.header = self.header.setting(key, value);
        self
    }

    /// Records a resolved setting, when there is one.
    pub fn maybe_setting(
        mut self,
        key: impl Into<String>,
        value: Option<impl Into<String>>,
    ) -> LogOptions {
        self.header = self.header.maybe_setting(key, value);
        self
    }
}

/// Whether logging is on.
///
/// One `Ordering::Relaxed` load. Call it *before* building anything a
/// record needs — that is the point of it being here rather than hidden
/// inside [`log`].
#[inline]
pub fn is_on() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Opens a log for this run and turns logging on. Returns the file that
/// will be written.
///
/// The file is created on *this* thread, so a results directory that
/// cannot be written to is an error the caller can show a person now,
/// rather than a silence discovered when they go looking for the file.
/// Calling it again while a log is open closes that one first — Bench's
/// toggle does exactly that.
pub fn start(options: LogOptions) -> Result<PathBuf, LogError> {
    let mut control = CONTROL.lock().unwrap_or_else(|e| e.into_inner());

    let (path, file) = match &options.path {
        Some(exact) => {
            if let Some(parent) = exact.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|source| LogError::Directory {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let file = std::fs::File::create(exact).map_err(|source| LogError::Create {
                path: exact.clone(),
                source,
            })?;
            (exact.clone(), file)
        }
        None => writer::create(&options.dir, &options.header.tool, options.keep)?,
    };

    let opened = writer::Opened {
        file,
        path: path.clone(),
        header: options.header,
        machine: MachineFacts::detect(),
        interfaces: lunalux_net::list_interfaces().unwrap_or_default(),
        opened_at_ms: clock::unix_ms(),
    };

    let sender = sender();
    // The queue is empty of anything urgent at this point and the writer
    // is idle, so a blocking send is safe here in a way it never is on a
    // producer's path.
    if sender.send(Message::Open(Box::new(opened))).is_err() {
        return Err(LogError::Create {
            path,
            source: std::io::Error::other("the log writer thread is gone"),
        });
    }
    *control = Some(path.clone());
    GENERATION.fetch_add(1, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    Ok(path)
}

/// Turns logging off and finishes the file.
///
/// Waits — briefly — for the writer to put the last records on the disk,
/// because "a run is a file you can hand over" is only true if the file is
/// complete when the tool exits. Never waits long: a tool must not hang on
/// its own diagnostics.
pub fn stop() {
    let mut control = CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    ENABLED.store(false, Ordering::Relaxed);
    if control.take().is_none() {
        return;
    }
    let Some(sender) = SENDER.get() else {
        return;
    };
    let (ack, done) = sync_channel(1);
    if sender.send(Message::Close(ack)).is_ok() {
        let _ = done.recv_timeout(CLOSE_TIMEOUT);
    }
}

/// The file currently being written, if any.
pub fn current_path() -> Option<PathBuf> {
    CONTROL.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Waits for everything logged so far to reach the disk.
///
/// For anything that wants to *read* the file while the run is still going
/// — Bench's download link is the reason this exists.
pub fn flush() {
    if let Some(sender) = SENDER.get() {
        let (ack, done) = sync_channel(1);
        if sender.send(Message::Flush(ack)).is_ok() {
            let _ = done.recv_timeout(CLOSE_TIMEOUT);
        }
    }
}

/// Records discarded so far because the queue was full.
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Which log this process is on. See [`GENERATION`].
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// Puts a record on the queue, or counts it as dropped.
///
/// Never blocks and never allocates. Callers still check [`is_on`] first,
/// so that building the record is skipped too; the check here is the
/// backstop for the race between a producer reading the gate and [`stop`]
/// closing the file.
#[inline]
pub fn log(record: Record) {
    if !is_on() {
        return;
    }
    let Some(sender) = SENDER.get() else {
        return;
    };
    if sender.try_send(Message::Record(record)).is_err() {
        // Full, or the writer has gone. Either way the run carries on and
        // the file will say a record is missing.
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Starts an event record. Build it and [`EventBuilder::emit`] it — behind
/// an [`is_on`] check, since the wording usually costs a `format!`.
///
/// ```no_run
/// if lunalux_log::is_on() {
///     lunalux_log::event("signal_lost")
///         .about("SDI 1")
///         .message("no frame for 2.0s")
///         .field("packets", 0u64)
///         .emit();
/// }
/// ```
pub fn event(kind: &'static str) -> EventBuilder {
    EventBuilder {
        event: Event {
            kind,
            subject: Name::EMPTY,
            message: String::new(),
            fields: Vec::new(),
        },
    }
}

/// The event tag of a [`stages`] record.
pub const STAGES: &str = "stages";

/// Where one stream's frames spent the last second, stage by stage (TOOL-05).
///
/// **One shape for every producer** — the wall writes it for each tile,
/// and the OBS plugin for each source and its output (TOOL-08, through
/// `lunalux-ffi`'s `lunalux_log_stages`) — so Bench's Timing page draws
/// "time per frame, by stage" from any run log without knowing which tool
/// wrote it:
///
/// ```text
/// {"kind":"event","event":"stages","subject":"SDI 1","unit":"ms",
///  "frame_ms":16.667,"order":"receive,upload,dispatch",
///  "receive":16.41,"upload":0.62,"dispatch":0.07}
/// ```
///
/// - Every value is a **mean over the window since the last record**, in
///   milliseconds per frame, never a running total — so a stall shows as
///   the second it happened in.
/// - `order` lists the stages in the order a frame passes through them,
///   and each named stage is a field of its own. A stage with nothing to
///   say this window (no frame went through it) is left out of both.
/// - `frame_ms` is the stream's frame period when known, so a reader can
///   say the same numbers in frames, as LAT-02's budget does.
///
/// # The stage names: one vocabulary, everywhere
///
/// The architect's ruling (TOOL-08), so the Timing page compares like with
/// like. A producer uses these names for these things and no others:
///
/// | name | what it times | who writes it |
/// |---|---|---|
/// | `receive` | a frame's **first packet → the frame handed to its consumer**: a wall tile, or OBS (LAT-02's stage 1, "first packet → in OBS") | wall, OBS source |
/// | `decode_wait` | a closed compressed frame's wait for its decoder | wall, OBS source; compressed only |
/// | `decode` | the decode itself | wall, OBS source; compressed only |
/// | `canvas` | in OBS → the first canvas frame it is on (LAT-02 stage 2) | OBS output |
/// | `output` | that canvas frame → the output is given it (stage 3) | OBS output |
/// | `handover` | the output is given it → it is in the sender's queue (stage 4) | OBS output |
/// | `queue` | the wait in the sender's queue (stage 5) | OBS output |
/// | `slot` | the sender taking the frame → the slot its first packet leaves in (stage 6) | OBS output |
/// | `encode` | the encode, compressed only | OBS output |
/// | `upload` | the frame's copy into the GPU's staging ring | wall |
/// | `dispatch` | recording and submitting its unpack pass | wall |
///
/// **Two of them are parts of another, not stages after it**, and each is
/// listed in `order` straight after the stage that holds it:
/// `decode_wait` and `decode` happen inside `receive` (between the frame
/// closing and its hand-over), and `encode` inside `slot`, as LAT-02 says
/// it. A reader adding a record's stages up to a total leaves those three
/// out.
///
/// A name is a lowercase identifier ([`is_stage_name`]); a stage named
/// otherwise is left out of the record rather than written over one of its
/// own fields.
///
/// Tick cadence only, like every other record: it builds `String`s, and
/// nothing at all with the log off.
pub fn stages(subject: &str, frame_ms: Option<f64>, stages: &[(&str, f64)]) {
    if !is_on() {
        return;
    }
    let written = stages.iter().filter(|(name, _)| is_stage_name(name));
    let Some((first, _)) = written.clone().next() else {
        return;
    };
    let mut order = String::from(*first);
    for (name, _) in written.clone().skip(1) {
        order.push(',');
        order.push_str(name);
    }
    let mut builder = event(STAGES)
        .about(subject)
        .field("unit", "ms")
        .field("order", order);
    if let Some(frame_ms) = frame_ms {
        builder = builder.field("frame_ms", frame_ms);
    }
    for (name, ms) in written {
        builder = builder.field(name.to_string(), *ms);
    }
    builder.emit();
}

/// Whether `name` can be a stage in a [`stages`] record: a lowercase
/// identifier (`a`–`z`, `0`–`9`, `_`, starting with a letter, at most 32
/// bytes) that is not one of the record's own fields.
///
/// The record is JSON with each stage a field beside `subject`, `order`
/// and the rest, so a stage called `order` would be a second `order`. A C
/// host names its stages at run time, and this is what keeps its names
/// from writing over the record (TOOL-08).
pub fn is_stage_name(name: &str) -> bool {
    const RECORD_FIELDS: [&str; 9] = [
        "kind",
        "at",
        "uptime_ms",
        "event",
        "subject",
        "message",
        "unit",
        "order",
        "frame_ms",
    ];
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && !RECORD_FIELDS.contains(&name)
}

/// An [`Event`] under construction.
pub struct EventBuilder {
    event: Event,
}

impl EventBuilder {
    /// What the event is about: a session, an interface, a slot.
    pub fn about(mut self, subject: &str) -> EventBuilder {
        self.event.subject = Name::new(subject);
        self
    }

    /// The sentence a person would have been shown.
    pub fn message(mut self, message: impl Into<String>) -> EventBuilder {
        self.event.message = message.into();
        self
    }

    /// A structured field alongside the wording. The key is a name chosen
    /// in code, borrowed for free, or one a host supplied, owned.
    pub fn field(
        mut self,
        key: impl Into<Cow<'static, str>>,
        value: impl Into<Value>,
    ) -> EventBuilder {
        self.event.fields.push((key.into(), value.into()));
        self
    }

    pub fn emit(self) {
        log(Record::Event(self.event));
    }
}

/// Writes `args` to stderr, and mirrors the same line into the run log.
///
/// The brief asks for "anything that today reaches stderr" to be in the
/// file. Rather than a second call at every site, tools say it once
/// through here — see the [`say!`] macro.
pub fn say(args: std::fmt::Arguments<'_>) {
    // The line is going to stderr regardless, so it is formatted whether
    // or not logging is on; there is no gate to win here, only a second
    // copy to avoid.
    let line = args.to_string();
    // Written, and a failure ignored — never `eprintln!`, which panics when
    // the write fails. A stderr whose reader has gone (a closed terminal, a
    // parent that piped it and died) fails every write, and a panic here
    // unwinds whatever thread was only saying something: P-07 found it in
    // the parent watch; V-06 found it taking down LunaLux Viewer's control
    // thread and the thread that turns SIGTERM into a quit.
    {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{line}");
    }
    if is_on() {
        event("stderr").message(line).emit();
    }
}

/// `eprintln!` that also reaches the run log. See [`say`].
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::say(format_args!($($arg)*))
    };
}

fn sender() -> &'static SyncSender<Message> {
    SENDER.get_or_init(|| {
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        // Named like every other thread this project spawns, so it is
        // identifiable in a sample and so the no-allocation harness in
        // `lunalux-net` can tell it apart from a media thread.
        let spawned = std::thread::Builder::new()
            .name("lunalux-log".to_string())
            .spawn(move || writer::run(rx));
        if spawned.is_err() {
            // No thread means no writer. The queue fills once and every
            // record after that is counted as dropped, which is the same
            // honest failure as a writer that cannot keep up.
            ENABLED.store(false, Ordering::Relaxed);
        }
        tx
    })
}

/// The exact file a `--log[=PATH]` flag names, or `None` meaning "the
/// default location".
///
/// Every tool spells the flag the same way — absent is off, bare is the
/// default location, with a path is that file — so the interpretation
/// lives here once rather than in four `main`s that could drift.
pub fn flag_path(flag: &Path) -> Option<PathBuf> {
    (!flag.as_os_str().is_empty()).then(|| flag.to_path_buf())
}

/// Starts a log and says where it went, or says why it could not and
/// carries on regardless.
///
/// The policy, in one place: a tool never fails to do its job because its
/// diagnostics could not be written. An operator who asked for a log and
/// did not get one is told on stderr, at the top of the run, where they
/// will see it.
pub fn start_or_say(options: LogOptions) {
    let tool = options.header.tool.clone();
    match start(options) {
        Ok(path) => eprintln!("{tool}: logging this run to {}", path.display()),
        Err(e) => eprintln!("{tool}: not logging this run — {e}"),
    }
}

/// Resolves the directory logs go in from a results location.
///
/// One function so that every tool, and Bench's Settings panel, name the
/// same folder — the panel shows an operator where to look, and being
/// wrong about it is worse than not showing it.
pub fn log_dir(results: &Path) -> PathBuf {
    results.join("logs")
}
