//! The Test Pattern Senders as **standing** NMOS senders: sources a
//! controller can find on this machine and switch on, whether or not
//! anybody has opened the page.
//!
//! The owner, at the bench (2026-08-30): *"why do i have to click start
//! sending? shouldnt a patch event start a source sending as soon as its
//! needed?"* — asked about a third-party box, but the same question lands
//! on us. A LunaLux sender that only exists while a person is holding the
//! Start button is a source nobody else can route from.
//!
//! So this machine declares its senders up front, under keys that survive
//! restarts, and both doors drive each of them:
//!
//! - a controller PATCHing `master_enable: true` over IS-05 starts that
//!   row's pattern generator (`lunalux-pattern`) with that row's
//!   configured group and a default picture, and stops it on disable;
//! - the page's own Start button starts it with whatever the operator
//!   picked and tells the node it is sending.
//!
//! One sender per row either way, because two would be a lie about how
//! many streams this machine has.
//!
//! # How many, and what they are called
//!
//! Whatever the operator said, and whatever they called them. `[sender]
//! rows` is one comma-separated scalar of row names (ADR 0024) — exactly
//! the shape `[viewer] slots` had for the receiving side, the count being
//! how many names are written. Each row sends on its **own multicast
//! group**, chosen when the row is added and kept with it
//! ([`crate::row_groups`], ADR 0037) — so two rows cannot land on one
//! address and interleave their packets.
//!
//! G-02 compiled the number in at two and deliberately wrote nothing
//! against it; this is the day it reads the list from `Config` instead.
//! The default list is `Pattern 1, Pattern 2`, which is what G-02 shipped,
//! so an existing machine upgrades and notices nothing.
//!
//! # Three names for one row, and which is which
//!
//! The same three a viewer slot had (M6-08, until V-06 moved viewer windows
//! into LunaLux Viewer), for the same reasons, in the other direction:
//!
//! | | Example | Who reads it |
//! |---|---|---|
//! | **name** | `Bars` | the operator, in Settings and on this machine's own page |
//! | **key** | `pattern:Bars` | nobody — it is what the node's identity file remembers the row's UUID against |
//! | **label** | `Rack 3 Mac · Bars` | a controller on another machine, in a flat list of every source on the network |
//!
//! **The key is the name**, which is the whole of ADR 0024 §2: a name is
//! what keeps a UUID across a restart. Keep the name and a controller's
//! saved route survives; rename the row and it is a *different source*,
//! exactly as renaming a viewer slot made a different destination. That
//! is a property to be stated rather than apologised for — the alternative
//! is a row whose identity drifts silently when the list is reordered.
//!
//! The machine in front of the label is ADR 0024 §3, and it is the receive
//! side's rule applied here: `Pattern 1` on two LunaLux machines reads
//! identically in a controller's flat list, and the node label is already
//! the one place an operator says which machine this is. An unnamed
//! machine is called by its host name: `the-brain · Pattern 1`.
//!
//! ADR 0024 ratified `<machine>.<row>`; N-28 spells it `<machine> · <row>`,
//! the separator a stream's own name and every other LunaLux label use,
//! so a controller's list, a wall's UMD and Connections read alike.
//!
//! # The row that used to be called `pattern`
//!
//! G-02's keys were `pattern` and `pattern-2`, positional and compiled in.
//! Rekeying them on their names would renumber every sender on every
//! machine that already has one and break every saved route pointing at
//! it. So [`legacy_migrations`] moves those two ids onto the first two
//! *default* names once, on the first start after the upgrade, and the
//! identity file comes out the other side spelled the new way with no
//! orphans and no doubles.
//!
//! The mapping is against [`DEFAULT_SENDER_ROWS`] rather than against
//! whatever is configured now, deliberately: the file being migrated was
//! written by a release that had no `[sender]` table at all, so the two
//! rows it describes are the two default ones by construction. Reading
//! the current list here would let a machine that was renamed before its
//! first start hand row 1's identity to whatever now happens to sit in
//! position one.
//!
//! # The transport file before there is a stream
//!
//! A sender has to describe itself before a controller can route from it,
//! and these are declared before they have ever sent a packet. So the SDP
//! each is registered with is **generated from the same
//! [`SenderConfig`](lunalux_stream::SenderConfig) the real sender will
//! use** — that row's own group, this machine's address, the
//! default geometry — rather than invented here. It is a prediction, and
//! it is replaced by the stream's own transport file the moment
//! `lunalux-pattern` writes one ([`crate::demo`] re-registers under the
//! same key, and the node moves the sender's active document to follow the
//! wire).
//!
//! This deliberately amends M6-04's "senders are not controller-stageable"
//! — see that crate's `is05` docs for why the reason survives the change.

use std::net::Ipv4Addr;

use lunalux_config::{Config, DEFAULT_SENDER_ROWS, STREAM_NAME_SEPARATOR};
use lunalux_net::InterfaceSelector;
use lunalux_nmos_node::{Identity, Node, SenderRegistration};
use lunalux_stream::SenderConfig;
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::demo::{DemoRequest, PatternRequest};
use crate::row_groups::RowGroups;

/// What a row's identity is filed under, and the prefix that tells this
/// machine's pattern rows apart from any other kind of sender a later
/// feature registers on the same node.
///
/// The colon and the word are the viewer slots' old `viewer:` convention, and
/// the word is the one the old positional keys already used, so a line in
/// the identity file still reads as the same family of thing it did
/// before.
const KEY_PREFIX: &str = "pattern:";

/// The key this machine's *first* pattern sender was known by before ADR
/// 0024, back when there was only one of them. Kept only so
/// [`legacy_migrations`] can find it; nothing mints it any more.
const LEGACY_KEY: &str = "pattern";

/// The parts of the identity file one sender occupies. A rekeying has to
/// move all three or the file describes a sender whose flow has a
/// different name — see `lunalux_nmos_node::registry::register_sender`,
/// which is where these spellings come from.
const IDENTITY_FAMILIES: [&str; 3] = ["sender:", "source:", "flow:"];

/// One of the sources this machine offers, in all three of its names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Where this row sits in the operator's list: the index the page's
    /// API speaks in.
    pub index: usize,
    /// What the operator called it: `Bars`.
    pub name: String,
    /// The node resource key, which is also the line in the identity file
    /// that remembers this row's UUID.
    pub key: String,
    /// What a controller elsewhere sees: `Rack 3 Mac · Bars`.
    pub label: String,
    /// What the stream calls itself — its SDP's `s=` — and so what a
    /// multiviewer tile showing it says: `the-brain · Bars` (MV-09, ADR
    /// 0033 §5). The machine is the node label when one was given and the
    /// host name when not — since N-28 the same words as `label`, which
    /// is the name a controller lists.
    pub stream: String,
}

impl Row {
    /// What this row's sound is filed under on the node, while it has one
    /// (P-10). Its own prefix, not [`KEY_PREFIX`]: a row's sound is not a
    /// row, and nothing may ever start one as if it were
    /// ([`name_of_key`]).
    pub fn sound_key(&self) -> String {
        format!("{SOUND_KEY_PREFIX}{}", self.name)
    }

    /// What a controller calls this row's sound: `Rack 3 Mac · Bars/Audio`,
    /// the way a converter's is `SDI 1/Audio`.
    pub fn sound_label(&self) -> String {
        format!("{}/Audio", self.label)
    }
}

/// The prefix a row's sound sender's key carries (P-10).
const SOUND_KEY_PREFIX: &str = "pattern-sound:";

/// The rows this machine offers, in the order the operator listed them.
///
/// `machine` is the node's label, passed in rather than read from `config`
/// because the node binds its own name at startup and does not follow a
/// later settings change, so a row must not quietly re-qualify itself
/// against a machine name nothing else is using yet.
pub fn declared(config: &Config, machine: &str) -> Vec<Row> {
    config
        .sender_rows()
        .into_iter()
        .enumerate()
        .map(|(index, name)| Row {
            index,
            key: key_for(&name),
            label: label_for(machine, &name),
            stream: config.stream_name(&name),
            name,
        })
        .collect()
}

/// The resource key a row of this name is remembered under.
pub fn key_for(name: &str) -> String {
    format!("{KEY_PREFIX}{name}")
}

/// The name back out of a key, for turning an IS-05 change into something
/// to say to the operator whose page says `Bars`, not `pattern:Bars`.
///
/// `None` for a key this module did not write — a sender some later
/// feature registers on the same node is not a pattern row and must never
/// be started as one.
pub fn name_of_key(key: &str) -> Option<&str> {
    key.strip_prefix(KEY_PREFIX)
}

/// Which of this machine's rows a node resource key belongs to.
///
/// [`name_of_key`] says whether a key is one of ours at all; this says
/// whether it is one we are *currently offering*, which is the question a
/// controller's enable has to answer before it starts anything. A key for
/// a row the operator has since deleted is not a row.
pub fn row_of_key<'a>(rows: &'a [Row], key: &str) -> Option<&'a Row> {
    rows.iter().find(|row| row.key == key)
}

/// What a controller elsewhere calls this machine's row `name`: the
/// machine first, `the-brain · Pattern 1` (N-28) — the spelling every
/// LunaLux label and stream name shares.
pub fn label_for(machine: &str, name: &str) -> String {
    format!("{machine}{STREAM_NAME_SEPARATOR}{name}")
}

/// Moving G-02's positional keys onto ADR 0024's named ones: the whole
/// mapping, as pairs `lunalux_nmos_node::Identity::migrate_keys` takes.
///
/// `pattern` and `pattern-2` — every key G-02 ever wrote, since it shipped
/// with two rows — become the keys of the first two [`DEFAULT_SENDER_ROWS`],
/// each in all three of the [`IDENTITY_FAMILIES`] a sender occupies. See
/// the module docs for why the mapping is against the defaults rather than
/// against the configured list.
pub fn legacy_migrations() -> Vec<(String, String)> {
    let mut moves = Vec::new();
    for (index, name) in DEFAULT_SENDER_ROWS.iter().enumerate() {
        let legacy = match index {
            0 => LEGACY_KEY.to_string(),
            n => format!("{LEGACY_KEY}-{}", n + 1),
        };
        let current = key_for(name);
        for family in IDENTITY_FAMILIES {
            moves.push((format!("{family}{legacy}"), format!("{family}{current}")));
        }
    }
    moves
}

/// Rekeys this machine's identity file in place, before its node reads it.
///
/// Safe on every start and cheap when there is nothing to do, which is the
/// ordinary case on every machine that never ran G-02's release. Returns
/// how many ids moved.
pub fn migrate_identity(identity: &mut Identity) -> usize {
    identity.migrate_keys(&legacy_migrations())
}

/// The picture a controller gets when it switches a sender on without
/// anybody having chosen one — 1080p60 colour bars, this project's default
/// everywhere else it has a default.
const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;
const DEFAULT_RATE: u32 = 60;

/// What a controller's `master_enable: true` starts on row `index`.
///
/// The Test Pattern Sender panel's path minus the box-patch (M6-07): an empty `channel`
/// means no third-party receiver is patched, which is right — the
/// controller has already decided where this stream is going, and patching
/// a box behind its back would be this machine routing on its own account.
///
/// No destination: the row's own group, matching what the row's
/// registration promised a controller it would send on.
pub fn request() -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Bars { level: 100 },
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        rate: DEFAULT_RATE,
        moving: false,
        destination: None,
        use_anyway: false,
        channel: String::new(),
        watch: false,
        // A controller asked for this machine's pattern, not for an
        // experiment: the default budget is the one every MTU on the
        // network can carry.
        large_packets: false,
        // A controller asked for this machine's pattern; sound is the
        // operator's choice on the page, and nobody made it.
        tone: None,
    }
}

/// The group row `index` sent on before N-29: group `index` of this
/// machine's block, or the block's first when the block was shorter than
/// the row list. Only what [`crate::row_groups`]'s one-time move gives a
/// row that has no group yet; a row's group is its own after that.
pub fn legacy_destination(config: &Config, index: usize) -> std::net::SocketAddrV4 {
    config
        .send
        .groups
        .socket(index as u32)
        .unwrap_or_else(|| config.send_destination(None))
}

/// One of the senders this machine offers, described before it is sending.
///
/// `Err` is a configuration this machine could not send at all — no group,
/// or a geometry `lunalux-stream` declines — which is worth saying rather
/// than advertising a sender that could never start.
pub fn registration(
    config: &Config,
    node: &Node,
    row: &Row,
    destination: std::net::SocketAddrV4,
) -> Result<SenderRegistration, String> {
    let interface = config.interface(None);
    let found = interface
        .as_deref()
        .and_then(|name| lunalux_net::find_interface(name).ok().flatten());
    let origin = found
        .as_ref()
        .and_then(|interface| interface.primary_ipv4())
        .unwrap_or(Ipv4Addr::UNSPECIFIED);

    let mut sender = SenderConfig::new(
        destination,
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        lunalux_sdp::model::Rational::new(DEFAULT_RATE, 1),
    )
    .map_err(|e| e.to_string())?
    // The stream's own name carries the machine (MV-09): a multiviewer
    // shows a routed tile by its `s=`, and on a wall with two machines'
    // `Pattern 1` on it, an unqualified name is two identical tiles. The
    // running `lunalux-pattern` is started with the same `--name`
    // (`demo::pattern_args`), so the predicted file and the real one agree.
    .with_name(&row.stream)
    .with_ttl(config.send_ttl(None))
    .with_local_mac(found.as_ref().and_then(|interface| interface.mac));
    if let Some(name) = interface {
        sender = sender.with_interface(InterfaceSelector::Name(name));
    }

    // The clock this machine's real sender will declare, asked of the same
    // clock it will use — a predicted SDP that guessed at `ts-refclk`
    // would be a claim about timing, which is the one thing this project
    // does not guess at.
    //
    // UI-04 closes what PTP-02 left open here. A row follows this machine's
    // clock setting (`demo.rs` launches `lunalux-pattern --ptp` exactly
    // when Settings says PTP), and the follower lives in the machine's node
    // service now (ADR 0030), so this process *can* name the grandmaster:
    // it reads the same shared clock the pattern will send on, and says
    // what that clock says — locked to a named grandmaster, or honestly
    // free-running while it is still acquiring. It never claims a lock the
    // clock does not have (the OBS-FIX-03 bug, ADR 0027 §5). This is still
    // a prediction; the running stream's own file replaces it.
    let clock = row_clock(config);
    Ok(SenderRegistration {
        key: row.key.clone(),
        label: row.label.clone(),
        description: format!(
            "LunaLux test pattern from this machine, on {destination} — \
             {DEFAULT_WIDTH}x{DEFAULT_HEIGHT}@{DEFAULT_RATE} unless started from the page"
        ),
        sdp: sender.to_sdp_string(origin, &clock),
        interface_bindings: node.interface_names(),
        // The whole point: a controller may start and stop these.
        controllable: true,
    })
}

/// The clock a row started now would declare: this machine's PTP clock
/// when the clock setting is PTP and its shared clock can be read, and the
/// system clock otherwise — which is also what a row whose PTP clock
/// cannot be read would be refused down to, since `lunalux-pattern --ptp`
/// will not send on a clock nobody is keeping.
fn row_clock(config: &Config) -> lunalux_timebase::ClockQuality {
    if config.ptp.enabled {
        if let Ok(clock) = lunalux_ptp_clock::HostClock::open() {
            if clock.read().is_ok() {
                return clock.timebase().quality();
            }
        }
    }
    SystemTimeBase::new().quality()
}

/// Declares this machine's pattern senders on its node.
///
/// Idempotent, like every other registration here, so it is safe on every
/// launch and again after every Save. A sender that is currently sending
/// keeps sending; only its description follows the new settings.
///
/// A failure is reported and nothing else: a bench that cannot advertise a
/// pattern sender is still a bench, and every manual path still works.
/// Reported per row, too — one row with an impossible group must not take
/// the others off the network with it.
pub fn declare(node: &Node, config: &Config, machine: &str, groups: &RowGroups) {
    let rows = declared(config, machine);

    // Anything this node is advertising as a pattern row that the operator
    // has not named goes, so the machine offers exactly what they asked
    // for and no more. Its identity stays in the state file, so naming it
    // again brings back the same resource.
    let wanted: Vec<&str> = rows.iter().map(|row| row.key.as_str()).collect();
    for state in node.sender_states() {
        let ours = name_of_key(&state.key).is_some();
        if ours && !wanted.contains(&state.key.as_str()) {
            node.remove_sender(&state.key);
        }
    }

    for row in rows {
        let group = groups.group_of(config, &row.name, row.index);
        match registration(config, node, &row, group) {
            Ok(registration) => {
                if let Err(e) = node.register_sender(&registration) {
                    eprintln!("lunalux-bench: cannot offer {}: {e}", row.label);
                }
            }
            Err(problem) => {
                eprintln!("lunalux-bench: cannot offer {}: {problem}", row.label);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_node::{Identity, NodeConfig, STATE_FILE_NAME};

    fn node() -> Node {
        Node::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "127.0.0.1".into(),
                port: 7811,
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        )
    }

    /// A scratch directory of this test's own, so tests never share state.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-pattern-sender-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// MV-09: the stream names its machine, so a wall showing two
    /// machines' `Pattern 1` shows two different names — and since N-28
    /// the controller's label says it the same way.
    #[test]
    fn a_rows_stream_is_named_for_its_machine() {
        let mut config = Config::default();
        config.node.label = "the-brain".into();
        let rows = declared(&config, "the-brain");
        assert_eq!(rows[0].stream, "the-brain · Pattern 1");
        assert_eq!(rows[0].label, "the-brain · Pattern 1", "host first");
        assert_eq!(rows[0].sound_label(), "the-brain · Pattern 1/Audio");
        let registration = registration(&config, &node(), &rows[0], legacy_destination(&config, 0))
            .expect("the default settings can send");
        let parsed = lunalux_sdp::parse(&registration.sdp).expect("a readable transport file");
        assert_eq!(parsed.description.session_name, "the-brain · Pattern 1");
    }

    /// A controller has to be able to read what a sender will put on the
    /// wire before it has put anything there — that is what makes routing
    /// from it one gesture.
    #[test]
    fn a_sender_that_is_not_sending_yet_still_says_what_it_will_send() {
        let config = Config::default();
        let rows = declared(&config, "Test Mac");
        let registration = registration(&config, &node(), &rows[0], legacy_destination(&config, 0))
            .expect("the default settings can send");
        assert_eq!(registration.key, "pattern:Pattern 1");
        assert_eq!(registration.label, "Test Mac · Pattern 1");
        assert!(registration.controllable);

        let parsed = lunalux_sdp::parse(&registration.sdp).expect("a readable transport file");
        let video = parsed
            .description
            .media
            .iter()
            .find(|media| media.media_type == lunalux_sdp::model::MediaType::Video)
            .expect("it describes video");
        let format = video.video_format.as_ref().expect("with a declared format");
        assert_eq!(
            (format.width, format.height),
            (DEFAULT_WIDTH, DEFAULT_HEIGHT)
        );
        let destination = config.send_destination(None);
        assert_eq!(video.port, destination.port());
        assert_eq!(
            video.connection.as_ref().map(|c| c.address.as_str()),
            Some(destination.ip().to_string().as_str()),
            "it declares the group this machine is configured to send on"
        );
    }

    /// The default machine is G-02's machine: two rows, the same two
    /// names, so an install that upgrades into ADR 0024 sees no change it
    /// did not ask for. The one thing that *does* change is the machine in
    /// front of the label, which is the point of ADR 0024 §3.
    #[test]
    fn a_fresh_install_offers_exactly_what_it_offered_before_only_qualified() {
        let config = Config::default();
        let rows = declared(&config, "Rack 3 Mac");
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Pattern 1", "Pattern 2"]
        );
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["Rack 3 Mac · Pattern 1", "Rack 3 Mac · Pattern 2"]
        );
    }

    /// The owner's ask — "configuring multiple test patterns from a
    /// generator" — at the level this file is responsible for: four named
    /// rows are four sources, four names, four addresses. G-02's
    /// two-senders proof, at N > 2.
    #[test]
    fn every_row_is_its_own_source_with_its_own_name_and_its_own_group() {
        let mut config = Config::default();
        config.sender.rows = vec![
            "Bars".into(),
            "Slate".into(),
            "Grid".into(),
            "Sync test".into(),
        ];
        let node = node();
        let rows = declared(&config, "Studio Mac");
        assert_eq!(rows.len(), 4);
        let registrations: Vec<_> = rows
            .iter()
            .map(|row| {
                registration(&config, &node, row, legacy_destination(&config, row.index))
                    .expect("the defaults can send")
            })
            .collect();

        let mut keys: Vec<&str> = registrations.iter().map(|r| r.key.as_str()).collect();
        let named = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), named, "two rows share a node resource key");

        let mut labels: Vec<&str> = registrations.iter().map(|r| r.label.as_str()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), named, "two rows are called the same thing");

        let addresses: Vec<String> = registrations
            .iter()
            .map(|r| {
                let parsed = lunalux_sdp::parse(&r.sdp).expect("a readable transport file");
                let video = parsed
                    .description
                    .media
                    .iter()
                    .find(|m| m.media_type == lunalux_sdp::model::MediaType::Video)
                    .expect("it describes video");
                format!(
                    "{}:{}",
                    video
                        .connection
                        .as_ref()
                        .map(|c| c.address.clone())
                        .unwrap_or_default(),
                    video.port
                )
            })
            .collect();
        let mut unique = addresses.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            named,
            "two rows advertise the same destination: {addresses:?}"
        );
    }

    /// Two machines with the same row list are still two sets of sources
    /// in a controller's flat list — the viewer slots' rule (ADR 0018)
    /// applied to the sending side by ADR 0024 §3.
    #[test]
    fn a_row_says_whose_it_is_and_which_it_is() {
        assert_eq!(
            label_for("Rack 3 Mac", "Pattern 1"),
            "Rack 3 Mac · Pattern 1"
        );
        assert_ne!(
            label_for("Rack 3 Mac", "Pattern 1"),
            label_for("Rack 4 Mac", "Pattern 1")
        );
    }

    /// An unnamed machine is still distinguishable: its rows lead with its
    /// host name (N-28), and "LunaLux" is in none of them.
    #[test]
    fn a_machine_nobody_named_still_qualifies_its_rows() {
        let config = Config::default();
        let machine = config.node_label("10.0.0.5");
        let rows = declared(&config, &machine);
        assert_eq!(
            rows.iter().map(|r| r.label.clone()).collect::<Vec<_>>(),
            [
                format!("{machine} · Pattern 1"),
                format!("{machine} · Pattern 2")
            ]
        );
        assert!(rows.iter().all(|r| !r.label.contains("LunaLux")));
    }

    /// Keys are what the identity file remembers UUIDs against, so the
    /// round trip has to be exact in both directions: a key read back as
    /// the wrong row starts the wrong generator.
    #[test]
    fn a_key_round_trips_to_the_name_the_operator_typed() {
        for name in ["Bars", "Pattern 1", "SDI 3/Ancillary", "pattern"] {
            assert_eq!(name_of_key(&key_for(name)), Some(name));
        }
        // Not everything on this node is a pattern row, and nothing else
        // may be started as one.
        assert_eq!(name_of_key("viewer:Left"), None);
        assert_eq!(name_of_key("patternish"), None);
        // Nor is G-02's own old spelling, which nothing mints any more:
        // a file still carrying it has not been migrated, and reading it
        // as a row would be reading an un-migrated id as a live one.
        assert_eq!(name_of_key("pattern"), None);
        assert_eq!(name_of_key("pattern-2"), None);
    }

    /// A key for a row the operator has since deleted is not a row, and a
    /// controller's enable on it must find nothing to start.
    #[test]
    fn only_the_rows_this_machine_currently_offers_answer_to_their_keys() {
        let mut config = Config::default();
        config.sender.rows = vec!["Bars".into(), "Grid".into()];
        let rows = declared(&config, "Studio Mac");

        assert_eq!(row_of_key(&rows, "pattern:Bars").map(|r| r.index), Some(0));
        assert_eq!(row_of_key(&rows, "pattern:Grid").map(|r| r.index), Some(1));
        assert!(row_of_key(&rows, "pattern:Slate").is_none());
        assert!(row_of_key(&rows, "viewer:Bars").is_none());
    }

    /// A controller's enable starts a stream and patches nothing: where it
    /// goes is the controller's decision, already made. It names no group:
    /// the row starts on its own, the one its registration promised.
    #[test]
    fn a_controllers_enable_starts_a_stream_on_that_rows_group_and_patches_no_box() {
        let request = request();
        assert!(
            request.channel.is_empty(),
            "a controller-started pattern must not patch a box behind its back"
        );
        assert!(!request.watch);
        assert_eq!(request.destination, None);
    }

    /// N-29: a row registers on the group it carries, whatever its place
    /// in the list.
    #[test]
    fn a_row_is_offered_on_its_own_group() {
        let config = Config::default();
        let rows = declared(&config, "Studio Mac");
        let own: std::net::SocketAddrV4 = "239.21.155.9:5004".parse().unwrap();
        let registration = registration(&config, &node(), &rows[1], own).unwrap();
        assert!(
            registration.sdp.contains("c=IN IP4 239.21.155.9/"),
            "{}",
            registration.sdp
        );
    }

    /// The migration this brief exists to not skip: a machine that has
    /// been running G-02's release has `pattern`/`pattern-2` ids on file
    /// and controllers holding routes to them. After the upgrade those
    /// same UUIDs must be the first two default rows' — no new ids, no
    /// orphans, no doubles.
    #[test]
    fn g02s_positional_ids_come_through_attached_to_the_first_two_default_rows() {
        let path = scratch("migration").join(STATE_FILE_NAME);
        // A fixture identity file exactly as G-02's release left one: two
        // rows, three resources each, plus the node's own two.
        std::fs::write(
            &path,
            "node = 6ba7b810-9dad-41d1-80b4-00c04fd430c8\n\
             device = 6ba7b811-9dad-41d1-80b4-00c04fd430c8\n\
             sender:pattern = 11111111-1111-4111-8111-111111111111\n\
             source:pattern = 22222222-2222-4222-8222-222222222222\n\
             flow:pattern = 33333333-3333-4333-8333-333333333333\n\
             sender:pattern-2 = 44444444-4444-4444-8444-444444444444\n\
             source:pattern-2 = 55555555-5555-4555-8555-555555555555\n\
             flow:pattern-2 = 66666666-6666-4666-8666-666666666666\n",
        )
        .unwrap();

        let mut identity = Identity::open(&path);
        assert!(identity.warnings().is_empty(), "{:?}", identity.warnings());
        let before = identity.len();
        let moved = migrate_identity(&mut identity);
        assert_eq!(moved, 6, "two rows, three resources each");

        // The same UUIDs, now under the names — which is what makes a
        // controller's saved route still resolve.
        let reopened = Identity::open(&path);
        for (key, expected) in [
            (
                "sender:pattern:Pattern 1",
                "11111111-1111-4111-8111-111111111111",
            ),
            (
                "source:pattern:Pattern 1",
                "22222222-2222-4222-8222-222222222222",
            ),
            (
                "flow:pattern:Pattern 1",
                "33333333-3333-4333-8333-333333333333",
            ),
            (
                "sender:pattern:Pattern 2",
                "44444444-4444-4444-8444-444444444444",
            ),
            (
                "source:pattern:Pattern 2",
                "55555555-5555-4555-8555-555555555555",
            ),
            (
                "flow:pattern:Pattern 2",
                "66666666-6666-4666-8666-666666666666",
            ),
        ] {
            assert_eq!(
                reopened.peek(key).map(|id| id.to_string()).as_deref(),
                Some(expected),
                "{key} did not come through the migration"
            );
        }

        // No orphans: the old spellings are gone, and the file is exactly
        // as big as it was rather than twice as big.
        for key in [
            "sender:pattern",
            "source:pattern",
            "flow:pattern",
            "sender:pattern-2",
            "source:pattern-2",
            "flow:pattern-2",
        ] {
            assert_eq!(reopened.peek(key), None, "{key} was left behind");
        }
        assert_eq!(reopened.len(), before, "the migration doubled the file");
        // And the node's own identity is untouched — this machine is still
        // the same machine.
        assert_eq!(
            reopened.peek("node").map(|id| id.to_string()).as_deref(),
            Some("6ba7b810-9dad-41d1-80b4-00c04fd430c8")
        );
        std::fs::remove_file(&path).ok();
    }

    /// The ordinary case on every machine that never ran G-02's release,
    /// and on every start after the first: nothing to move, nothing moved.
    #[test]
    fn a_machine_with_nothing_to_migrate_is_left_alone() {
        let mut identity = Identity::in_memory();
        assert_eq!(migrate_identity(&mut identity), 0);

        // And migrating is idempotent: the second start finds the ids
        // already under their new names and leaves them there.
        let mut migrated = Identity::in_memory();
        let original = migrated.id_for("sender:pattern");
        assert_eq!(migrate_identity(&mut migrated), 1);
        assert_eq!(migrate_identity(&mut migrated), 0);
        assert_eq!(migrated.peek("sender:pattern:Pattern 1"), Some(original));
    }

    /// Renaming the *machine* re-labels every row and moves no identity —
    /// the N-03 rename semantics, on the sending side. The key is the row
    /// name, and the machine is not part of it.
    ///
    /// Renaming a *row* is the other case and is deliberately not this:
    /// ADR 0024 §2 keys a row on its name, so a renamed row is a new
    /// source, exactly as a renamed viewer slot is a new destination.
    #[test]
    fn renaming_the_machine_moves_every_label_and_no_identity() {
        let config = Config::default();
        let before = declared(&config, "Rack 3 Mac");
        let after = declared(&config, "Studio Mac");

        assert_ne!(
            before.iter().map(|r| &r.label).collect::<Vec<_>>(),
            after.iter().map(|r| &r.label).collect::<Vec<_>>(),
            "the label is what carries the machine's name"
        );
        assert_eq!(
            before.iter().map(|r| &r.key).collect::<Vec<_>>(),
            after.iter().map(|r| &r.key).collect::<Vec<_>>(),
            "and the key, which is the identity, is not"
        );

        // Proven through the identity file rather than only by inspection:
        // the same ids come back under both machine names.
        let mut identity = Identity::in_memory();
        let ids: Vec<_> = before.iter().map(|r| identity.id_for(&r.key)).collect();
        let again: Vec<_> = after.iter().map(|r| identity.id_for(&r.key)).collect();
        assert_eq!(ids, again);
    }
}
