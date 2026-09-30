//! Keeping a receiver joined to its group across an interface that goes
//! away and comes back (V-03).
//!
//! # The failure this exists for
//!
//! An IPv4 multicast membership belongs to a socket **and an interface**.
//! Unplug the interface and the kernel takes the membership with it; plug
//! it back in and the socket is still open, still bound to the group,
//! still being polled — and joined to nothing. Nothing in the receive path
//! notices, because from the socket's point of view a group nobody
//! forwards is indistinguishable from a group nobody is sending to. On
//! Darwin's BPF path (ADR 0012) the same event also detaches the tap: a
//! `read` on a `/dev/bpf*` descriptor whose interface has gone returns
//! `ENXIO` for the rest of the process's life.
//!
//! So a stream that was playing when the cable came out stays dark
//! forever after it goes back in, which is what the operator saw: the
//! wire came back, the far end came back, the routing was still correct,
//! and this receiver alone stayed deaf.
//!
//! # What is measured, and what is inferred
//!
//! Measured on the dev Mac (V-03), because the fix turns on it:
//!
//! | | result |
//! |---|---|
//! | `IP_ADD_MEMBERSHIP` for a group the socket still holds | `EADDRINUSE` |
//! | `IP_ADD_MEMBERSHIP` on an address no interface has | `EADDRNOTAVAIL` |
//! | `IP_DROP_MEMBERSHIP` for a membership not held | succeeds (Darwin is lenient) |
//! | `BIOCSETIF` on an interface that does not exist | `ENXIO` |
//!
//! The first line is what makes this honest. **Whether the kernel really
//! drops the membership on detach cannot be tested without a hand on a
//! cable**, and this session had none — so rather than assume it, the
//! rejoin asks: a join that *succeeds* proves the membership had been
//! lost, and `EADDRINUSE` proves it had survived. Both are recorded in
//! [`RxLinkSnapshot::membership_survived`], so the first replug on the
//! bench answers the question rather than merely benefiting from it.
//!
//! # When the interface is looked at
//!
//! Never while packets are arriving. The receive loops call
//! [`LinkWatch::check`] only on a round that produced nothing, and it does
//! nothing at all until the flow has been silent for
//! [`QUIET_BEFORE_WATCHING`] — so a healthy stream never reaches the code
//! in this module, and the hot-path rules are kept by construction rather
//! than by care.
//!
//! The check itself is one `if_nametoindex` per watched interface: no
//! allocation, no `getifaddrs` walk. Comparing the *index* rather than
//! mere presence is deliberate — a replugged adapter comes back as a new
//! `ifnet` with a new kernel index, so a name that reappears between two
//! checks is still noticed as long as the kernel does not hand out the
//! same index again. On Darwin that gap is covered from the other side
//! anyway: the tap's `ENXIO` reports the detach the moment it happens,
//! whatever the index does afterwards. The full enumeration is done once,
//! at the moment something has actually changed, to find out what address
//! the interface came back with; that is not steady state.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use socket2::SockRef;

use crate::iface::{if_nametoindex, list_interfaces, Interface};

/// How long a flow must have been silent before the receive path looks at
/// the interface list at all.
///
/// A stream that is delivering packets has an interface by definition, so
/// this is not patience — it is the guarantee that nothing in this module
/// runs while there is work to do. One second is far shorter than any
/// cable event and far longer than any gap in a real 2110 flow (a 1080p60
/// sender bursts every ~1 ms).
pub(crate) const QUIET_BEFORE_WATCHING: Duration = Duration::from_secs(1);

/// How often the interface is checked once a flow has gone quiet.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// What has happened to the interface a flow's group is joined on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxLinkState {
    /// It is on this machine and nothing has happened to it since the
    /// session started.
    Present,
    /// It is not on this machine — or it is back but has no IPv4 address
    /// yet, which is the same thing to a membership. The receive path is
    /// waiting for it and will join again when it returns.
    Gone,
    /// It went away, came back, and this receiver has re-attached to it.
    Rejoined,
}

impl RxLinkState {
    fn from_code(code: u8) -> Self {
        match code {
            STATE_GONE => RxLinkState::Gone,
            STATE_REJOINED => RxLinkState::Rejoined,
            _ => RxLinkState::Present,
        }
    }
}

const STATE_PRESENT: u8 = 0;
const STATE_GONE: u8 = 1;
const STATE_REJOINED: u8 = 2;

const MEMBERSHIP_UNKNOWN: u8 = 0;
const MEMBERSHIP_SURVIVED: u8 = 1;
const MEMBERSHIP_LOST: u8 = 2;

/// What one receive path has seen happen to one interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxLinkSnapshot {
    /// The kernel name the flows on it were joined on (`en5`).
    pub interface: String,
    /// Where it is now.
    pub state: RxLinkState,
    /// The IPv4 address the groups are currently joined on, or `None`
    /// while the interface is away.
    pub address: Option<Ipv4Addr>,
    /// Times the interface has been observed to leave.
    pub departures: u64,
    /// Times it has come back and been re-attached to successfully.
    pub rejoins: u64,
    /// Recovery attempts that failed — the interface was back but the
    /// join or the tap was refused. Retried on the next check, so a
    /// number here that stops rising is one that was recovered from.
    pub failures: u64,
    /// What the last rejoin found the kernel had done with the
    /// membership: `Some(true)` if it was still held (the join came back
    /// `EADDRINUSE`), `Some(false)` if it had been dropped and this
    /// restored it, `None` if no rejoin has happened yet.
    ///
    /// This is V-03's open question answered by the machine rather than
    /// by a story about it — see the module docs.
    pub membership_survived: Option<bool>,
}

impl RxLinkSnapshot {
    /// One line for a person watching a dark picture, or `None` when
    /// there is nothing to say.
    ///
    /// Deliberately one line: it goes on the viewer's no-signal card,
    /// which is already carrying the label, the wait and the packet
    /// count, and which disappears the moment frames arrive.
    pub fn note(&self) -> Option<String> {
        match self.state {
            RxLinkState::Present => None,
            RxLinkState::Gone => Some(format!(
                "{} is not on this machine right now — waiting for it to come back",
                self.interface
            )),
            RxLinkState::Rejoined => {
                let where_ = match self.address {
                    Some(addr) => format!("{} came back as {addr}", self.interface),
                    None => format!("{} came back", self.interface),
                };
                Some(match self.membership_survived {
                    Some(false) => {
                        format!(
                            "{where_} — the group had been dropped, and this receiver has \
                                 joined it again"
                        )
                    }
                    _ => format!("{where_} — this receiver has re-attached to it"),
                })
            }
        }
    }
}

/// A live view of what the receive path has seen happen to one interface.
///
/// Cheap to clone and to read — a handful of relaxed atomics — so a UI
/// thread can ask on every redraw. Handed out by
/// [`RxReceiver::link`](crate::RxReceiver::link),
/// [`RxThread::link`](crate::RxThread::link) and
/// [`RxFlow::link`](crate::RxFlow::link); `None` from all three when the
/// flow named no interface ([`InterfaceSelector::Default`](crate::InterfaceSelector::Default)),
/// because there is then no interface whose return could be noticed.
#[derive(Debug, Clone)]
pub struct RxLink(Arc<LinkState>);

impl RxLink {
    /// The kernel name of the interface this watches.
    pub fn interface(&self) -> &str {
        &self.0.interface
    }

    /// What has happened to it, as of now.
    pub fn snapshot(&self) -> RxLinkSnapshot {
        self.0.snapshot()
    }
}

/// The shared counters behind an [`RxLink`]. Written only by the RX
/// thread, read by anyone.
#[derive(Debug)]
struct LinkState {
    interface: String,
    state: AtomicU8,
    /// The joined address as `u32`; 0 means "none right now", which is
    /// not a valid interface address.
    address: AtomicU32,
    departures: AtomicU64,
    rejoins: AtomicU64,
    failures: AtomicU64,
    membership: AtomicU8,
}

impl LinkState {
    fn new(interface: String, address: Ipv4Addr) -> Self {
        Self {
            interface,
            state: AtomicU8::new(STATE_PRESENT),
            address: AtomicU32::new(u32::from(address)),
            departures: AtomicU64::new(0),
            rejoins: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            membership: AtomicU8::new(MEMBERSHIP_UNKNOWN),
        }
    }

    /// Relaxed throughout: these are counters and a state byte read for
    /// display, never used to order anything else, exactly as
    /// [`RxStats`](crate::RxStats) is.
    fn snapshot(&self) -> RxLinkSnapshot {
        let address = self.address.load(Ordering::Relaxed);
        RxLinkSnapshot {
            interface: self.interface.clone(),
            state: RxLinkState::from_code(self.state.load(Ordering::Relaxed)),
            address: (address != 0).then(|| Ipv4Addr::from(address)),
            departures: self.departures.load(Ordering::Relaxed),
            rejoins: self.rejoins.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            membership_survived: match self.membership.load(Ordering::Relaxed) {
                MEMBERSHIP_SURVIVED => Some(true),
                MEMBERSHIP_LOST => Some(false),
                _ => None,
            },
        }
    }
}

/// One interface a receive path depends on, as it was when the sockets
/// were bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkTarget {
    pub interface: String,
    pub index: u32,
    pub address: Ipv4Addr,
}

/// Where the watch reads the machine's interfaces from.
///
/// The real one is `getifaddrs`; the scripted one is what lets a test take
/// an interface out of the picture the code sees and put it back without
/// anybody touching a cable (V-03's last task).
#[derive(Clone)]
pub(crate) enum InterfaceSource {
    Machine,
    #[cfg(test)]
    Scripted(std::sync::Arc<std::sync::Mutex<Vec<Interface>>>),
}

impl InterfaceSource {
    /// The interface's kernel index, or 0 if it is not there.
    ///
    /// Allocation-free on the machine path — this is the call the idle
    /// receive loop makes once a second.
    fn index_of(&self, name: &str) -> u32 {
        match self {
            InterfaceSource::Machine => if_nametoindex(name),
            #[cfg(test)]
            InterfaceSource::Scripted(list) => list
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .find(|i| i.name == name)
                .map(|i| i.index)
                .unwrap_or(0),
        }
    }

    /// The whole list, or `None` for "we could not look".
    ///
    /// R-24 finding 2 in another place: a failed or empty enumeration is
    /// not evidence that an interface has gone, and must never be read as
    /// such. Every machine that can receive a stream has at least a
    /// loopback interface.
    fn list(&self) -> Option<Vec<Interface>> {
        let list = match self {
            InterfaceSource::Machine => list_interfaces().ok()?,
            #[cfg(test)]
            InterfaceSource::Scripted(list) => list
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        };
        (!list.is_empty()).then_some(list)
    }
}

/// One watched interface's bookkeeping.
struct Watched {
    state: Arc<LinkState>,
    /// The kernel index the flows were bound and joined on. Updated only
    /// after a successful recovery, so a half-returned interface (back in
    /// the list, no address yet) keeps triggering until it is usable.
    index: u32,
}

/// An interface that has just come back and needs its groups joined
/// again — what [`LinkWatch::check`] hands the receive loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Returned {
    /// Index into the watch's own entries, for [`LinkWatch::recovered`]
    /// and [`LinkWatch::failed`].
    pub entry: usize,
    pub interface: String,
    pub index: u32,
    pub address: Ipv4Addr,
}

/// Watches the interfaces a receive path's flows arrive on, and says when
/// one has come back.
///
/// Owned by the RX thread. Everything it publishes goes through the
/// [`RxLink`]s handed out at construction, so nothing here is ever read
/// under a lock.
pub(crate) struct LinkWatch {
    entries: Vec<Watched>,
    source: InterfaceSource,
    /// When the flows went quiet, or `None` while packets are arriving.
    quiet_since: Option<Instant>,
    next_check: Instant,
}

impl LinkWatch {
    /// Watch every named interface in `targets`.
    ///
    /// `now` is the thread's start: a session whose stream never arrives
    /// at all is quiet from the moment it opens, so the interface is
    /// watched from then rather than from the first packet.
    pub(crate) fn new(targets: &[LinkTarget], source: InterfaceSource, now: Instant) -> Self {
        Self {
            entries: targets
                .iter()
                .map(|target| Watched {
                    state: Arc::new(LinkState::new(target.interface.clone(), target.address)),
                    index: target.index,
                })
                .collect(),
            source,
            quiet_since: Some(now),
            next_check: now + CHECK_INTERVAL,
        }
    }

    /// A handle on one interface's state, by name.
    pub(crate) fn link_for(&self, interface: &str) -> Option<RxLink> {
        self.entries
            .iter()
            .find(|e| e.state.interface == interface)
            .map(|e| RxLink(Arc::clone(&e.state)))
    }

    /// Which entry watches `interface`.
    ///
    /// Resolved once per tap at the top of the BPF loop, which then has an
    /// index to hand [`LinkWatch::mark_gone`] and [`LinkWatch::is_gone`] on
    /// every round. The socket loop never needs this: its index arrives
    /// inside [`Returned`], so the lookup is gated with the caller that
    /// wants it.
    #[cfg(target_os = "macos")]
    pub(crate) fn entry_for(&self, interface: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.state.interface == interface)
    }

    /// Packets are arriving, so the interface is plainly there.
    pub(crate) fn saw_traffic(&mut self) {
        self.quiet_since = None;
    }

    /// Say an interface has gone because the platform said so directly —
    /// a BPF `read` returning `ENXIO`, which is Darwin's answer for a tap
    /// whose interface has detached. Cheaper and far faster than waiting
    /// for the next enumeration, and it is the same event.
    ///
    /// Darwin-only because the *signal* is: `ENXIO` comes from a BPF tap,
    /// and BPF is ADR 0012's Darwin path. Nothing is lost elsewhere —
    /// [`LinkWatch::check`] sets the same `STATE_GONE` from the interface
    /// enumeration, which is what the socket loop has always run on.
    #[cfg(target_os = "macos")]
    pub(crate) fn mark_gone(&mut self, entry: usize) {
        let Some(watched) = self.entries.get(entry) else {
            return;
        };
        if watched.state.state.load(Ordering::Relaxed) != STATE_GONE {
            watched.state.departures.fetch_add(1, Ordering::Relaxed);
            watched.state.state.store(STATE_GONE, Ordering::Relaxed);
            watched.state.address.store(0, Ordering::Relaxed);
        }
    }

    /// Whether this entry's interface is believed to be away right now.
    pub(crate) fn is_gone(&self, entry: usize) -> bool {
        self.entries
            .get(entry)
            .is_some_and(|w| w.state.state.load(Ordering::Relaxed) == STATE_GONE)
    }

    /// Called from a receive round that produced nothing: notice a
    /// departure, and hand back every interface that has come back and
    /// needs its groups joined again.
    ///
    /// Does nothing — not even a syscall — until the flows have been
    /// silent for [`QUIET_BEFORE_WATCHING`] and [`CHECK_INTERVAL`] has
    /// elapsed since the last look. The returned `Vec` is empty in every
    /// ordinary case, which allocates nothing.
    pub(crate) fn check(&mut self, now: Instant) -> Vec<Returned> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let quiet_since = *self.quiet_since.get_or_insert(now);
        if now.saturating_duration_since(quiet_since) < QUIET_BEFORE_WATCHING
            || now < self.next_check
        {
            return Vec::new();
        }
        self.next_check = now + CHECK_INTERVAL;

        // Stage one, allocation-free: has any watched interface's kernel
        // index changed? 0 means it is not there; a different non-zero
        // index means the name is back on a *different* interface, which
        // is what a replugged adapter is.
        let mut changed = false;
        for (entry, watched) in self.entries.iter().enumerate() {
            let index = self.source.index_of(&watched.state.interface);
            if index == 0 {
                if watched.state.state.load(Ordering::Relaxed) != STATE_GONE {
                    watched.state.departures.fetch_add(1, Ordering::Relaxed);
                    watched.state.state.store(STATE_GONE, Ordering::Relaxed);
                    watched.state.address.store(0, Ordering::Relaxed);
                }
            } else if index != watched.index || self.is_gone(entry) {
                changed = true;
            }
        }
        if !changed {
            return Vec::new();
        }

        // Stage two, once per event rather than per check: the address
        // the interface came back with. A list we could not read is not
        // evidence of anything, so nothing moves until the next check.
        let Some(interfaces) = self.source.list() else {
            return Vec::new();
        };
        let mut returned = Vec::new();
        for (entry, watched) in self.entries.iter().enumerate() {
            let index = self.source.index_of(&watched.state.interface);
            if index == 0 || (index == watched.index && !self.is_gone(entry)) {
                continue;
            }
            let found = interfaces
                .iter()
                .find(|i| i.name == watched.state.interface)
                .and_then(|i| i.primary_ipv4());
            // Back in the list with no address yet is the ordinary middle
            // of a replug (R-28's case arriving by another road): there is
            // nothing to join on, so stay away and look again next time.
            let Some(address) = found else {
                if watched.state.state.load(Ordering::Relaxed) != STATE_GONE {
                    watched.state.departures.fetch_add(1, Ordering::Relaxed);
                    watched.state.state.store(STATE_GONE, Ordering::Relaxed);
                    watched.state.address.store(0, Ordering::Relaxed);
                }
                continue;
            };
            returned.push(Returned {
                entry,
                interface: watched.state.interface.clone(),
                index,
                address,
            });
        }
        returned
    }

    /// Record that an interface came back and was re-attached to.
    ///
    /// `membership_survived` is what the join said about the kernel's own
    /// bookkeeping: `Some(true)` for `EADDRINUSE` (it never dropped the
    /// membership), `Some(false)` for a join that succeeded (it had), and
    /// `None` when there was no membership to speak for — a unicast flow
    /// whose tap was reopened.
    pub(crate) fn recovered(&mut self, returned: &Returned, membership_survived: Option<bool>) {
        let Some(watched) = self.entries.get_mut(returned.entry) else {
            return;
        };
        watched.index = returned.index;
        watched.state.rejoins.fetch_add(1, Ordering::Relaxed);
        watched
            .state
            .address
            .store(u32::from(returned.address), Ordering::Relaxed);
        if let Some(survived) = membership_survived {
            watched.state.membership.store(
                if survived {
                    MEMBERSHIP_SURVIVED
                } else {
                    MEMBERSHIP_LOST
                },
                Ordering::Relaxed,
            );
        }
        watched.state.state.store(STATE_REJOINED, Ordering::Relaxed);
    }

    /// Record that the interface was back but could not be re-attached
    /// to. It stays [`RxLinkState::Gone`] and is tried again on the next
    /// check.
    pub(crate) fn failed(&mut self, returned: &Returned) {
        let Some(watched) = self.entries.get(returned.entry) else {
            return;
        };
        watched.state.failures.fetch_add(1, Ordering::Relaxed);
        watched.state.state.store(STATE_GONE, Ordering::Relaxed);
        watched.state.address.store(0, Ordering::Relaxed);
    }
}

/// One multicast membership the BPF path is holding on a socket of its
/// own, and everything needed to put it back.
///
/// Darwin-only, because it exists for a split the BPF path alone has: the
/// tap reads the wire, so the group has to be joined on a *separate*,
/// deliberately unreadable socket (see `open_membership_sockets`). On the
/// socket path the membership sits on the receive socket itself, and
/// `recover_sockets` re-joins it straight from the `RxSocket` — it has
/// never needed this type, which is why the type is not compiled there.
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(crate) struct Membership {
    pub socket: UdpSocket,
    pub interface: String,
    /// The interface address the group is joined on now: the one it was
    /// opened with, or the one V-03's recovery joined it on since.
    pub address: Ipv4Addr,
    pub group: Ipv4Addr,
    pub sources: Vec<Ipv4Addr>,
}

/// How long a flow may go from its join with nothing at all arriving
/// before its group is joined again (R-50).
///
/// A 2110 sender puts a packet on the wire every few microseconds, and the
/// first one reaches a receiver whose join took within a few hundred
/// milliseconds at most — R-50 measured the first packet inside the
/// probe's first 250 ms on every one of its joins. A second of nothing is
/// a join that did not take or a sender that is not sending, and joining
/// again costs two IGMP messages either way.
pub(crate) const NOTHING_AFTER_JOIN: Duration = Duration::from_secs(1);

/// The longest wait between two re-joins of a flow that is still
/// receiving nothing. The wait doubles from [`NOTHING_AFTER_JOIN`] up to
/// this, so a tile patched to a sender that is switched off costs its
/// network one leave and one report every eight seconds — and a join that
/// was lost is retried five times in its first half-minute.
pub(crate) const REJOIN_WAIT_CAP: Duration = Duration::from_secs(8);

/// One flow's join, followed until the first packet arrives (R-50).
///
/// Plain values, so the rule can be tested without a network: the receive
/// loop asks [`JoinTake::due`] whether it is time, and tells the flow
/// what it found with [`JoinTake::rejoined`]. Once anything has arrived
/// the flow is forgotten, and never looked at again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JoinTake {
    /// When the next re-join is due, if nothing has arrived by then.
    next: Instant,
    /// The wait that follows the next re-join.
    wait: Duration,
    /// Re-joins made so far.
    pub rejoins: u32,
}

impl JoinTake {
    /// A flow joined at `joined`.
    pub(crate) fn joined(joined: Instant) -> Self {
        Self {
            next: joined + NOTHING_AFTER_JOIN,
            wait: NOTHING_AFTER_JOIN * 2,
            rejoins: 0,
        }
    }

    /// When this flow next wants looking at.
    pub(crate) fn next(&self) -> Instant {
        self.next
    }

    /// Whether a flow that has received nothing is due a re-join at `now`.
    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    /// Record a re-join made at `now`; the next is due after a wait twice
    /// the last, up to [`REJOIN_WAIT_CAP`].
    pub(crate) fn rejoined(&mut self, now: Instant) {
        self.rejoins = self.rejoins.saturating_add(1);
        self.next = now + self.wait;
        self.wait = (self.wait * 2).min(REJOIN_WAIT_CAP);
    }
}

/// Every flow on one receive thread whose join has not yet delivered a
/// packet, indexed by the thread's own slot numbers (R-50).
///
/// Sized once, when the thread starts, for every slot it can ever hold,
/// so a live join records itself here without allocating. The loop's only
/// cost while nothing is pending is one comparison of an `Option`.
pub(crate) struct JoinWatch {
    slots: Vec<Option<JoinTake>>,
    /// The earliest [`JoinTake::next`] among the pending, or `None` when
    /// every flow has received something.
    next: Option<Instant>,
}

impl JoinWatch {
    /// Room for `slots` flows, the first `joined` of them joined at `now`.
    pub(crate) fn new(slots: usize, joined: impl IntoIterator<Item = usize>, now: Instant) -> Self {
        let mut watch = Self {
            slots: vec![None; slots],
            next: None,
        };
        for slot in joined {
            watch.joined(slot, now);
        }
        watch
    }

    /// A flow has joined `slot` at `now`.
    pub(crate) fn joined(&mut self, slot: usize, now: Instant) {
        if let Some(entry) = self.slots.get_mut(slot) {
            let take = JoinTake::joined(now);
            *entry = Some(take);
            self.next = Some(self.next.map_or(take.next(), |n| n.min(take.next())));
        }
    }

    /// The flow in `slot` has left.
    pub(crate) fn left(&mut self, slot: usize) {
        if let Some(entry) = self.slots.get_mut(slot) {
            *entry = None;
        }
    }

    /// Whether anything is due at `now` — the one test the loop makes on
    /// every pass.
    #[inline]
    pub(crate) fn any_due(&self, now: Instant) -> bool {
        self.next.is_some_and(|next| now >= next)
    }

    /// Walk the pending flows at `now`. `received(slot)` says whether the
    /// flow has had anything since its join; `rejoin(slot)` joins its
    /// group again and says whether that worked. A flow that has received
    /// is forgotten; one that has not and is due is re-joined.
    pub(crate) fn look(
        &mut self,
        now: Instant,
        mut received: impl FnMut(usize) -> bool,
        mut rejoin: impl FnMut(usize) -> bool,
    ) {
        let mut next: Option<Instant> = None;
        for (slot, entry) in self.slots.iter_mut().enumerate() {
            let Some(take) = entry else {
                continue;
            };
            if !take.due(now) {
                next = Some(next.map_or(take.next(), |n| n.min(take.next())));
                continue;
            }
            if received(slot) {
                *entry = None;
                continue;
            }
            // A re-join the kernel refused (the interface is away: V-03's
            // watch has that) is still a try, and waits as long as one
            // that worked before the next.
            let _ = rejoin(slot);
            take.rejoined(now);
            next = Some(next.map_or(take.next(), |n| n.min(take.next())));
        }
        self.next = next;
    }
}

/// Leave `group` and join it again on `address`, so the kernel sends the
/// network a fresh membership report (R-50).
///
/// A plain join would not do it: for a membership the socket still holds
/// the kernel answers `EADDRINUSE` and sends nothing (see the module
/// docs). The leave is what makes the join new. Its error is ignored — a
/// membership that was not held is exactly what this is for, and Linux
/// answers that with `EADDRNOTAVAIL` where Darwin says nothing.
pub(crate) fn rejoin_afresh(
    socket: &UdpSocket,
    group: Ipv4Addr,
    sources: &[Ipv4Addr],
    address: Ipv4Addr,
) -> io::Result<()> {
    let socket = SockRef::from(socket);
    if sources.is_empty() {
        let _ = socket.leave_multicast_v4(&group, &address);
        socket.join_multicast_v4(&group, &address)
    } else {
        for source in sources {
            let _ = socket.leave_ssm_v4(source, &group, &address);
            socket.join_ssm_v4(source, &group, &address)?;
        }
        Ok(())
    }
}

/// Join `group` again on `address`, and report what the kernel thought.
///
/// `Ok(true)` — the join succeeded, so the membership **had been lost**
/// and is now restored. `Ok(false)` — `EADDRINUSE`, so the kernel still
/// held it and nothing needed doing. `Err` — the interface is not usable
/// yet; the caller counts a failure and tries again.
///
/// For a source-specific (IGMPv3) join every source is re-added; the
/// membership counts as having been lost if any one of them had been.
pub(crate) fn rejoin_group(
    socket: &UdpSocket,
    group: Ipv4Addr,
    sources: &[Ipv4Addr],
    address: Ipv4Addr,
) -> io::Result<bool> {
    let socket = SockRef::from(socket);
    let mut restored = false;
    if sources.is_empty() {
        match socket.join_multicast_v4(&group, &address) {
            Ok(()) => restored = true,
            Err(e) if is_already_joined(&e) => {}
            Err(e) => return Err(e),
        }
    } else {
        for source in sources {
            match socket.join_ssm_v4(source, &group, &address) {
                Ok(()) => restored = true,
                Err(e) if is_already_joined(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(restored)
}

/// `EADDRINUSE`: this socket is already a member of the group on this
/// interface. Measured on Darwin (see the module docs) and specified by
/// every BSD-derived stack; the same errno on Linux.
fn is_already_joined(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EADDRINUSE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iface::{list_interfaces, InterfaceFlags};
    use std::net::SocketAddrV4;
    use std::sync::Mutex;

    /// The loopback interface, if it can carry multicast. Linux's `lo`
    /// cannot (`IFF_MULTICAST` is clear), which is why the tests that need
    /// a real join skip there rather than fail — the same rule
    /// `tests/loopback_rx.rs` follows.
    fn multicast_loopback() -> Option<Interface> {
        list_interfaces()
            .ok()?
            .into_iter()
            .find(|i| i.flags.is_loopback && i.flags.supports_multicast && !i.ipv4.is_empty())
    }

    fn scripted(interfaces: Vec<Interface>) -> (InterfaceSource, Arc<Mutex<Vec<Interface>>>) {
        let shared = Arc::new(Mutex::new(interfaces));
        (InterfaceSource::Scripted(Arc::clone(&shared)), shared)
    }

    fn fake(name: &str, index: u32, ipv4: Vec<Ipv4Addr>) -> Interface {
        Interface {
            name: name.to_string(),
            index,
            netmask: ipv4
                .iter()
                .map(|_| Ipv4Addr::new(255, 255, 255, 0))
                .collect(),
            ipv4,
            flags: InterfaceFlags {
                is_up: true,
                is_running: true,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(1500),
            mac: None,
        }
    }

    fn target(interface: &Interface) -> LinkTarget {
        LinkTarget {
            interface: interface.name.clone(),
            index: interface.index,
            address: interface.primary_ipv4().expect("an address"),
        }
    }

    /// The measurement V-03 could not make with a cable, made with a
    /// socket instead: a rejoin reports whether the kernel had kept the
    /// membership or dropped it.
    ///
    /// This is the whole reason the fix does not have to know what an
    /// interface detach does to a membership. Dropping the membership by
    /// hand is exactly the state the brief believes a detach leaves the
    /// socket in, and the rejoin tells the two apart.
    #[test]
    fn a_rejoin_says_whether_the_kernel_had_kept_the_membership() {
        let Some(loopback) = multicast_loopback() else {
            eprintln!("SKIP: this host's loopback interface does not carry multicast");
            return;
        };
        let address = loopback.primary_ipv4().expect("an address");
        let group = Ipv4Addr::new(239, 100, 3, 3);

        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .expect("bind a membership socket");
        SockRef::from(&socket)
            .join_multicast_v4(&group, &address)
            .expect("the first join");

        assert!(
            !rejoin_group(&socket, group, &[], address).expect("rejoin"),
            "the kernel still holds this membership, so nothing was restored"
        );

        // What the brief believes an interface detach does.
        SockRef::from(&socket)
            .leave_multicast_v4(&group, &address)
            .expect("drop the membership");

        assert!(
            rejoin_group(&socket, group, &[], address).expect("rejoin"),
            "the membership had been lost, and the rejoin put it back"
        );
    }

    /// R-50's rule on plain values: nothing for a second after the join is
    /// a re-join, and the wait before the next doubles to eight seconds.
    #[test]
    fn a_join_that_hears_nothing_for_a_second_is_joined_again() {
        let t0 = Instant::now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let mut take = JoinTake::joined(t0);

        assert!(!take.due(t0 + Duration::from_millis(999)));
        assert!(take.due(secs(1)), "one second of nothing");

        // Re-joins at 1, 3, 7, 15, 23, 31 s: waits of 2, 4, 8, 8, 8.
        let mut at = Vec::new();
        let mut now = t0;
        while take.rejoins < 6 {
            now += Duration::from_millis(1);
            if take.due(now) {
                take.rejoined(now);
                at.push((now - t0).as_millis());
            }
        }
        assert_eq!(at, [1_000, 3_000, 7_000, 15_000, 23_000, 31_000]);
    }

    /// The watch forgets a flow the moment it has received, re-joins only
    /// the one that has not, and costs nothing once no flow is pending.
    #[test]
    fn only_the_flow_that_heard_nothing_is_joined_again() {
        let t0 = Instant::now();
        let mut watch = JoinWatch::new(4, [0, 1], t0);
        let mut rejoined = Vec::new();

        // Nothing is looked at before a second has passed.
        assert!(!watch.any_due(t0 + Duration::from_millis(500)));

        // Slot 0 has received; slot 1 has not.
        let one = t0 + NOTHING_AFTER_JOIN;
        assert!(watch.any_due(one));
        watch.look(
            one,
            |slot| slot == 0,
            |slot| {
                rejoined.push(slot);
                true
            },
        );
        assert_eq!(rejoined, [1]);

        // Slot 0 is gone for good; slot 1 is next due two seconds later.
        assert!(!watch.any_due(one + Duration::from_millis(1_999)));
        assert!(watch.any_due(one + Duration::from_secs(2)));

        // A flow joining later is followed from its own join.
        let late = one + Duration::from_millis(500);
        watch.joined(2, late);
        rejoined.clear();
        watch.look(
            late + NOTHING_AFTER_JOIN,
            |_| false,
            |slot| {
                rejoined.push(slot);
                true
            },
        );
        assert_eq!(rejoined, [2], "slot 1 is not due yet; slot 2 is");

        // Once everything has received, nothing is ever due again.
        watch.look(one + Duration::from_secs(60), |_| true, |_| true);
        assert!(!watch.any_due(one + Duration::from_secs(3_600)));

        // A slot past the watch's size is ignored, not a panic.
        watch.joined(9, t0);
        assert!(!watch.any_due(one + Duration::from_secs(3_600)));
    }

    /// A flow that leaves before its second is up is never re-joined.
    #[test]
    fn a_flow_that_left_is_not_joined_again() {
        let t0 = Instant::now();
        let mut watch = JoinWatch::new(2, [0], t0);
        watch.left(0);
        let mut rejoined = false;
        watch.look(
            t0 + Duration::from_secs(5),
            |_| false,
            |_| {
                rejoined = true;
                true
            },
        );
        assert!(!rejoined);
        assert!(!watch.any_due(t0 + Duration::from_secs(60)));
    }

    /// A fresh re-join leaves the membership held, where a plain join of a
    /// held membership would have done nothing at all.
    #[test]
    fn a_fresh_rejoin_leaves_the_membership_held() {
        let Some(loopback) = multicast_loopback() else {
            eprintln!("SKIP: this host's loopback interface does not carry multicast");
            return;
        };
        let address = loopback.primary_ipv4().expect("an address");
        let group = Ipv4Addr::new(239, 100, 50, 50);
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .expect("bind a membership socket");
        SockRef::from(&socket)
            .join_multicast_v4(&group, &address)
            .expect("the first join");

        rejoin_afresh(&socket, group, &[], address).expect("leave and join again");
        assert!(
            !rejoin_group(&socket, group, &[], address).expect("rejoin"),
            "the membership is held after a fresh re-join"
        );

        // And from no membership at all, which is what it is for.
        SockRef::from(&socket)
            .leave_multicast_v4(&group, &address)
            .expect("drop the membership");
        rejoin_afresh(&socket, group, &[], address).expect("join from nothing");
        assert!(!rejoin_group(&socket, group, &[], address).expect("rejoin"));
    }

    /// An interface that reappears in the list before it has an address
    /// is not yet somewhere a group can be joined, so the watch keeps
    /// waiting instead of reporting a recovery it did not make.
    ///
    /// The middle of a replug (R-28's "configured but no address" arriving
    /// by another road): the link comes up a moment before DHCP answers.
    #[test]
    fn an_interface_that_comes_back_without_an_address_is_still_gone() {
        let present = fake("en9", 12, vec![Ipv4Addr::new(10, 0, 0, 100)]);
        let (source, list) = scripted(vec![present.clone()]);
        let start = Instant::now();
        let mut watch = LinkWatch::new(&[target(&present)], source, start);
        let link = watch.link_for("en9").expect("watched");

        let gone = start + QUIET_BEFORE_WATCHING + CHECK_INTERVAL;
        list.lock().unwrap().clear();
        assert!(watch.check(gone).is_empty());
        assert_eq!(link.snapshot().state, RxLinkState::Gone);
        assert_eq!(link.snapshot().departures, 1);

        // Back, with a new kernel index the way a replugged adapter is,
        // but nothing to join on yet.
        *list.lock().unwrap() = vec![fake("en9", 31, Vec::new())];
        assert!(watch.check(gone + CHECK_INTERVAL).is_empty());
        let waiting = link.snapshot();
        assert_eq!(waiting.state, RxLinkState::Gone);
        assert_eq!(waiting.departures, 1, "one departure, not two");
        assert_eq!(waiting.rejoins, 0);

        // Now the address arrives.
        *list.lock().unwrap() = vec![fake("en9", 31, vec![Ipv4Addr::new(10, 0, 0, 101)])];
        let returned = watch.check(gone + CHECK_INTERVAL * 2);
        assert_eq!(returned.len(), 1);
        assert_eq!(returned[0].address, Ipv4Addr::new(10, 0, 0, 101));
        assert_eq!(returned[0].index, 31);
    }

    /// The watch costs nothing while packets are arriving: a round that
    /// saw traffic resets the clock, so the interface list is never read.
    #[test]
    fn a_flow_that_is_delivering_is_never_checked() {
        let present = fake("en9", 12, vec![Ipv4Addr::new(10, 0, 0, 100)]);
        let (source, list) = scripted(vec![present.clone()]);
        let start = Instant::now();
        let mut watch = LinkWatch::new(&[target(&present)], source, start);
        let link = watch.link_for("en9").expect("watched");

        list.lock().unwrap().clear();
        for round in 1..=10u32 {
            watch.saw_traffic();
            assert!(watch
                .check(start + QUIET_BEFORE_WATCHING * round + CHECK_INTERVAL)
                .is_empty());
        }
        assert_eq!(
            link.snapshot().state,
            RxLinkState::Present,
            "an interface delivering packets was never looked up"
        );
    }

    /// A failed recovery leaves the interface away and says so, rather
    /// than reporting a rejoin that did not happen.
    #[test]
    fn a_recovery_that_failed_is_not_a_rejoin() {
        let present = fake("en9", 12, vec![Ipv4Addr::new(10, 0, 0, 100)]);
        let (source, list) = scripted(vec![present.clone()]);
        let start = Instant::now();
        let mut watch = LinkWatch::new(&[target(&present)], source, start);
        let link = watch.link_for("en9").expect("watched");

        list.lock().unwrap().clear();
        let gone = start + QUIET_BEFORE_WATCHING + CHECK_INTERVAL;
        watch.check(gone);
        *list.lock().unwrap() = vec![fake("en9", 31, vec![Ipv4Addr::new(10, 0, 0, 101)])];
        let returned = watch.check(gone + CHECK_INTERVAL);
        assert_eq!(returned.len(), 1);

        watch.failed(&returned[0]);
        let after = link.snapshot();
        assert_eq!(after.state, RxLinkState::Gone);
        assert_eq!(after.failures, 1);
        assert_eq!(after.rejoins, 0);
        assert_eq!(after.address, None);

        // And it is offered again on the next check rather than forgotten.
        assert_eq!(watch.check(gone + CHECK_INTERVAL * 2).len(), 1);
    }

    /// The one line the viewer's no-signal card puts up, in each of the
    /// three states it can be in.
    #[test]
    fn the_card_line_says_which_of_the_three_things_happened() {
        let base = RxLinkSnapshot {
            interface: "en5".into(),
            state: RxLinkState::Present,
            address: Some(Ipv4Addr::new(10, 0, 0, 100)),
            departures: 0,
            rejoins: 0,
            failures: 0,
            membership_survived: None,
        };
        assert_eq!(base.note(), None, "a healthy interface says nothing");

        let gone = RxLinkSnapshot {
            state: RxLinkState::Gone,
            address: None,
            departures: 1,
            ..base.clone()
        };
        let text = gone.note().expect("a line");
        assert!(text.contains("en5"), "{text}");
        assert!(text.contains("not on this machine"), "{text}");

        let restored = RxLinkSnapshot {
            state: RxLinkState::Rejoined,
            departures: 1,
            rejoins: 1,
            membership_survived: Some(false),
            ..base.clone()
        };
        let text = restored.note().expect("a line");
        assert!(text.contains("came back as 10.0.0.100"), "{text}");
        assert!(text.contains("joined it again"), "{text}");

        let reattached = RxLinkSnapshot {
            state: RxLinkState::Rejoined,
            membership_survived: Some(true),
            ..base
        };
        let text = reattached.note().expect("a line");
        assert!(text.contains("re-attached"), "{text}");
    }
}
