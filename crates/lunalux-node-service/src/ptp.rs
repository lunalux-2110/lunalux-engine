//! PTP as a machine service, beside NMOS.
//!
//! **ADR 0030** — *PTP is a machine-level service: one follower, every
//! tool consumes it.* The owner's framing is the design: "it feels like a
//! system level setting… much like our NMOS stuff it feels like PTP is a
//! separately switchable portion of our toolset."
//!
//! So it lives here, next to the node, for exactly ADR 0022's reason: the
//! node service is the **machine's** service, hosted by Bench today and
//! by a daemon later, and time is a property of the machine in the same
//! way its NMOS identity is. When the daemon takes the node over it takes
//! this with it, and no tool changes a line.
//!
//! # What it owns
//!
//! One follower ([`lunalux_ptp::service::PtpService`]) and one shared
//! clock region ([`lunalux_ptp_clock::ClockWriter`]). Starting is
//! claiming the machine's clock; stopping unlinks it. Every tool on the
//! machine reads that region and runs no follower of its own (ADR 0030
//! §1, §7).
//!
//! # What it deliberately does not own
//!
//! The **page**. [`PtpStatus`] is produced here and rendered by PTP-04;
//! the cross-domain grandmaster scanner is PTP-05; Linux hardware
//! timestamping is PTP-06. This module's job is the subsystem and the
//! facts about it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use lunalux_ptp::scan::{self, ScanConfig, ScanReport};
use lunalux_ptp::service::{MasterDetails, PtpService, ServiceConfig};
use lunalux_ptp::servo::LockState;
use lunalux_ptp_clock::{ClockError, ClockWriter, Mechanism};

/// The settings a follower needs, and no more (ADR 0030 §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtpSettings {
    /// The top-level switch, parallel to NMOS.
    pub enabled: bool,
    /// The **PTP link** — which interface the follower listens and sends
    /// Delay_Req on.
    ///
    /// `None` means *the same interface as the media network*, which is
    /// the usual answer. Naming another one is the other normal case: the
    /// `nmos-control-network-may-be-separate` separation applies to PTP
    /// too, and a facility whose clock lives on its own VLAN is ordinary
    /// broadcast topology, not a fault.
    pub interface: Option<String>,
    /// The PTP domain. SMPTE ST 2059-2 gear ships on 127, but facilities
    /// vary — which is why it is settable and why PTP-05's scanner
    /// exists.
    pub domain: u8,
}

impl Default for PtpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interface: None,
            domain: lunalux_ptp::wire::SMPTE_DEFAULT_DOMAIN,
        }
    }
}

/// One point on the offset trend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrendPoint {
    /// How long ago this reading was taken, seconds.
    pub seconds_ago: f64,
    /// The offset from master then, signed nanoseconds.
    pub offset_ns: f64,
}

/// Everything this machine can say about its clock, for a person.
///
/// ADR 0030 §8 makes this a first-class deliverable: PTP is the most
/// opaque part of 2110, and making its state legible is product value.
/// PTP-04 renders it; this produces it.
#[derive(Debug, Clone, PartialEq)]
pub struct PtpStatus {
    /// Whether the operator has switched PTP on.
    pub enabled: bool,
    /// Whether a follower is actually running — `enabled` without
    /// `running` always carries a [`PtpStatus::note`] saying why.
    pub running: bool,
    /// The interface the follower is on, once it is on one.
    pub interface: Option<String>,
    /// The domain it is following.
    pub domain: u8,
    /// `software` or `hardware` timestamps — **displayed, not chosen**
    /// (ADR 0030 §4). macOS has no PHC, so it is always software there;
    /// on Linux it is whatever the NIC turned out to be able to do, and
    /// [`PtpStatus::timestamp_note`] says why when that is the worse of
    /// the two.
    pub mechanism: &'static str,
    /// Why the mechanism is worse than the platform could manage, when
    /// it is — the NIC and the missing capability, in a sentence.
    ///
    /// Separate from [`PtpStatus::note`] on purpose: that one is "PTP is
    /// not doing what you asked", and a software fallback *is* doing
    /// what you asked, less well than the machine next to it. An
    /// operator seeing "software" on a Linux box with a 10G NIC has
    /// exactly one question, and this is the answer to it.
    pub timestamp_note: Option<String>,
    /// What getting from the stamping clock to the host's raw clock
    /// costs, nanoseconds — `None` where they are the same clock, which
    /// is macOS.
    ///
    /// The region's error already has this added in, because a sender
    /// reading the region is on the far side of that bridge. Here it is
    /// kept apart so a page can show a hardware lock honestly: "31 ns
    /// from the master, plus 180 ns to get out of the NIC's clock" is
    /// two facts, and merging them would hide which one is worth
    /// improving.
    pub reconcile_ns: Option<u64>,
    /// `off`, `acquiring`, `stepping`, `settling`, `locked` or
    /// `holdover`, as a person reads them.
    pub state: &'static str,
    /// Whether a grandmaster is being heard right now.
    ///
    /// The page needs it to say anything true about *why* the clock is in
    /// the state it is in — see [`PtpSupervisor::status`].
    pub hears_master: bool,
    /// Worst |offset from master| over the service's window, nanoseconds
    /// — an error *bound*, and a max-hold.
    pub offset_ns: Option<u64>,
    /// The **latest** offset from master, signed nanoseconds: negative
    /// means this clock is behind. `None` until a tracking sample exists.
    ///
    /// This is the number ADR 0030 §8 means by "live offset from master
    /// and its trend over time" — [`PtpStatus::offset_ns`] beside it is
    /// the bound, and a trend of a max-hold cannot show a clock settling.
    pub offset_now_ns: Option<f64>,
    /// Frequency correction against the host's raw clock.
    pub freq_ppb: Option<f64>,
    /// Filtered mean path delay to the grandmaster.
    pub path_delay_ns: Option<f64>,
    /// The offset trend, oldest first — ADR 0030 §8's "its trend over
    /// time", kept by the service so it survives a page reload and is
    /// sampled at one uniform rate rather than at whatever cadence a
    /// browser tab happened to be polling at.
    pub trend: Vec<TrendPoint>,
    /// The grandmaster, in full (ADR 0030 §8).
    pub grandmaster: Option<MasterDetails>,
    /// Steps applied since the service started. The first is acquisition;
    /// any later one moved a running clock.
    pub steps: u32,
    /// Wake-ups in the last second on which the follower's thread found
    /// nothing to read (PTP-08). Near zero when healthy; over
    /// [`lunalux_ptp::service::EMPTY_WAKES_LIMIT_PER_S`] is a fault the
    /// page shows. `None` when no follower is running.
    pub empty_wakes_per_s: Option<u32>,
    /// How often the clock lost its lock in the last hour, and why it last
    /// did (PTP-09). `None` when no follower is running.
    pub lock_losses: Option<lunalux_ptp::service::LockLosses>,
    /// Where the shared clock region is, for a tool or a person to check.
    pub region: Option<PathBuf>,
    /// Why it is not doing what the settings ask, when it is not. Always
    /// a sentence for a person, never a code.
    pub note: Option<String>,
}

impl PtpStatus {
    /// The answer on a host that runs no PTP service at all.
    fn off(settings: &PtpSettings, note: Option<String>) -> PtpStatus {
        PtpStatus {
            enabled: settings.enabled,
            running: false,
            interface: settings.interface.clone(),
            domain: settings.domain,
            mechanism: Mechanism::Unknown.name(),
            timestamp_note: None,
            reconcile_ns: None,
            state: "off",
            hears_master: false,
            offset_ns: None,
            offset_now_ns: None,
            freq_ppb: None,
            path_delay_ns: None,
            trend: Vec::new(),
            grandmaster: None,
            steps: 0,
            empty_wakes_per_s: None,
            lock_losses: None,
            region: None,
            note,
        }
    }

    /// Whether a tool reading the shared region right now would find a
    /// clock it may declare as `ts-refclk:ptp`.
    pub fn is_locked(&self) -> bool {
        self.running && self.state == "locked"
    }
}

/// A follower and the region it publishes into, for as long as PTP is on.
struct Running {
    service: PtpService,
    interface: String,
    domain: u8,
    region: PathBuf,
}

#[derive(Default)]
struct Inner {
    settings: PtpSettings,
    running: Option<Running>,
    note: Option<String>,
}

/// This machine's PTP subsystem: one follower, switched on and off.
///
/// Created idle. **Nothing happens until [`PtpSupervisor::arm`] is
/// called**, and only a binary calls it — so building a service in a test
/// never opens a PTP socket, joins a multicast group or claims the
/// developer's clock, exactly as `App::spawn_status_poller` is separate
/// from `App::new` for the same reason.
pub struct PtpSupervisor {
    inner: Mutex<Inner>,
    armed: AtomicBool,
    /// Whether a cross-domain scan is running (ADR 0030 §9).
    ///
    /// One at a time, and refused rather than queued: a scan is a
    /// bounded listen with an operator waiting at the end of it, and two
    /// at once would be two sockets and two HTTP workers held for the
    /// same answer.
    scanning: AtomicBool,
}

impl std::fmt::Debug for PtpSupervisor {
    /// Hand-written because a running follower owns a thread and a
    /// mapping, neither of which is worth printing — what a debug line
    /// wants to say about this is whether it is on and what it is
    /// following, which is what it says.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.status();
        f.debug_struct("PtpSupervisor")
            .field("armed", &self.is_armed())
            .field("enabled", &status.enabled)
            .field("running", &status.running)
            .field("interface", &status.interface)
            .field("domain", &status.domain)
            .field("state", &status.state)
            .finish()
    }
}

impl Default for PtpSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl PtpSupervisor {
    /// An idle supervisor: no follower, no region, no thread.
    pub fn new() -> PtpSupervisor {
        PtpSupervisor {
            inner: Mutex::new(Inner::default()),
            armed: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
        }
    }

    /// Lets this supervisor actually start a follower.
    ///
    /// The binary calls it once at startup; a test never does. An unarmed
    /// supervisor still records settings and answers [`PtpSupervisor::
    /// status`] honestly — it just never touches a socket.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Whether this supervisor may start a follower.
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Brings the follower into line with `settings`.
    ///
    /// Idempotent: applying the same settings twice leaves one follower
    /// running and does not re-acquire the lock — a settings save that
    /// did not touch PTP must not cost a sender its clock for three
    /// seconds.
    ///
    /// `media_interface` is what `interface: None` means — the media
    /// network, which is the usual answer.
    pub fn apply(&self, settings: &PtpSettings, media_interface: Option<&str>) -> PtpStatus {
        let mut inner = self.lock();
        inner.settings = settings.clone();
        inner.note = None;

        if !settings.enabled {
            // Dropping the service stops the follower thread and unlinks
            // the region, which is the whole of "PTP is off" to every
            // reader on this machine.
            inner.running = None;
            return self.status_locked(&inner);
        }
        if !self.is_armed() {
            inner.running = None;
            inner.note = Some("PTP is enabled but this process does not run the service.".into());
            return self.status_locked(&inner);
        }

        let Some(interface) = settings
            .interface
            .clone()
            .or_else(|| media_interface.map(str::to_string))
            .filter(|name| !name.trim().is_empty())
        else {
            inner.running = None;
            inner.note = Some(
                "PTP is on but no interface is chosen — set a PTP interface, or a media \
                 interface for it to follow."
                    .into(),
            );
            return self.status_locked(&inner);
        };

        // Already following the right thing: leave it alone rather than
        // re-acquiring a lock a sender is reading through.
        if inner
            .running
            .as_ref()
            .is_some_and(|r| r.interface == interface && r.domain == settings.domain)
        {
            return self.status_locked(&inner);
        }

        // Stop the old one *first*: the region is claimed by an exclusive
        // lock, so a new follower cannot take it while the old holds it.
        inner.running = None;

        let writer = match ClockWriter::create(settings.domain) {
            Ok(writer) => writer,
            Err(e) => {
                inner.note = Some(match &e {
                    ClockError::AlreadyPublishing { .. } => e.to_string(),
                    _ => format!("PTP cannot publish this machine's clock — {e}"),
                });
                return self.status_locked(&inner);
            }
        };
        let region = writer.path().to_path_buf();

        let mut cfg = ServiceConfig::smpte(&interface);
        cfg.domain = settings.domain;
        match PtpService::start_publishing(cfg, Some(writer)) {
            Ok(service) => {
                inner.running = Some(Running {
                    service,
                    interface,
                    domain: settings.domain,
                    region,
                });
            }
            Err(e) => {
                // The writer went with the failed start, so the region is
                // already unlinked: no half-state for a reader to find.
                inner.note = Some(format!("PTP could not start on {interface} — {e}"));
            }
        }
        self.status_locked(&inner)
    }

    /// Listens for grandmasters across every domain and reports what it
    /// heard (ADR 0030 §9).
    ///
    /// **Blocking for the length of the scan**, and deliberately: an
    /// operator pressed a button and is waiting for the answer. Bounded
    /// by [`scan::MAX_SCAN_SECONDS`] so it cannot park an HTTP worker
    /// indefinitely.
    ///
    /// Works whether or not the follower is running, which is the point:
    /// "I do not know my domain" is the state *before* anybody turns PTP
    /// on, and a scanner that needed the clock already configured would
    /// be no use in it. The interface is the PTP link if one is set, the
    /// media network otherwise — the same resolution `apply` does.
    ///
    /// The settings lock is taken to read the interface and **released
    /// before listening**: holding it for five seconds would stall every
    /// status read on the page that started the scan.
    pub fn scan(&self, seconds: f64, media_interface: Option<&str>) -> Result<ScanReport, String> {
        let interface = {
            let inner = self.lock();
            inner
                .running
                .as_ref()
                .map(|running| running.interface.clone())
                .or_else(|| inner.settings.interface.clone())
                .or_else(|| media_interface.map(str::to_string))
                .filter(|name| !name.trim().is_empty())
        };
        let Some(interface) = interface else {
            return Err(
                "No network to listen on. Choose a PTP interface, or a media interface \
                 for it to follow."
                    .to_string(),
            );
        };
        if !self.is_armed() {
            return Err("This process does not run the PTP service.".to_string());
        }
        if self.scanning.swap(true, Ordering::Acquire) {
            return Err("A scan is already running on this machine.".to_string());
        }
        let mut cfg = ScanConfig::on(interface);
        cfg.seconds = seconds;
        let outcome = scan::scan(&cfg).map_err(|e| format!("Cannot listen for grandmasters — {e}"));
        self.scanning.store(false, Ordering::Release);
        outcome
    }

    /// Stops the follower and unlinks the region, leaving the settings
    /// alone — what a host does on the way out.
    pub fn stop(&self) {
        let mut inner = self.lock();
        inner.running = None;
    }

    /// Everything this machine can say about its clock.
    pub fn status(&self) -> PtpStatus {
        let inner = self.lock();
        self.status_locked(&inner)
    }

    /// The settings as they stand — what a page shows in its boxes.
    pub fn settings(&self) -> PtpSettings {
        self.lock().settings.clone()
    }

    fn status_locked(&self, inner: &Inner) -> PtpStatus {
        let Some(running) = inner.running.as_ref() else {
            return PtpStatus::off(&inner.settings, inner.note.clone());
        };
        let snapshot = running.service.snapshot();
        // **Holdover and settling are different things, and an earlier
        // version of this conflated them.** Holdover is the grandmaster
        // having gone quiet with this clock coasting on its last
        // estimate; settling is the servo tracking a master that is right
        // there and merely sitting outside the lock band. On macOS the
        // band was 50 µs (75 µs since PTP-07) and PTP-01 measured the
        // platform at ±50 µs, so a perfectly healthy clock crossed it all
        // day — and this used to report every one of those crossings as
        // "the master has gone quiet", which is a false sentence on the
        // one page whose whole job is making PTP legible (ADR 0030 §8).
        // PTP-04's page put the words on a screen and the words were
        // wrong.
        //
        // So `hears_master` decides holdover, and the servo decides the
        // rest. ADR 0030 §10's free-run — holdover whose bound has been
        // exceeded — is deliberately not reported here: what that bound
        // is remains ADR 0030's own open question, and inventing one in a
        // status mapping would be answering it by accident.
        let state = match (snapshot.state, snapshot.ever_locked, snapshot.hears_master) {
            (_, true, false) => "holdover",
            (LockState::Locked, _, _) => "locked",
            (LockState::Stepping, _, _) => "stepping",
            (LockState::Settling, _, _) => "settling",
            (LockState::Unlocked, _, _) => "acquiring",
        };
        PtpStatus {
            enabled: inner.settings.enabled,
            running: true,
            interface: Some(running.interface.clone()),
            // What the follower **got**, asked of the follower rather
            // than assumed from the platform: a Linux NIC with no PHC is
            // a software follower on a machine that can do hardware, and
            // a page that printed the platform's usual answer would be
            // telling an operator a precision they do not have.
            domain: running.domain,
            mechanism: running.service.mechanism().name(),
            timestamp_note: running.service.timestamp_note().map(str::to_string),
            reconcile_ns: (snapshot.reconcile_error_ns > 0).then_some(snapshot.reconcile_error_ns),
            state,
            hears_master: snapshot.hears_master,
            // **Not gated on `ever_locked`, and that is a change.**
            //
            // PTP-02's bug was reporting the *size of an acquisition step*
            // as a tracking error — on this bench 2.9e15 ns — and the fix
            // for it belongs where it already is: the follower's loop
            // excludes a stepped sample from the error window, from the
            // live reading and from the trend. Gating these a second time
            // here only hid real measurements during acquisition, and
            // PTP-04's page showed how wrong that looks — three tiles
            // reading "not yet" beside a chart plotting a hundred
            // microseconds of real offset. A clock converging is the most
            // interesting thing it ever does, and a page that blanks its
            // numbers until it has finished shows the operator nothing at
            // the one moment they are watching.
            offset_ns: Some(snapshot.error_ns),
            offset_now_ns: snapshot.offset_now_ns,
            freq_ppb: Some(snapshot.freq_ppb),
            path_delay_ns: snapshot.path_delay_ns,
            trend: trend_of(&running.service),
            grandmaster: running.service.master_details(),
            steps: snapshot.steps,
            empty_wakes_per_s: Some(running.service.empty_wakes().per_second),
            lock_losses: Some(running.service.lock_losses()),
            region: Some(running.region.clone()),
            note: inner.note.clone(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock here means a panic while a follower was being
        // started or stopped. The state behind it is a `PtpSettings` and
        // an `Option<Running>`, both of which are meaningful whatever
        // happened — refusing to report the machine's clock because of an
        // unrelated panic elsewhere would be worse than reporting it.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The service's offset history in this module's own shape.
///
/// The ages come from `lunalux-ptp`, which is the crate that knows which
/// clock the samples are stamped on; this only names the fields.
fn trend_of(service: &PtpService) -> Vec<TrendPoint> {
    service
        .offset_history()
        .into_iter()
        .map(|(seconds_ago, offset_ns)| TrendPoint {
            seconds_ago,
            offset_ns,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unarmed supervisor is inert. This is the guarantee that
    /// `cargo test` never opens a PTP socket on a developer's machine,
    /// however a test's settings happen to be spelled.
    #[test]
    fn an_unarmed_supervisor_never_starts_a_follower() {
        let supervisor = PtpSupervisor::new();
        let status = supervisor.apply(
            &PtpSettings {
                enabled: true,
                interface: Some("en5".into()),
                domain: 127,
            },
            None,
        );
        assert!(status.enabled);
        assert!(!status.running);
        assert!(status.region.is_none());
        assert!(status.note.is_some(), "an idle service must say why");
        assert_eq!(status.state, "off");
    }

    /// Enabled with nowhere to listen is a sentence, not a silence.
    #[test]
    fn enabled_with_no_interface_says_so() {
        let supervisor = PtpSupervisor::new();
        supervisor.arm();
        let status = supervisor.apply(
            &PtpSettings {
                enabled: true,
                interface: None,
                domain: 127,
            },
            None,
        );
        assert!(!status.running);
        let note = status.note.expect("a reason");
        assert!(note.contains("interface"), "{note}");
    }

    /// Off is off: no region, no follower, and the settings still read
    /// back for a page to show.
    #[test]
    fn disabled_leaves_no_region_behind() {
        let supervisor = PtpSupervisor::new();
        supervisor.arm();
        let settings = PtpSettings {
            enabled: false,
            interface: Some("en5".into()),
            domain: 42,
        };
        let status = supervisor.apply(&settings, Some("en0"));
        assert!(!status.running);
        assert!(status.region.is_none());
        assert_eq!(status.domain, 42);
        assert_eq!(status.state, "off");
        assert_eq!(supervisor.settings(), settings);
    }

    /// The blank interface an empty settings box produces is "not set",
    /// never an interface called "".
    #[test]
    fn a_blank_interface_is_not_an_interface() {
        let supervisor = PtpSupervisor::new();
        supervisor.arm();
        let status = supervisor.apply(
            &PtpSettings {
                enabled: true,
                interface: Some("   ".into()),
                domain: 127,
            },
            Some(""),
        );
        assert!(!status.running);
        assert!(status.note.is_some());
    }

    /// **Settling is not holdover.** The mapping that got this wrong
    /// reported "the master has gone quiet" every time a healthy macOS
    /// clock wandered past its own 50 µs lock band (PTP-04's band; PTP-07
    /// widened it), which on a platform measured at ±50 µs was constantly.
    ///
    /// Driven through the same `match` the status uses, because that
    /// expression is the whole of the bug and the whole of the fix.
    #[test]
    fn a_clock_outside_its_lock_band_is_settling_and_not_holdover() {
        // (servo state, ever locked, hears a master) -> the word
        let word = |state: LockState, ever_locked: bool, hears_master: bool| match (
            state,
            ever_locked,
            hears_master,
        ) {
            (_, true, false) => "holdover",
            (LockState::Locked, _, _) => "locked",
            (LockState::Stepping, _, _) => "stepping",
            (LockState::Settling, _, _) => "settling",
            (LockState::Unlocked, _, _) => "acquiring",
        };

        // The case that was wrong: tracking a master that is right there,
        // just outside the band.
        assert_eq!(word(LockState::Settling, true, true), "settling");
        // The case holdover is actually for: the master has gone.
        assert_eq!(word(LockState::Settling, true, false), "holdover");
        assert_eq!(word(LockState::Locked, true, false), "holdover");
        // Locked is locked while the master is there.
        assert_eq!(word(LockState::Locked, true, true), "locked");
        // Never locked is never holdover — there is nothing to coast on.
        assert_eq!(word(LockState::Unlocked, false, false), "acquiring");
        assert_eq!(word(LockState::Unlocked, false, true), "acquiring");
        assert_eq!(word(LockState::Stepping, false, true), "stepping");
    }

    /// The default is off on 127 — a machine nobody has configured
    /// presents no PTP port to anybody's network.
    #[test]
    fn the_default_is_off_on_the_smpte_domain() {
        let settings = PtpSettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.domain, 127);
        assert_eq!(settings.interface, None);
    }
}
