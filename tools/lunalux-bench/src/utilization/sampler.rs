//! Two readings a second apart become one [`Utilization`], and the thread
//! that does that for as long as the engine runs.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    delta, process_times, Amount, Context, Counters, Direction, NicCounters, NicRate, Probe,
    ProcessRate, ProcessTime, SessionRate, SessionTraffic, Utilization, OTHER_PROCESSES,
};
use crate::app::App;
use crate::watch::WatchSource;

/// Once a second: the cadence the brief asks for, the page's own fastest
/// poll, and slow enough that reading every process's CPU time costs the
/// machine nothing it would notice (measured in TOOL-06's notes).
pub const INTERVAL: Duration = Duration::from_secs(1);

/// Turns successive [`Counters`] into rates. Pure: no clock of its own, no
/// I/O, so the arithmetic is tested with made-up readings.
#[derive(Debug, Default)]
pub struct Sampler {
    previous: Option<(Instant, Counters)>,
    /// Each measured session's byte count at the previous reading.
    session_bytes: HashMap<String, u64>,
    /// Each interface's last good reading, and when (R-47).
    nic_baseline: HashMap<String, (Instant, NicCounters)>,
    /// Each interface's last row, kept for a reading that misses it.
    nic_rows: HashMap<String, NicRate>,
}

impl Sampler {
    pub fn new() -> Sampler {
        Sampler::default()
    }

    /// Takes a reading; returns the interval since the last one, or `None`
    /// for the first reading (a rate needs two).
    pub fn advance(
        &mut self,
        at: Instant,
        at_unix_ms: u64,
        counters: Counters,
        sessions: &[SessionTraffic],
        context: &Context,
    ) -> Option<Utilization> {
        let session_rates = self.sessions(at, sessions);
        // Before the first-reading return: every reading is a baseline.
        let nics = self.nics(at, &counters.nics, context);
        let (before_at, before) = self.previous.replace((at, counters))?;
        let (_, now) = self.previous.as_ref()?;
        let seconds = at.checked_duration_since(before_at)?.as_secs_f64();
        if seconds <= 0.0 {
            return None;
        }

        let cpu = match (now.cpu, before.cpu) {
            (Some(now), Some(before)) => {
                let busy = delta(now.busy, before.busy);
                let idle = delta(now.idle, before.idle);
                match (busy, idle) {
                    (Some(busy), Some(idle)) if busy + idle > 0 => {
                        Some(busy as f64 / (busy + idle) as f64)
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        let processes = processes(now, &before, seconds);
        let cores = now.cores.max(1);
        let lunalux_cpu = now.cpu.map(|_| {
            processes
                .iter()
                .filter(|p| p.lunalux)
                .map(|p| p.percent)
                .sum::<f64>()
                / 100.0
                / f64::from(cores)
        });

        Some(Utilization {
            host: context.host.clone(),
            at_unix_ms,
            interval_ms: (seconds * 1000.0).round() as u64,
            cores,
            cpu,
            lunalux_cpu,
            memory: now.memory,
            gpus: now.gpus.clone(),
            nics,
            media_interface: context.media_interface.clone(),
            node_interface: context.node_interface.clone(),
            sessions: session_rates,
            processes,
            bpf_devices_usable: context.bpf_devices_usable,
            bpf_max_buffer_bytes: context.bpf_max_buffer_bytes,
        })
    }

    /// Every interface this sampler has ever measured, in a fixed order.
    ///
    /// R-47: on lab-brat the media NIC's row vanished in a quarter of the
    /// samples of every run, and en1 moved to the top at 0 Gb/s. A NIC was
    /// dropped whenever one reading missed it or its counter read lower
    /// than before, and on macOS a 10 GbE port with no answer to
    /// `SIOCGIFXMEDIA` and no IPv4 address at that instant is missing from
    /// the list. So a rate is taken against the interface's *own* last
    /// good reading, however long ago, and a missed reading keeps the last
    /// row, marked stale. A row is added once, when it first has a rate,
    /// and never removed.
    fn nics(&mut self, at: Instant, now: &[NicCounters], context: &Context) -> Vec<NicRate> {
        for nic in now {
            let last = self
                .nic_baseline
                .insert(nic.name.clone(), (at, nic.clone()));
            let kept = self.nic_rows.get(&nic.name);
            let row = last.and_then(|(then, was)| {
                let seconds = at.checked_duration_since(then)?.as_secs_f64();
                (seconds > 0.0).then_some(())?;
                Some(NicRate {
                    name: nic.name.clone(),
                    // A reading that could not say the link speed keeps
                    // the one the interface last had.
                    link_bps: nic.link_bps.or(kept.and_then(|k| k.link_bps)),
                    rx_bps: delta(nic.rx_bytes, was.rx_bytes)? as f64 * 8.0 / seconds,
                    tx_bps: delta(nic.tx_bytes, was.tx_bytes)? as f64 * 8.0 / seconds,
                    stale: false,
                })
            });
            match row {
                Some(row) => {
                    self.nic_rows.insert(nic.name.clone(), row);
                }
                // A counter that went backwards starts a new count from
                // here; the row keeps what it last said.
                None => {
                    if let Some(kept) = self.nic_rows.get_mut(&nic.name) {
                        kept.stale = true;
                    }
                }
            }
        }
        for (name, row) in self.nic_rows.iter_mut() {
            if !now.iter().any(|nic| &nic.name == name) {
                row.stale = true;
            }
        }
        let mut nics: Vec<NicRate> = self.nic_rows.values().cloned().collect();
        // The media interface first, then the node's, then the rest by
        // name: the row an operator is asking about is the top one.
        let rank = |name: &str| {
            if context.media_interface.as_deref() == Some(name) {
                0
            } else if context.node_interface.as_deref() == Some(name) {
                1
            } else {
                2
            }
        };
        nics.sort_by(|a, b| (rank(&a.name), &a.name).cmp(&(rank(&b.name), &b.name)));
        nics
    }

    fn sessions(&mut self, at: Instant, sessions: &[SessionTraffic]) -> Vec<SessionRate> {
        let seconds = self
            .previous
            .as_ref()
            .and_then(|(before, _)| at.checked_duration_since(*before))
            .map(|d| d.as_secs_f64())
            .filter(|s| *s > 0.0);
        let mut seen = HashMap::new();
        let rates = sessions
            .iter()
            .map(|session| {
                let (bps, estimated) = match session.amount {
                    Amount::WireBytes(bytes) => {
                        seen.insert(session.key.clone(), bytes);
                        let bps = self
                            .session_bytes
                            .get(&session.key)
                            .and_then(|&before| delta(bytes, before))
                            .zip(seconds)
                            .map(|(bytes, seconds)| bytes as f64 * 8.0 / seconds);
                        (bps, false)
                    }
                    Amount::Format(bps) => (bps, true),
                    Amount::Reported(report) => (Some(report.bits_per_s()), false),
                };
                SessionRate {
                    label: session.label.clone(),
                    kind: session.kind,
                    direction: session.direction,
                    bps,
                    estimated,
                    report: match session.amount {
                        Amount::Reported(report) => Some(report),
                        _ => None,
                    },
                    id: session.id.clone(),
                }
            })
            .collect();
        // Only what is still running keeps a baseline: a row stopped and
        // started again begins a new count, not a negative one.
        self.session_bytes = seen;
        rates
    }
}

fn processes(now: &Counters, before: &Counters, seconds: f64) -> Vec<ProcessRate> {
    let before = process_times(before);
    let mut all: Vec<ProcessRate> = now
        .processes
        .iter()
        .filter_map(|ProcessTime { pid, name, cpu_ns }| {
            let was = before.get(&(*pid, name.clone()))?;
            let used = delta(*cpu_ns, *was)?;
            Some(ProcessRate {
                pid: *pid,
                name: name.clone(),
                percent: used as f64 / (seconds * 1e9) * 100.0,
                lunalux: crate::procs::is_lunalux(name),
            })
        })
        .collect();
    all.sort_by(|a, b| b.percent.total_cmp(&a.percent));
    let (ours, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|p| p.lunalux);
    ours.into_iter()
        .chain(
            others
                .into_iter()
                .filter(|p| p.percent >= 0.5)
                .take(OTHER_PROCESSES),
        )
        .collect()
}

/// What this engine's own senders and receivers are doing right now.
pub fn sessions(app: &App) -> Vec<SessionTraffic> {
    let mut sessions = Vec::new();
    for (row, state) in app.sender_rows().iter().zip(app.demo_states()) {
        let Some(state) = state.filter(|s| !s.phase.is_finished()) else {
            continue;
        };
        let Some(stats) = state.stats else {
            continue;
        };
        sessions.push(SessionTraffic {
            key: format!("sender:{}", row.key),
            label: row.label.clone(),
            kind: "sender",
            direction: Direction::Out,
            amount: Amount::WireBytes(
                stats.payload_bytes + stats.tx_packets * super::WIRE_HEADER_BYTES,
            ),
            id: None,
        });
    }
    // N-13: every receiver on this machine's node that has said what it is
    // getting — viewer windows, wall tiles, OBS sources — is a measured row.
    let labels: HashMap<String, String> = app
        .node()
        .receiver_states()
        .into_iter()
        .map(|state| (state.key, state.label))
        .collect();
    for (key, report) in app.node_service().receiver_reports() {
        let Some(label) = labels.get(&key) else {
            continue;
        };
        sessions.push(SessionTraffic {
            key: format!("receiver:{key}"),
            label: label.clone(),
            kind: "receiver",
            direction: Direction::In,
            amount: Amount::Reported(report),
            id: app.node().receiver_id(&key).map(|id| id.to_string()),
        });
    }
    for source in app.live_watch_sources() {
        let label = source.label().to_string();
        // N-14: a Watch window reports what it gets every half second
        // (`crate::app::App::report_watch`), under its own
        // `watch:` key so it never collides with an NMOS receiver's. Once
        // that report has arrived the row is measured, same as any other
        // receiver; until then (a window that just opened, or an older
        // `viewer-dev` that does not report) it falls back to the estimate
        // its stream's format gives.
        let amount = match app
            .node_service()
            .receiver_report(&watch_report_key(&label))
        {
            Some(report) => Amount::Reported(report),
            None => match &source {
                WatchSource::Pasted { sdp, .. } => Amount::Format(super::format_bps(sdp)),
                // A device channel's description stays in the results
                // folder, not in memory; its rate is in the interface total.
                WatchSource::Channel(_) => Amount::Format(None),
            },
        };
        sessions.push(SessionTraffic {
            key: format!("receiver:{label}"),
            label,
            kind: "receiver",
            direction: Direction::In,
            amount,
            id: None,
        });
    }
    sessions
}

/// The node-service key a Watch window's channel reports under (N-14):
/// namespaced so it can never collide with an NMOS receiver's own key, and
/// looked up by the same channel label [`crate::watch::WatchSource::label`]
/// gives and `App::report_watch` files reports under.
pub(crate) fn watch_report_key(label: &str) -> String {
    format!("watch:{label}")
}

/// Starts the once-a-second sampler for the life of the process.
///
/// Each interval is published on the node service (which both routes
/// serve) and written to the run log when that is on.
pub fn spawn(app: Arc<App>) {
    let started = std::thread::Builder::new()
        .name("bench-utilization".into())
        .spawn(move || {
            let mut probe = Probe::new();
            let mut sampler = Sampler::new();
            loop {
                let config = app.config();
                let context = Context {
                    host: app.machine_label().to_string(),
                    media_interface: config.interface(None),
                    node_interface: config.node_interface(),
                    bpf_devices_usable: lunalux_net::bpf_devices_usable(),
                    bpf_max_buffer_bytes: lunalux_net::bpf_max_buffer_bytes(),
                };
                let counters = probe.read();
                let traffic = sessions(&app);
                if let Some(interval) = sampler.advance(
                    Instant::now(),
                    crate::clock::unix_ms(),
                    counters,
                    &traffic,
                    &context,
                ) {
                    app.node_service().publish_utilization(interval.to_json());
                    interval.log();
                }
                std::thread::sleep(INTERVAL);
            }
        });
    if let Err(e) = started {
        lunalux_log::say!("lunalux-bench: utilization is not being measured ({e})");
    }
}
