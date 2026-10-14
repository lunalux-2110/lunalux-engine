//! TOOL-09: what happened on this machine, in words, with why.
//!
//! The owner, on a wall tile flashing black: "we cant lie to the user. if
//! we're dropping frames we need to drop frames … if we could log that
//! somewhere in Settings → System (events dropouts, machine was busy,
//! multiple things going to the same group etc.) maybe thats a more
//! helpful way to handle errors."
//!
//! Once a second Bench takes a [`Look`] at this machine — its node's
//! receivers and senders, each receiver's report (which carries what its
//! screen did, `lunalux-view`'s picture ledger), PTP, the CPU — and a
//! [`Watcher`] compares it with the last one. What changed comes back as
//! [`Noted`] lines, which the caller records with
//! [`lunalux_log::happened`]: kept always, in the run log when it is on,
//! and served at `/api/v1/events` for System → Events.
//!
//! The watcher is pure — no clock, no node, no network — so every rule
//! here is a test, not a bench run.
//!
//! # A dropout's cause
//!
//! The engine says a cause only when it saw one, and says "not known"
//! otherwise ([`Noted::cause`] `None`). What it can see, in the order it
//! believes it:
//!
//! 1. two senders on the stream's group (N-31's own detection);
//! 2. the stream's sender, on this machine, stopping;
//! 3. a re-route or a new description, on this receiver;
//! 4. a PTP step on this machine;
//! 5. frames arriving and not drawn in time — the screen fell behind, so
//!    this machine was busy (and how busy, when it was);
//! 6. packets lost on the way;
//! 7. this machine's CPU at [`BUSY`] or more;
//! 8. no frames arriving at all — the sender paused, or the network did
//!    not carry them. True, and as far as one end can see.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use lunalux_node_service::{Picture, ReceiverReport};

/// How often Bench looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How far back something may be and still explain a dropout.
pub const CAUSE_WINDOW: Duration = Duration::from_secs(3);

/// A picture black this long, and still black, is said before it comes
/// back — a stream that stopped for good must not wait for its return to
/// appear. Shorter ones are said once, when they end, with their length.
pub const SAY_ONGOING_AFTER: Duration = Duration::from_secs(2);

/// The CPU share at which this machine is busy — Utilization's own
/// `HOT` line, so the two pages agree.
pub const BUSY: f64 = crate::utilization::HOT;

/// Busy for this long is an event of its own, once per spell.
pub const BUSY_FOR: Duration = Duration::from_secs(3);

/// One receiver on this machine's node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    pub key: String,
    pub label: String,
    pub receiving: bool,
    /// The IS-04 id of the sender it is patched to.
    pub sender: Option<String>,
    /// That sender's name, when the network says it — else its group.
    pub sender_name: Option<String>,
    /// A fingerprint of the description it was handed, to see it change.
    pub description: Option<u64>,
}

/// One sender a controller can start, on this machine's node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub key: String,
    /// Its IS-04 id, to know which receivers it feeds.
    pub id: Option<String>,
    pub label: String,
    pub transmitting: bool,
    /// `group:port`.
    pub destination: Option<String>,
}

/// PTP on this machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Ptp {
    pub state: String,
    /// Steps since the service started; the first is acquisition.
    pub steps: u32,
    pub offset_now_ns: Option<f64>,
    /// Why the clock last lost its lock, in the follower's words, while
    /// that loss is [`CAUSE_WINDOW`] old or younger (PTP-09).
    pub loss_why: Option<String>,
}

/// Everything one look sees.
#[derive(Debug, Clone)]
pub struct Look {
    pub now: Instant,
    pub receivers: Vec<Receiver>,
    /// Each receiver's report, by its node key.
    pub reports: Vec<(String, ReceiverReport)>,
    pub senders: Vec<Sender>,
    pub ptp: Option<Ptp>,
    /// This machine's CPU, 0–1, over the last second.
    pub cpu: Option<f64>,
    /// The busiest process and its share of one core, in percent.
    pub busiest: Option<(String, f64)>,
}

/// One thing to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Noted {
    pub what: &'static str,
    pub stream: String,
    pub cause: Option<String>,
    pub detail: String,
}

/// What a look leaves behind for the next one to explain a dropout with.
#[derive(Debug, Clone)]
enum Recent {
    /// A receiver re-routed or newly routed, by key.
    Routed(String),
    /// A receiver handed a new description, by key.
    Described(String),
    /// A sender on this machine stopped: its id and its name.
    SenderStopped(Option<String>, String),
    PtpStep,
}

/// A receiver's picture as last seen.
#[derive(Debug, Clone, Default)]
struct Seen {
    picture: Picture,
    packets_lost: u64,
    /// Frames a second over its last clean second, for "about N frames".
    fps: Option<f64>,
    /// The cause said on a "No picture" still waiting for its return.
    open: Option<Option<String>>,
    /// When it was last looked at, and how long it had been listening.
    at: Option<Instant>,
    listening: Option<Duration>,
    /// When its picture went black in a session that has since been
    /// replaced — a new description, a re-route — and has not shown again.
    carried: Option<Instant>,
}

/// Compares each [`Look`] with the last.
#[derive(Debug, Default)]
pub struct Watcher {
    looked: bool,
    receivers: HashMap<String, Receiver>,
    senders: HashMap<String, Sender>,
    pictures: HashMap<String, Seen>,
    two_senders: HashMap<String, (Ipv4Addr, Ipv4Addr)>,
    ptp: Option<Ptp>,
    recent: VecDeque<(Instant, Recent)>,
    cpu: VecDeque<(Instant, f64)>,
    busy_since: Option<Instant>,
    busy_said: bool,
}

impl Watcher {
    /// What changed since the last look. The first look only learns what
    /// is there: a route that already stood when Bench started is not news.
    pub fn look(&mut self, look: Look) -> Vec<Noted> {
        let now = look.now;
        let mut noted = Vec::new();
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CAUSE_WINDOW)
        {
            self.recent.pop_front();
        }
        while self
            .cpu
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CAUSE_WINDOW)
        {
            self.cpu.pop_front();
        }
        if let Some(cpu) = look.cpu {
            self.cpu.push_back((now, cpu));
        }
        let first = !self.looked;
        self.looked = true;

        self.look_at_senders(&look, first, &mut noted);
        self.look_at_receivers(&look, first, &mut noted);
        self.look_at_ptp(&look, first, &mut noted);
        self.look_at_pictures(&look, &mut noted);
        self.look_at_cpu(&look, &mut noted);
        noted
    }

    fn look_at_senders(&mut self, look: &Look, first: bool, noted: &mut Vec<Noted>) {
        let mut now: HashMap<String, Sender> = HashMap::new();
        for sender in &look.senders {
            let was = self.senders.get(&sender.key);
            let was_on = was.is_some_and(|w| w.transmitting);
            if !first && sender.transmitting != was_on {
                noted.push(sender_noted(sender, sender.transmitting));
                if !sender.transmitting {
                    self.remember(
                        look.now,
                        Recent::SenderStopped(sender.id.clone(), sender.label.clone()),
                    );
                }
            }
            now.insert(sender.key.clone(), sender.clone());
        }
        for (key, gone) in &self.senders {
            if !now.contains_key(key) && gone.transmitting && !first {
                noted.push(sender_noted(gone, false));
                self.recent.push_back((
                    look.now,
                    Recent::SenderStopped(gone.id.clone(), gone.label.clone()),
                ));
            }
        }
        self.senders = now;
    }

    fn look_at_receivers(&mut self, look: &Look, first: bool, noted: &mut Vec<Noted>) {
        let mut now: HashMap<String, Receiver> = HashMap::new();
        for receiver in &look.receivers {
            let was = self.receivers.get(&receiver.key);
            if !first {
                if let Some(change) = route_change(was, receiver) {
                    let recent = if change.what == "Description changed" {
                        Recent::Described(receiver.key.clone())
                    } else {
                        Recent::Routed(receiver.key.clone())
                    };
                    self.remember(look.now, recent);
                    noted.push(change);
                }
            }
            now.insert(receiver.key.clone(), receiver.clone());
        }
        if !first {
            for (key, gone) in &self.receivers {
                if !now.contains_key(key) && gone.receiving {
                    noted.push(Noted {
                        what: "Route broken",
                        stream: gone.label.clone(),
                        cause: None,
                        detail: format!(
                            "{} closed while receiving {}.",
                            gone.label,
                            sender_words(gone)
                        ),
                    });
                }
            }
        }
        self.receivers = now;
    }

    fn look_at_ptp(&mut self, look: &Look, first: bool, noted: &mut Vec<Noted>) {
        let Some(ptp) = &look.ptp else {
            return;
        };
        if let (Some(was), false) = (self.ptp.clone(), first) {
            if ptp.steps > was.steps && was.steps >= 1 {
                let by = was
                    .offset_now_ns
                    .map(|ns| format!(" It was {} off.", offset_words(ns)))
                    .unwrap_or_default();
                noted.push(Noted {
                    what: "PTP step",
                    stream: String::new(),
                    cause: None,
                    detail: format!("PTP stepped this machine's clock.{by}"),
                });
                self.remember(look.now, Recent::PtpStep);
            }
            let locked = |state: &str| state == "locked";
            if locked(&was.state) && !locked(&ptp.state) {
                // The follower names its own losses (PTP-09); a
                // grandmaster gone quiet is the one it cannot, because no
                // sample arrives to judge.
                let cause = if ptp.state == "holdover" {
                    Some("The grandmaster went quiet: no Announce for 5 s.".to_string())
                } else {
                    ptp.loss_why.clone()
                };
                noted.push(Noted {
                    what: "PTP lost lock",
                    stream: String::new(),
                    cause,
                    detail: format!("PTP went from locked to {}.", ptp.state),
                });
            } else if !locked(&was.state) && locked(&ptp.state) {
                noted.push(Noted {
                    what: "PTP locked",
                    stream: String::new(),
                    cause: None,
                    detail: "This machine's clock is locked to its grandmaster.".to_string(),
                });
            }
        }
        self.ptp = Some(ptp.clone());
    }

    fn look_at_pictures(&mut self, look: &Look, noted: &mut Vec<Noted>) {
        let mut kept: HashMap<String, Seen> = HashMap::new();
        for (key, report) in &look.reports {
            let label = self
                .receivers
                .get(key)
                .map_or_else(|| key.clone(), |r| r.label.clone());

            // N-31's two senders, said when it starts.
            match report.two_senders {
                Some(pair) if self.two_senders.get(key) != Some(&pair) => {
                    noted.push(Noted {
                        what: "Two senders on one group",
                        stream: label.clone(),
                        cause: None,
                        detail: format!(
                            "{} and {} both send to the group {label} receives. \
                             Their packets mix into one stream.",
                            pair.0, pair.1
                        ),
                    });
                    self.two_senders.insert(key.clone(), pair);
                }
                Some(_) => {}
                None => {
                    self.two_senders.remove(key);
                }
            }

            let Some(picture) = report.picture else {
                continue;
            };
            let Some(mut seen) = self.pictures.remove(key) else {
                // First heard of: what it did before now is not news.
                kept.insert(
                    key.clone(),
                    Seen {
                        picture,
                        packets_lost: report.packets_lost,
                        fps: clean_fps(report, &picture),
                        at: Some(look.now),
                        listening: report.listening,
                        ..Seen::default()
                    },
                );
                continue;
            };
            let rejoined = matches!(
                (report.listening, seen.listening),
                (Some(now), Some(was)) if now < was
            );
            if rejoined
                || picture.dropouts < seen.picture.dropouts
                || report.packets_lost < seen.packets_lost
            {
                // A new session under the same receiver: a new description
                // or a re-route. Counting starts again; a picture that was
                // black in the old one is still black until the new one
                // shows, and that is one dropout, not none.
                let black_since = seen
                    .picture
                    .black_now
                    .zip(seen.at)
                    .and_then(|(black, at)| at.checked_sub(black));
                seen = Seen {
                    fps: seen.fps,
                    open: seen.open,
                    carried: seen.carried.or(black_since),
                    ..Seen::default()
                };
            }
            let ended = |p: &Picture| p.dropouts - u64::from(p.black_now.is_some());
            let new_ended = ended(&picture).saturating_sub(ended(&seen.picture));
            let black_ms = picture.black_ms.saturating_sub(seen.picture.black_ms);
            let not_drawn = picture.not_drawn.saturating_sub(seen.picture.not_drawn);
            let lost = report.packets_lost.saturating_sub(seen.packets_lost);
            let frames = |ms: u64| {
                seen.fps
                    .map(|fps| (ms as f64 * fps / 1000.0).round() as u64)
                    .filter(|n| *n > 0)
                    .map(|n| format!(" (about {n} frame{})", if n == 1 { "" } else { "s" }))
                    .unwrap_or_default()
            };
            if let Some(began) = seen.carried {
                // Back when the new session shows a picture: from the old
                // one going black to the new one joining, near enough — its
                // first frame follows its join by a frame or two.
                let showing = picture.black_now.is_none()
                    && report
                        .last_frame_age
                        .is_some_and(|age| age < Duration::from_millis(500));
                if showing {
                    let back = report
                        .listening
                        .and_then(|l| look.now.checked_sub(l))
                        .unwrap_or(look.now)
                        .max(began);
                    let ms = millis(back.saturating_duration_since(began));
                    let detail = format!("Black for about {}{}.", seconds(ms), frames(ms));
                    let (what, cause) = match seen.open.take() {
                        Some(cause) => ("Picture back", cause),
                        None => ("Dropout", self.cause(key, report, not_drawn, lost)),
                    };
                    noted.push(Noted {
                        what,
                        stream: label.clone(),
                        cause,
                        detail,
                    });
                    seen.carried = None;
                } else if seen.open.is_none()
                    && look.now.saturating_duration_since(began) >= SAY_ONGOING_AFTER
                {
                    let cause = self.cause(key, report, not_drawn, lost);
                    noted.push(Noted {
                        what: "No picture",
                        stream: label.clone(),
                        cause: cause.clone(),
                        detail: format!(
                            "Black for {} so far.",
                            seconds(millis(look.now.saturating_duration_since(began)))
                        ),
                    });
                    seen.open = Some(cause);
                }
            }
            if new_ended > 0 {
                match seen.open.take() {
                    Some(cause) => noted.push(Noted {
                        what: "Picture back",
                        stream: label.clone(),
                        cause,
                        detail: format!("Black for {}{}.", seconds(black_ms), frames(black_ms)),
                    }),
                    None => {
                        let detail = if new_ended == 1 {
                            format!("Black for {}{}.", seconds(black_ms), frames(black_ms))
                        } else {
                            format!(
                                "Black {new_ended} times, {} in all{}.",
                                seconds(black_ms),
                                frames(black_ms)
                            )
                        };
                        noted.push(Noted {
                            what: "Dropout",
                            stream: label.clone(),
                            cause: self.cause(key, report, not_drawn, lost),
                            detail,
                        });
                    }
                }
            }
            if let Some(black) = picture.black_now {
                if black >= SAY_ONGOING_AFTER && seen.open.is_none() {
                    let cause = self.cause(key, report, not_drawn, lost);
                    noted.push(Noted {
                        what: "No picture",
                        stream: label.clone(),
                        cause: cause.clone(),
                        detail: format!("Black for {} so far.", seconds(millis(black))),
                    });
                    seen.open = Some(cause);
                }
            }
            if let Some(fps) = clean_fps(report, &picture).filter(|_| new_ended == 0) {
                seen.fps = Some(fps);
            }
            seen.picture = picture;
            seen.packets_lost = report.packets_lost;
            seen.at = Some(look.now);
            seen.listening = report.listening;
            kept.insert(key.clone(), seen);
        }
        self.pictures = kept;
        let reported: Vec<&String> = look.reports.iter().map(|(k, _)| k).collect();
        self.two_senders.retain(|key, _| reported.contains(&key));
    }

    fn look_at_cpu(&mut self, look: &Look, noted: &mut Vec<Noted>) {
        let Some(cpu) = look.cpu else {
            return;
        };
        if cpu < BUSY {
            self.busy_since = None;
            self.busy_said = false;
            return;
        }
        let since = *self.busy_since.get_or_insert(look.now);
        if !self.busy_said && look.now.saturating_duration_since(since) >= BUSY_FOR {
            self.busy_said = true;
            let busiest = look
                .busiest
                .as_ref()
                .map(|(name, percent)| format!(" The busiest is {name}, at {percent:.0} %."))
                .unwrap_or_default();
            noted.push(Noted {
                what: "Machine busy",
                stream: String::new(),
                cause: None,
                detail: format!(
                    "CPU at {:.0} % for {}.{busiest}",
                    cpu * 100.0,
                    seconds(millis(look.now.saturating_duration_since(since)))
                ),
            });
        }
    }

    /// Why receiver `key` lost its picture, when this machine can tell.
    fn cause(
        &self,
        key: &str,
        report: &ReceiverReport,
        not_drawn: u64,
        lost: u64,
    ) -> Option<String> {
        if let Some((first, other)) = report.two_senders {
            return Some(format!("Two senders on its group: {first} and {other}."));
        }
        let receiver = self.receivers.get(key);
        // Its sender stopping comes first: restarting it hands its
        // receivers a new description, which is the consequence.
        for (_, recent) in self.recent.iter().rev() {
            if let Recent::SenderStopped(id, label) = recent {
                if id.is_some() && receiver.is_some_and(|r| &r.sender == id) {
                    return Some(format!("Its sender, {label}, stopped on this machine."));
                }
            }
        }
        for (_, recent) in self.recent.iter().rev() {
            match recent {
                Recent::Routed(k) if k == key => return Some("It was re-routed.".to_string()),
                Recent::Described(k) if k == key => {
                    return Some("Its sender changed its description.".to_string())
                }
                _ => {}
            }
        }
        if self
            .recent
            .iter()
            .any(|(_, r)| matches!(r, Recent::PtpStep))
        {
            return Some("PTP stepped this machine's clock.".to_string());
        }
        let busiest = self
            .cpu
            .iter()
            .map(|(_, c)| *c)
            .fold(None, |most: Option<f64>, c| {
                Some(most.map_or(c, |m| m.max(c)))
            });
        let busy = busiest.filter(|c| *c >= BUSY);
        if not_drawn > 0 {
            return Some(match busy {
                Some(cpu) => format!(
                    "This machine was busy (CPU at {:.0} %): frames arrived and were not drawn in time.",
                    cpu * 100.0
                ),
                None => "Frames arrived and were not drawn in time.".to_string(),
            });
        }
        if lost > 0 {
            return Some(format!(
                "{lost} packet{} lost on the way.",
                if lost == 1 { "" } else { "s" }
            ));
        }
        if let Some(cpu) = busy {
            return Some(format!(
                "This machine was busy (CPU at {:.0} %).",
                cpu * 100.0
            ));
        }
        Some("No frames arrived: its sender paused, or the network did not carry them.".to_string())
    }

    fn remember(&mut self, at: Instant, recent: Recent) {
        self.recent.push_back((at, recent));
    }
}

fn sender_noted(sender: &Sender, on: bool) -> Noted {
    let to = sender
        .destination
        .as_deref()
        .map(|d| format!(" to {d}"))
        .unwrap_or_default();
    Noted {
        what: if on {
            "Sender started"
        } else {
            "Sender stopped"
        },
        stream: sender.label.clone(),
        cause: None,
        detail: if on {
            format!("Sending{to}.")
        } else {
            format!("Stopped sending{to}.")
        },
    }
}

/// A receiver's route, from `was` to `now`, when it changed.
fn route_change(was: Option<&Receiver>, now: &Receiver) -> Option<Noted> {
    let was_on = was.is_some_and(|w| w.receiving);
    let (what, detail) = match (was_on, now.receiving) {
        (false, false) => return None,
        (false, true) => (
            "Route made",
            format!("Now receiving {}.", sender_words(now)),
        ),
        (true, false) => (
            "Route broken",
            format!("No longer receiving {}.", sender_words(was?)),
        ),
        (true, true) => {
            let was = was?;
            if was.sender != now.sender {
                (
                    "Re-routed",
                    format!("From {} to {}.", sender_words(was), sender_words(now)),
                )
            } else if was.description != now.description {
                (
                    "Description changed",
                    format!(
                        "New description from {}; this receiver took it.",
                        sender_words(now)
                    ),
                )
            } else {
                return None;
            }
        }
    };
    Some(Noted {
        what,
        stream: now.label.clone(),
        cause: None,
        detail,
    })
}

fn sender_words(receiver: &Receiver) -> String {
    receiver
        .sender_name
        .clone()
        .unwrap_or_else(|| "a stream".to_string())
}

/// Frames a second over a second with no dropout in it, when there was one.
fn clean_fps(report: &ReceiverReport, picture: &Picture) -> Option<f64> {
    (picture.black_now.is_none() && report.frames_per_s >= 1.0).then_some(report.frames_per_s)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `0.42 s`, `1.0 s`, `12 s`.
fn seconds(ms: u64) -> String {
    let s = ms as f64 / 1000.0;
    if s >= 10.0 {
        format!("{s:.0} s")
    } else if s >= 1.0 {
        format!("{s:.1} s")
    } else {
        format!("{s:.2} s")
    }
}

/// `12 µs`, `3.4 ms`.
fn offset_words(ns: f64) -> String {
    let a = ns.abs();
    if a >= 1e6 {
        format!("{:.1} ms", a / 1e6)
    } else {
        format!("{:.0} µs", a / 1e3)
    }
}

/// A description's fingerprint: equal texts, equal numbers.
pub fn fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP: &str = "239.21.10.2:5004";

    fn tile(receiving: bool, sender: Option<&str>) -> Receiver {
        Receiver {
            key: "wall:1".into(),
            label: "prawnstar · Wall 1 · SDI 1".into(),
            receiving,
            sender: sender.map(str::to_string),
            sender_name: sender.map(|s| format!("the-brain · {s}")),
            description: sender.map(fingerprint),
        }
    }

    fn report(picture: Picture, fps: f64, lost: u64) -> ReceiverReport {
        ReceiverReport {
            listening: Some(Duration::from_secs(30)),
            bytes_per_s: 300e6,
            frames_per_s: fps,
            packets_lost: lost,
            frames_damaged: 0,
            last_frame_age: Some(Duration::from_millis(16)),
            raster_mismatch: None,
            nothing_arrived: false,
            two_senders: None,
            picture: Some(picture),
        }
    }

    fn picture(dropouts: u64, black_ms: u64, black_now_ms: Option<u64>) -> Picture {
        Picture {
            dropouts,
            not_drawn: 0,
            black_ms,
            black_now: black_now_ms.map(Duration::from_millis),
        }
    }

    struct Bench {
        watcher: Watcher,
        t0: Instant,
        second: u64,
    }

    impl Bench {
        fn new() -> Bench {
            Bench {
                watcher: Watcher::default(),
                t0: Instant::now(),
                second: 0,
            }
        }

        fn look(&mut self, receivers: Vec<Receiver>, reports: Vec<ReceiverReport>) -> Vec<Noted> {
            self.look_with(receivers, reports, vec![], Some(0.3))
        }

        fn look_with(
            &mut self,
            receivers: Vec<Receiver>,
            reports: Vec<ReceiverReport>,
            senders: Vec<Sender>,
            cpu: Option<f64>,
        ) -> Vec<Noted> {
            self.second += 1;
            self.watcher.look(Look {
                now: self.t0 + Duration::from_secs(self.second),
                reports: reports
                    .into_iter()
                    .map(|r| ("wall:1".to_string(), r))
                    .collect(),
                receivers,
                senders,
                ptp: None,
                cpu,
                busiest: Some(("lunalux-multiview".into(), 180.0)),
            })
        }
    }

    /// The acceptance's case: a source stopped for a second. One line,
    /// when it ends, with how long, about how many frames, and the cause
    /// the receiver can see — nothing arrived.
    #[test]
    fn a_source_stopped_for_a_second_is_one_dropout_with_its_length_and_cause() {
        let mut bench = Bench::new();
        let on = || vec![tile(true, Some("Pattern 1"))];
        assert!(bench
            .look(on(), vec![report(picture(0, 0, None), 60.0, 0)])
            .is_empty());
        assert!(bench
            .look(on(), vec![report(picture(0, 0, None), 60.0, 0)])
            .is_empty());
        let during = bench.look(on(), vec![report(picture(1, 0, Some(600)), 30.0, 0)]);
        assert!(
            during.is_empty(),
            "under two seconds is said when it ends: {during:?}"
        );
        let after = bench.look(on(), vec![report(picture(1, 1_000, None), 30.0, 0)]);
        assert_eq!(
            after,
            vec![Noted {
                what: "Dropout",
                stream: "prawnstar · Wall 1 · SDI 1".into(),
                cause: Some(
                    "No frames arrived: its sender paused, or the network did not carry them."
                        .into()
                ),
                detail: "Black for 1.0 s (about 60 frames).".into(),
            }]
        );
        assert!(bench
            .look(on(), vec![report(picture(1, 1_000, None), 60.0, 0)])
            .is_empty());
    }

    /// TOOL-09's bench run: a pattern row stopped for a second and started
    /// again hands its tile a new description first, so the tile's session
    /// is replaced while its picture is black. Still one dropout, about as
    /// long as it was, and its cause is the sender stopping.
    #[test]
    fn a_dropout_across_a_new_session_is_still_one_dropout() {
        let mut bench = Bench::new();
        let on = || vec![tile(true, Some("Pattern 1"))];
        let sender = |transmitting| Sender {
            key: "pattern:1".into(),
            id: Some("Pattern 1".into()),
            label: "the-brain · Pattern 1".into(),
            transmitting,
            destination: Some(GROUP.into()),
        };
        let at = |r: ReceiverReport, listening: u64| ReceiverReport {
            listening: Some(Duration::from_millis(listening)),
            ..r
        };
        bench.look_with(
            on(),
            vec![at(report(picture(0, 0, None), 30.0, 0), 30_000)],
            vec![sender(true)],
            None,
        );
        let black = at(report(picture(1, 0, Some(400)), 20.0, 0), 31_000);
        bench.look_with(on(), vec![black], vec![sender(false)], None);
        let mut described = tile(true, Some("Pattern 1"));
        described.description = Some(fingerprint("restarted"));
        let fresh = at(report(picture(0, 0, None), 30.0, 0), 300);
        let back = bench.look_with(
            vec![described.clone()],
            vec![fresh],
            vec![sender(true)],
            None,
        );
        let whats: Vec<_> = back.iter().map(|n| n.what).collect();
        assert_eq!(
            whats,
            vec!["Sender started", "Description changed", "Dropout"]
        );
        assert_eq!(back[2].detail, "Black for about 1.1 s (about 33 frames).");
        assert_eq!(
            back[2].cause.as_deref(),
            Some("Its sender, the-brain · Pattern 1, stopped on this machine.")
        );
        let after = at(report(picture(0, 0, None), 30.0, 0), 1_300);
        assert!(bench
            .look_with(vec![described], vec![after], vec![sender(true)], None)
            .is_empty());
    }

    /// A stream gone for good is said at two seconds, not at its return,
    /// and its return says how long it was out.
    #[test]
    fn a_long_outage_is_said_while_it_lasts_and_again_when_it_ends() {
        let mut bench = Bench::new();
        let on = || vec![tile(true, Some("Pattern 1"))];
        bench.look(on(), vec![report(picture(0, 0, None), 50.0, 0)]);
        bench.look(on(), vec![report(picture(1, 0, Some(900)), 0.0, 0)]);
        let said = bench.look(on(), vec![report(picture(1, 0, Some(2_100)), 0.0, 0)]);
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].what, "No picture");
        assert_eq!(said[0].detail, "Black for 2.1 s so far.");
        assert!(bench
            .look(on(), vec![report(picture(1, 0, Some(3_100)), 0.0, 0)])
            .is_empty());
        let back = bench.look(on(), vec![report(picture(1, 12_000, None), 10.0, 0)]);
        assert_eq!(back[0].what, "Picture back");
        assert_eq!(back[0].detail, "Black for 12 s (about 600 frames).");
        assert_eq!(
            back[0].cause, said[0].cause,
            "the return keeps the cause it was said with"
        );
    }

    /// Frames arriving and not drawn is the machine, with its CPU; packets
    /// lost is the network; two senders is N-31's own finding, said as an
    /// event of its own too.
    #[test]
    fn the_cause_is_what_this_machine_saw() {
        let mut bench = Bench::new();
        let on = || vec![tile(true, Some("Pattern 1"))];
        bench.look(on(), vec![report(picture(0, 0, None), 60.0, 0)]);
        let busy = Picture {
            not_drawn: 1,
            ..picture(1, 120, None)
        };
        let noted = bench.look_with(on(), vec![report(busy, 59.0, 0)], vec![], Some(0.97));
        assert_eq!(
            noted[0].cause.as_deref(),
            Some("This machine was busy (CPU at 97 %): frames arrived and were not drawn in time.")
        );
        assert_eq!(noted[0].detail, "Black for 0.12 s (about 7 frames).");

        let noted = bench.look(on(), vec![report(picture(2, 320, None), 58.0, 40)]);
        assert_eq!(
            noted[0].cause.as_deref(),
            Some("40 packets lost on the way.")
        );

        let mut two = report(picture(3, 420, None), 55.0, 40);
        two.two_senders = Some((Ipv4Addr::new(10, 0, 0, 100), Ipv4Addr::new(10, 0, 0, 99)));
        let noted = bench.look(on(), vec![two]);
        let whats: Vec<_> = noted.iter().map(|n| n.what).collect();
        assert_eq!(whats, vec!["Two senders on one group", "Dropout"]);
        assert_eq!(
            noted[1].cause.as_deref(),
            Some("Two senders on its group: 10.0.0.100 and 10.0.0.99.")
        );
        assert!(
            bench.look(on(), vec![two]).is_empty(),
            "said once, not every second"
        );
    }

    /// A sender on this machine stopping is the cause of its own tile's
    /// dropout; started and stopped are events of their own.
    #[test]
    fn a_sender_stopped_here_is_named_as_the_cause() {
        let mut bench = Bench::new();
        let on = || vec![tile(true, Some("Pattern 1"))];
        let sender = |transmitting| Sender {
            key: "pattern:1".into(),
            id: Some("Pattern 1".into()),
            label: "the-brain · Pattern 1".into(),
            transmitting,
            destination: Some(GROUP.into()),
        };
        bench.look_with(
            on(),
            vec![report(picture(0, 0, None), 60.0, 0)],
            vec![sender(true)],
            None,
        );
        let stopped = bench.look_with(
            on(),
            vec![report(picture(1, 0, Some(400)), 30.0, 0)],
            vec![sender(false)],
            None,
        );
        assert_eq!(
            stopped,
            vec![Noted {
                what: "Sender stopped",
                stream: "the-brain · Pattern 1".into(),
                cause: None,
                detail: format!("Stopped sending to {GROUP}."),
            }]
        );
        let back = bench.look_with(
            on(),
            vec![report(picture(1, 900, None), 30.0, 0)],
            vec![sender(true)],
            None,
        );
        let whats: Vec<_> = back.iter().map(|n| n.what).collect();
        assert_eq!(whats, vec!["Sender started", "Dropout"]);
        assert_eq!(
            back[1].cause.as_deref(),
            Some("Its sender, the-brain · Pattern 1, stopped on this machine.")
        );
    }

    /// Routes made, re-routed, a new description and broken, from any
    /// controller — and nothing for what already stood at the first look.
    #[test]
    fn routes_are_said_as_they_change() {
        let mut bench = Bench::new();
        assert!(bench
            .look(vec![tile(true, Some("Pattern 1"))], vec![])
            .is_empty());
        let rerouted = bench.look(vec![tile(true, Some("Pattern 2"))], vec![]);
        assert_eq!(rerouted[0].what, "Re-routed");
        assert_eq!(
            rerouted[0].detail,
            "From the-brain · Pattern 1 to the-brain · Pattern 2."
        );
        let mut described = tile(true, Some("Pattern 2"));
        described.description = Some(fingerprint("new sdp"));
        let noted = bench.look(vec![described.clone()], vec![]);
        assert_eq!(noted[0].what, "Description changed");
        assert_eq!(
            noted[0].detail,
            "New description from the-brain · Pattern 2; this receiver took it."
        );
        let broken = bench.look(vec![tile(false, None)], vec![]);
        assert_eq!(broken[0].what, "Route broken");
        assert_eq!(
            broken[0].detail,
            "No longer receiving the-brain · Pattern 2."
        );
        let made = bench.look(vec![tile(true, Some("Pattern 1"))], vec![]);
        assert_eq!(made[0].what, "Route made");
        assert_eq!(made[0].detail, "Now receiving the-brain · Pattern 1.");
        let closed = bench.look(vec![], vec![]);
        assert_eq!(closed[0].what, "Route broken");
    }

    /// PTP: a step after acquisition, losing and regaining lock.
    #[test]
    fn ptp_steps_and_lock_are_events() {
        let mut watcher = Watcher::default();
        let t0 = Instant::now();
        let mut look = |s: u64, state: &str, steps: u32| {
            watcher.look(Look {
                now: t0 + Duration::from_secs(s),
                receivers: vec![],
                reports: vec![],
                senders: vec![],
                ptp: Some(Ptp {
                    state: state.into(),
                    steps,
                    offset_now_ns: Some(-1.5e6),
                    loss_why: (state == "settling")
                        .then(|| "This machine was busy: a Sync waited 30.0 ms to be read.".into()),
                }),
                cpu: None,
                busiest: None,
            })
        };
        assert!(look(1, "acquiring", 0).is_empty());
        let locked = look(2, "locked", 1);
        assert_eq!(
            locked.iter().map(|n| n.what).collect::<Vec<_>>(),
            vec!["PTP locked"]
        );
        let stepped = look(3, "locked", 2);
        assert_eq!(stepped[0].what, "PTP step");
        assert_eq!(
            stepped[0].detail,
            "PTP stepped this machine's clock. It was 1.5 ms off."
        );
        let quiet = look(4, "holdover", 2);
        assert_eq!(quiet[0].what, "PTP lost lock");
        assert_eq!(
            quiet[0].cause.as_deref(),
            Some("The grandmaster went quiet: no Announce for 5 s.")
        );
        // PTP-09: a loss the follower saw is said with the follower's
        // reason.
        assert_eq!(look(5, "locked", 2)[0].what, "PTP locked");
        let busy = look(6, "settling", 2);
        assert_eq!(busy[0].what, "PTP lost lock");
        assert_eq!(
            busy[0].cause.as_deref(),
            Some("This machine was busy: a Sync waited 30.0 ms to be read.")
        );
    }

    /// Busy for three seconds is said once per spell, with the busiest
    /// process.
    #[test]
    fn a_busy_machine_is_said_once_a_spell() {
        let mut bench = Bench::new();
        let mut said = Vec::new();
        for _ in 0..6 {
            said.extend(bench.look_with(vec![], vec![], vec![], Some(0.96)));
        }
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].what, "Machine busy");
        assert_eq!(
            said[0].detail,
            "CPU at 96 % for 3.0 s. The busiest is lunalux-multiview, at 180 %."
        );
        bench.look_with(vec![], vec![], vec![], Some(0.2));
        let again: Vec<_> = (0..4)
            .flat_map(|_| bench.look_with(vec![], vec![], vec![], Some(0.95)))
            .collect();
        assert_eq!(again.len(), 1, "a new spell is said again");
    }
}
