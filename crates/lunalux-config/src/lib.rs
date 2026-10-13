//! Per-machine LunaLux settings: which interface, which device, which
//! multicast groups, where the registry is, where results go.
//!
//! Goal doc: `../lunalux-meta/goals/release-requirements.md` (R1). Before
//! this crate every one of those answers was a default compiled into a
//! tool — `10.0.0.2`, `8090`, `en5`, `239.10.10.x`, `fixtures/validation`
//! — which is fine for one bench and fatal for a second machine. Here they
//! are one typed document, written to the platform's normal location,
//! editable as a file *or* from LunaLux Bench's Settings page.
//!
//! # Precedence
//!
//! Four sources, in this order, and it is the same order everywhere:
//!
//! 1. **An explicit command-line flag** — a tool stays scriptable, and a
//!    flag always wins so a script never has to know what the file says.
//! 2. **The configuration file** — this machine's answer.
//! 3. **Discovery** — real interfaces are enumerated rather than assumed
//!    ([`Config::filled_from`]), which is what a first run writes into the
//!    file instead of inventing a value.
//! 4. **A built-in default** — and where there is no honest default (the
//!    address of a device we have never seen) there is none: the setting
//!    is empty and the tool says what is missing.
//!
//! The rule lives in one place per setting — the resolver methods on
//! [`Config`] ([`Config::interface`], [`Config::device_endpoint`], …) —
//! rather than being re-derived in each tool's `main`.
//!
//! ```
//! use lunalux_config::Config;
//!
//! let mut config = Config::default();
//! config.network.interface = Some("en7".into());
//!
//! // The file's answer, when the caller passed no flag.
//! assert_eq!(config.interface(None).as_deref(), Some("en7"));
//! // An explicit flag wins.
//! assert_eq!(config.interface(Some("en0")).as_deref(), Some("en0"));
//! ```
//!
//! # Where the file lives
//!
//! | Platform | Path |
//! |----------|------|
//! | macOS | `~/Library/Application Support/LunaLux/config.toml` |
//! | Linux and other Unix | `$XDG_CONFIG_HOME/lunalux/config.toml`, else `~/.config/lunalux/config.toml` |
//!
//! `$LUNALUX_CONFIG` overrides both, and `--config <PATH>` overrides that.
//!
//! # Tests must not read a developer's settings
//!
//! Nothing in this crate reads the platform path unless a caller asks for
//! it by calling [`Config::open`] or [`Config::open_or_create`], and no
//! test here calls either: tests build a [`Config`] in code, parse a TOML
//! string, or pass a path inside a temporary directory. Tools take a
//! `&Config` rather than fetching one, so a tool's tests do the same. That
//! is the whole guarantee — a machine with an unusual `config.toml` cannot
//! change what `cargo test` does.

pub mod error;
pub mod streams;
mod toml;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

use lunalux_net::{Interface, InterfaceSelector};

pub use error::ConfigError;
pub use streams::{SavedStream, StreamLibrary};
pub use toml::TomlError;

use toml::{Document, Value, Writer};

/// The schema version written into the file, so a later LunaLux can tell
/// which shape it is reading.
pub const SCHEMA_VERSION: i64 = 1;

/// The environment variable that moves the settings file, for a machine
/// with several LunaLux configurations or a test that wants its own.
pub const CONFIG_ENV: &str = "LUNALUX_CONFIG";

/// The default port a LunaLux Bench server listens on.
pub const DEFAULT_BENCH_PORT: u16 = 7810;

/// The default port this machine's IS-04 Node API is served on.
///
/// One above [`DEFAULT_BENCH_PORT`], so the pair reads as one tool's two
/// ports. Like `device.port`'s 8090 this is a starting value rather than a
/// registered one — IS-04 assigns no port and every implementation picks
/// its own — which is exactly why it belongs in an editable file
/// (`interfaces/configuration.md`, ratified 2026-08-30) rather than in the
/// constant M6-02 had to ship it as.
pub const DEFAULT_NODE_PORT: u16 = 7811;

/// The default RTP port for both the send and receive group ranges.
///
/// 5004 is the conventional first port of an RTP/AVP session and what
/// every device this project has met uses out of the box.
pub const DEFAULT_RTP_PORT: u16 = 5004;

/// The first group of the default multicast ranges: `239.21.10.1`.
///
/// Three things had to be true at once, and the order they are weighed in
/// is the point.
///
/// **It must be correct multicast citizenship.** `239.0.0.0/8` is RFC
/// 2365's administratively scoped block: private, defined by the site that
/// uses it, and not routed off-site by a correctly configured network. A
/// default that leaks a video stream onto somebody else's link is not a
/// default this project ships.
///
/// **It must *read* as a multicast group to whoever glances at it.** R-01
/// first chose `239.255.0.1` — RFC 2365 IPv4 Local Scope, the smallest and
/// technically politest scope of all. The owner overruled it (2026-08-25)
/// on legibility, and was right to: an octet of `255` reads as *broadcast*
/// to anyone scanning a config or a switch table, and the Local Scope
/// range is not what a broadcast engineer recognises as "a multicast group
/// for video". Being unmistakable to a person beat being minimal in scope,
/// because the person is who has to trust it. `239.21.10.1` is mnemonic
/// for ST 2110 and shaped like every group address an operator has met.
///
/// **It must not be one bench's addresses.** Deliberately not the
/// `239.10.10.x` this project's own converter is configured for: a default
/// that happens to be the first machine's groups is how a second machine
/// ends up quietly colliding with it.
pub const DEFAULT_FIRST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 21, 10, 1);

/// The last group of a range that names only its first: `.254` of the
/// first group's third octet — `239.21.10.1` runs to `239.21.10.254`.
///
/// ADR 0037: `[send]` is the site's pool, not a machine's block of 16, so
/// a range without a `last_group` is as wide as one third octet. A file
/// written before N-29 has no `last_group`; its `group_count` was the
/// machine's block and is not read as the pool's width. Not `.255`: an
/// octet of 255 reads as broadcast at a glance (the owner, 2026-08-25 —
/// [`DEFAULT_FIRST_GROUP`]).
pub fn default_last_group(first: Ipv4Addr) -> Ipv4Addr {
    let [a, b, c, _] = first.octets();
    Ipv4Addr::new(a, b, c, 254).max(first)
}

/// The viewer slots a machine advertised when nobody had said otherwise.
///
/// **Read once since V-06** — see [`ViewerSettings`]. A list equal to this
/// one is treated as nobody's choice by that one-time move, because the
/// settings file writes it whether or not anyone chose it.
///
/// Two, named plainly, so a fresh install is routable the moment it is
/// installed: a controller on another machine sees somewhere to send
/// video without anyone having opened Settings first. Two rather than
/// four (M6-04's constant) because a machine should advertise what it
/// will actually be asked to show, and the operator adds the third and
/// fourth when they want a quad split.
pub const DEFAULT_VIEWER_SLOTS: [&str; 2] = ["Viewer 1", "Viewer 2"];

/// How many viewer slots one machine may declare.
///
/// Not a rendering limit — M4-14 showed three 1080p60 streams in one
/// window and the ceiling there is bandwidth, not slot count. This is a
/// limit on how much of a controller's flat receiver list one LunaLux
/// machine is allowed to fill by typo: a stray digit in a settings box
/// should be refused by name, not turn into hundreds of resources
/// everything on the network then has to page through. Sixteen covers a
/// 4x4 multiviewer, which is the largest layout anyone has asked for.
pub const MAX_VIEWER_SLOTS: usize = 16;

/// The Test Pattern Sender rows a machine offers when nobody has said
/// otherwise (ADR 0024).
///
/// Exactly what G-02 compiled in, so an existing machine that has never
/// opened Settings keeps the two senders it already had under the two
/// names it already used. The default is a zero-change upgrade on
/// purpose: the count only moves when an operator moves it.
pub const DEFAULT_SENDER_ROWS: [&str; 2] = ["Pattern 1", "Pattern 2"];

/// How many sender rows one machine may declare.
///
/// The same typo guard [`MAX_VIEWER_SLOTS`] is, for the same reason and
/// against the same flat controller list — and the same number, because a
/// machine's two lists are read side by side and a different ceiling on
/// each would be a rule nobody could remember. What actually limits rows
/// is this machine's encoder and its NIC, which is a measurement
/// (`goals/app-family.md`), not a constant.
pub const MAX_SENDER_ROWS: usize = 16;

/// What joins a machine to a stream's name in [`Config::stream_name`]:
/// `the-brain · Pattern 1`. A wall reads it back to know the host is
/// already in a name, so it is one constant rather than two spellings.
pub const STREAM_NAME_SEPARATOR: &str = " · ";

/// This machine's host name, without its domain — `prawnstar`, not
/// `prawnstar.localdomain` — or `None` when the system will not say.
///
/// `gethostname(3)` rather than a subprocess: a sender naming itself should
/// not fork, and std has no portable host name.
pub fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: `gethostname` writes at most `len` bytes into a buffer this
    // function owns, and the length passed is that buffer's.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return None;
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    let full = String::from_utf8_lossy(&buffer[..end]).to_string();
    short_host(&full)
}

/// A host name without its domain; `None` for one that is empty or a bare
/// address (an address is a worse name than none — the stream's own
/// address is already beside it where it matters).
fn short_host(full: &str) -> Option<String> {
    let full = full.trim();
    if full.is_empty() || full.parse::<Ipv4Addr>().is_ok() {
        return None;
    }
    let short = full.split('.').next().unwrap_or(full).trim();
    (!short.is_empty() && short != "localhost").then(|| short.to_string())
}

/// The character that separates names in either of the two name lists
/// this file holds — `[viewer] slots` and `[sender] rows`.
///
/// The configuration format is scalars only (`toml`'s module docs say why
/// there is no array type), and R-03's precedent — "when the schema wants
/// a collection of documents, store documents and put their location in
/// the config" — does not apply: these are short names, not documents.
/// One comma-separated scalar is the smallest honest shape, and it is one
/// an operator can read and edit in place.
const NAME_SEPARATOR: char = ',';

/// A run of consecutive multicast groups on one port.
///
/// For `[send]` it is the **site's pool** (ADR 0037): where a new sender's
/// suggested group comes from. A sender carries its own group once it has
/// one; the pool is never "this machine's groups", and there is no block
/// per machine. For `[receive]`, it is where a tool told nothing listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MulticastRange {
    /// The lowest group in the range.
    pub first_group: Ipv4Addr,
    /// The highest group in the range, counting it.
    pub last_group: Ipv4Addr,
    /// The UDP port every group in the range uses.
    pub port: u16,
}

impl MulticastRange {
    /// The `index`-th group, or `None` past the end of the range.
    pub fn nth(&self, index: u32) -> Option<Ipv4Addr> {
        let base = u32::from(self.first_group);
        let group = base.checked_add(index)?;
        (group <= u32::from(self.last_group)).then(|| Ipv4Addr::from(group))
    }

    /// Every group in the range, lowest first.
    pub fn groups(&self) -> impl Iterator<Item = Ipv4Addr> {
        (u32::from(self.first_group)..=u32::from(self.last_group)).map(Ipv4Addr::from)
    }

    /// The `index`-th group with the range's port, ready to send to or
    /// join.
    pub fn socket(&self, index: u32) -> Option<SocketAddrV4> {
        self.nth(index).map(|ip| SocketAddrV4::new(ip, self.port))
    }

    /// The first group and port — what a tool uses when it was given no
    /// destination of its own.
    pub fn first(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.first_group, self.port)
    }

    /// Whether `group` falls inside the range.
    pub fn contains(&self, group: Ipv4Addr) -> bool {
        (self.first_group..=self.last_group).contains(&group)
    }

    /// `239.21.10.1–239.21.10.255 port 5004`, for the Settings page and for
    /// a diagnostic.
    pub fn describe(&self) -> String {
        if self.last_group <= self.first_group {
            format!("{} port {}", self.first_group, self.port)
        } else {
            format!(
                "{}–{} port {}",
                self.first_group, self.last_group, self.port
            )
        }
    }
}

impl Default for MulticastRange {
    fn default() -> Self {
        Self {
            first_group: DEFAULT_FIRST_GROUP,
            last_group: default_last_group(DEFAULT_FIRST_GROUP),
            port: DEFAULT_RTP_PORT,
        }
    }
}

/// A run of multicast groups the site keeps for itself (ADR 0037): senders
/// that do not advertise over IS-04 — a plain multicast source, a box with
/// NMOS switched off — cannot be seen on the network, so their groups are
/// written down here, listed as in use, and never suggested.
///
/// Every port of every group in it: a group is one source, whatever ports
/// it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupSpan {
    /// The lowest group, counting it.
    pub first: Ipv4Addr,
    /// The highest group, counting it. Equal to `first` for one group.
    pub last: Ipv4Addr,
}

impl GroupSpan {
    /// Whether `group` is one of these.
    pub fn contains(&self, group: Ipv4Addr) -> bool {
        (self.first..=self.last).contains(&group)
    }
}

impl std::fmt::Display for GroupSpan {
    /// `239.10.10.7`, or `239.10.10.0-239.10.10.255` — the spelling
    /// [`parse_reserved_list`] reads back.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.first == self.last {
            write!(f, "{}", self.first)
        } else {
            write!(f, "{}-{}", self.first, self.last)
        }
    }
}

/// `[send] reserved` as typed: a comma-separated list of groups, each one
/// address (`239.10.10.7`), a range (`239.10.10.1-239.10.10.40`) or a
/// block (`239.10.10.0/24`). Empty is none. One scalar, the same shape as
/// the two name lists (see [`NAME_SEPARATOR`]).
pub fn parse_reserved_list(text: &str) -> Result<Vec<GroupSpan>, String> {
    let mut spans = Vec::new();
    for item in text.split(NAME_SEPARATOR) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let address = |text: &str| -> Result<Ipv4Addr, String> {
            let text = text.trim();
            let group: Ipv4Addr = text.parse().map_err(|_| {
                format!("\"{text}\" is not an address. Write a group like 239.10.10.1.")
            })?;
            if !group.is_multicast() {
                return Err(format!(
                    "{group} is not a multicast group (those run from 224.0.0.0 to 239.255.255.255)."
                ));
            }
            Ok(group)
        };
        let span = if let Some((first, last)) = item.split_once('-') {
            let (first, last) = (address(first)?, address(last)?);
            if last < first {
                return Err(format!(
                    "{item} runs backwards: write the lower group first."
                ));
            }
            GroupSpan { first, last }
        } else if let Some((base, bits)) = item.split_once('/') {
            let bits: u32 = bits
                .trim()
                .parse()
                .ok()
                .filter(|bits| (4..=32).contains(bits))
                .ok_or_else(|| format!("\"{item}\": a block is written like 239.10.10.0/24."))?;
            let base = u32::from(address(base)?);
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            GroupSpan {
                first: Ipv4Addr::from(base & mask),
                last: Ipv4Addr::from(base | !mask),
            }
        } else {
            let group = address(item)?;
            GroupSpan {
                first: group,
                last: group,
            }
        };
        spans.push(span);
    }
    Ok(spans)
}

/// Which interface LunaLux's media traffic uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkSettings {
    /// Kernel name (`en7`, `eth0`). `None` means nothing has chosen one
    /// and nothing could be discovered, which leaves sockets on
    /// [`InterfaceSelector::Default`] — the kernel's routing table, which
    /// on a multi-homed 2110 machine is rarely what was meant.
    pub interface: Option<String>,
}

/// The video device's control interface (NMOS IS-04/IS-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSettings {
    /// Hostname or IP. Empty when no device has been named — there is no
    /// honest default for the address of a box we have never seen.
    pub address: String,
    pub port: u16,
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self {
            address: String::new(),
            // No port is registered for an NMOS node API; 8090 is what the
            // converters this project has tested against serve it on, so
            // it is the value most likely to be right before anyone edits
            // it. It is a starting value in an editable file, not a
            // compiled-in assumption.
            port: 8090,
        }
    }
}

impl DeviceSettings {
    /// `10.1.2.3:8090`, or `None` when no address has been set.
    pub fn endpoint(&self) -> Option<String> {
        (!self.address.trim().is_empty()).then(|| format!("{}:{}", self.address.trim(), self.port))
    }
}

/// Where the NMOS registry is, for a plant that has one — and whether this
/// machine is the one hosting it.
///
/// The two halves are independent, which is ADR 0023's own wording and not
/// a convenience: a machine may host a registry while its node is told to
/// register with somebody else's. Reading [`serve`](Self::serve) as "and
/// therefore use it" would decide that for an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrySettings {
    /// Hostname or IP, or `None` for "there is no registry here" — the
    /// normal answer on a bench, where devices are talked to directly.
    pub address: Option<String>,
    pub port: u16,
    /// Whether this machine hosts the LunaLux registry (ADR 0023).
    ///
    /// **Off by default, and that is the decision rather than a
    /// convenience**: a bench that started a registry by itself would put
    /// a second one on every plant that already has one, which is the
    /// corner ADR 0021 exists to avoid.
    pub serve: bool,
    /// The port this machine serves its registry on, when it does.
    pub serve_port: u16,
}

impl Default for RegistrySettings {
    fn default() -> Self {
        Self {
            address: None,
            // The port the NMOS reference registry serves its
            // registration API on, and the one most deployments keep.
            port: 8235,
            serve: false,
            // The same number, and deliberately: a machine hosting the
            // registry everyone else is told to find should be found at
            // the port they would look at first. It is a separate key
            // because the two are separate facts, not because they should
            // usually differ.
            serve_port: 8235,
        }
    }
}

impl RegistrySettings {
    /// `registry.local:8235`, or `None` when no registry has been named.
    pub fn endpoint(&self) -> Option<String> {
        self.address
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|address| format!("{address}:{}", self.port))
    }

    /// The port to host a registry on, or `None` for a machine that hosts
    /// none.
    ///
    /// `flag` is the command line's stateless override
    /// (`lunalux-bench --registry-port`), and it **wins** — a flag is
    /// something somebody typed just now, and the file is what the machine
    /// was left set to. A flag can therefore host a registry on a machine
    /// whose settings say not to, which is what makes it useful for a
    /// one-off, and it cannot switch one *off*: there is nothing to type
    /// that means "no" (say `serve = false` and restart).
    pub fn serve_on(&self, flag: Option<u16>) -> Option<u16> {
        flag.or_else(|| self.serve.then_some(self.serve_port))
    }
}

/// This machine as an NMOS node: the IS-04 Node API LunaLux serves for
/// its own senders and receivers (ADR 0018 — one node per machine, hosted
/// by LunaLux Bench).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSettings {
    /// The port the Node API is served on.
    pub port: u16,
    /// What a controller's list calls this machine. Empty means the
    /// machine's host name — see [`Config::node_label`].
    pub label: String,
    /// The **NMOS link**: the interface this machine's node advertises on
    /// and serves IS-04/IS-05 from (ADR 0020).
    ///
    /// `None` is the default and means *the same interface as
    /// `network.interface`* — the stored form of the Settings dropdown's
    /// first option, "Same as the media network", and the likelier of the
    /// two normal cases at this scale. Naming an interface here is the
    /// other normal case: a large facility's out-of-band control LAN,
    /// where a controller talks to a device on one network about traffic
    /// that will never appear on it.
    ///
    /// What it is **not** is a way to say "everywhere". There is no such
    /// value: see [`Config::node_interface`].
    pub interface: Option<String>,
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_NODE_PORT,
            label: String::new(),
            interface: None,
        }
    }
}

/// This machine's PTP follower: whether it runs, where it listens, and
/// on which domain (ADR 0030 §5).
///
/// Machine tier (ADR 0017), and a **separately switchable subsystem**
/// exactly like NMOS — the owner's framing: "much like our NMOS stuff it
/// feels like PTP is a separately switchable portion of our toolset".
/// One follower per machine holds the lock continuously while this is on,
/// and every tool on the machine reads the clock it publishes instead of
/// running a follower of its own (ADR 0030 §1).
///
/// These are the only settings a follower needs. **BMCA selects the
/// grandmaster; the user does not** (ADR 0030 §5), so there is nothing
/// here to name one with — PTP-05's scanner is how a user discovers which
/// domain to ask for, not which clock to obey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtpSettings {
    /// The top-level switch. **Off is the shipped state**: a machine
    /// nobody has configured presents no PTP port to anybody's network.
    pub enabled: bool,
    /// The **PTP link**: which interface the follower listens and sends
    /// its Delay_Req on.
    ///
    /// `None` is the default and means *the same interface as
    /// `network.interface`* — the stored form of the Settings dropdown's
    /// "Same as the media network" and the usual answer at this scale.
    /// Naming another is the other normal case, and it is the same
    /// separation ADR 0020 makes for NMOS applied to time: a facility
    /// whose clock lives on its own VLAN is ordinary broadcast topology,
    /// not a fault.
    pub interface: Option<String>,
    /// The PTP domain.
    ///
    /// SMPTE ST 2059-2 gear commonly ships on 127 — the bench's
    /// converters do — but facilities vary, which is exactly why this is
    /// settable rather than compiled in.
    pub domain: u8,
}

impl Default for PtpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interface: None,
            domain: DEFAULT_PTP_DOMAIN,
        }
    }
}

/// The PTP domain a fresh install follows.
///
/// 127 is SMPTE ST 2059-2's default profile domain and what this
/// project's converters ship on (LX-01 saw their grandmaster on it). It
/// is a starting value rather than a rule — see [`PtpSettings::domain`].
pub const DEFAULT_PTP_DOMAIN: u8 = 127;

/// The destinations this machine offered: how many viewer slots there
/// were, and what each one was called.
///
/// **Read once, for V-06's migration, and no longer advertised.** LunaLux
/// Viewer is an application now: it creates, names and keeps its own
/// windows (`viewer.json` beside this file), and each window that exists
/// registers its own receiver through the node service. The engine reads
/// this list only to move an upgrading machine's slots into Viewer's
/// windows the first time it starts without a `viewer.json`
/// (`lunalux-bench`'s `viewer_app`), keeping their UUIDs and routes. The
/// key stays parseable — `interfaces/configuration.md` is STABLE — and is
/// still written, read and validated as it always was. What follows is the
/// M6-08 contract as it stood:
///
/// Machine tier (ADR 0017), and the one setting in this file that changes
/// **this machine's advertised identity** rather than how it behaves: the
/// node advertises exactly one IS-04 receiver per slot named here, no
/// more (ADR 0018 — a destination exists before anything is routed to it,
/// so a controller has somewhere to send video *before* a window is
/// open). Rename a slot and it becomes a different resource; keep the
/// name and its UUID survives restarts, so a controller's saved routes
/// stay valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerSettings {
    /// The slots, in the order they were written, which is the order the
    /// page lists them in. Empty is a real answer — a send-only machine
    /// that offers no destinations at all.
    pub slots: Vec<String>,
}

impl Default for ViewerSettings {
    fn default() -> Self {
        Self {
            slots: DEFAULT_VIEWER_SLOTS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl ViewerSettings {
    /// The slots as the settings file spells them: one comma-separated
    /// scalar (see [`NAME_SEPARATOR`]).
    pub fn to_setting(&self) -> String {
        self.slots.join(", ")
    }
}

/// The sources this machine offers: how many Test Pattern Sender rows
/// there are, and what each one is called (ADR 0024).
///
/// [`ViewerSettings`] in the other direction, deliberately to the letter —
/// machine tier (ADR 0017), one comma-separated scalar, the count is how
/// many names are written, and the node advertises exactly one IS-04
/// sender per row named here. Rename a row and it becomes a different
/// source; keep the name and its UUID survives restarts, so a
/// controller's saved routes stay valid.
///
/// Empty is a real answer — a receive-only machine that offers no test
/// patterns at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderSettings {
    /// The rows, in the order they were written, which is the order the
    /// page lists them in and the order they take their default groups
    /// in: row *n* defaults to group *n* of `send.groups`.
    pub rows: Vec<String>,
}

impl Default for SenderSettings {
    fn default() -> Self {
        Self {
            rows: DEFAULT_SENDER_ROWS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl SenderSettings {
    /// The rows as the settings file spells them: one comma-separated
    /// scalar (see [`NAME_SEPARATOR`]).
    pub fn to_setting(&self) -> String {
        self.rows.join(", ")
    }
}

/// One of the two name lists this file holds, and everything that differs
/// between them.
///
/// The parser below is shared rather than copied because the two lists are
/// the same shape by decision, not by coincidence: ADR 0024 chose
/// `[sender] rows` to be *exactly* `[viewer] slots` so that an operator who
/// has learned one has learned the other. Two parsers would be two chances
/// for that to stop being true.
///
/// What is not shared is the sentences. A refusal an operator reads has to
/// name the thing they were typing — "Slot 2 has no name" when they were
/// naming slots, "Row 2 has no name" when they were naming rows — and has
/// to say why *that* kind of name matters, which is a different sentence
/// for a destination than for a source. So the mechanism generalises and
/// the prose does not.
struct NameList {
    /// The noun, mid-sentence and lowercase: `slot`.
    noun: &'static str,
    /// The noun capitalised, for the start of a sentence: `Slot`.
    capitalised: &'static str,
    /// How many of them one machine may declare.
    max: usize,
    /// Why two of them may not share a name, finishing "Every {noun} needs
    /// its own name — ".
    duplicate_reason: &'static str,
    /// How to say there are too many, finishing "{n} {noun}s is more than
    /// one machine ".
    too_many_verb: &'static str,
}

impl NameList {
    const VIEWER_SLOTS: Self = Self {
        noun: "slot",
        capitalised: "Slot",
        max: MAX_VIEWER_SLOTS,
        duplicate_reason: "it is what a controller on another machine routes to.",
        too_many_verb: "advertises",
    };

    const SENDER_ROWS: Self = Self {
        noun: "row",
        capitalised: "Row",
        max: MAX_SENDER_ROWS,
        duplicate_reason: "it is what a controller on another machine routes from.",
        too_many_verb: "offers",
    };
}

/// Reads a slot list as it is written in the settings file or typed into
/// the Settings panel — `"Left, Right"` — refusing, by sentence, anything
/// that could not survive being a slot.
///
/// One parser for both doors on purpose: the panel and the file have to
/// agree about what a slot list is, and a second reading of the same
/// string is how they stop agreeing.
///
/// Four ways a list is refused, each for a concrete reason:
///
/// - **an empty name** (`"Left,,Right"`) — a slot nothing can be called
///   is one an operator cannot pick out of a list;
/// - **a duplicate** — two slots of one name would be one destination
///   wearing two labels, and the second would silently take the first's
///   identity;
/// - **`=`, `#` or a line break** — a slot name is half a line in the
///   node's identity file (`key = uuid`), and a name carrying those
///   characters would corrupt the file that remembers its UUID;
/// - **more than [`MAX_VIEWER_SLOTS`]**.
///
/// An entirely empty string is *not* an error: it means this machine
/// offers no destinations, which is a legitimate thing for a send-only
/// machine to say.
pub fn parse_slot_list(text: &str) -> Result<Vec<String>, String> {
    parse_name_list(text, &NameList::VIEWER_SLOTS)
}

/// [`parse_slot_list`] for `[sender] rows` (ADR 0024) — the same list in
/// the other direction, refused for the same four reasons and capped at
/// [`MAX_SENDER_ROWS`].
///
/// An empty string is again not an error: a machine that offers no test
/// pattern rows is a receive-only machine, which is a legitimate thing to
/// be.
pub fn parse_row_list(text: &str) -> Result<Vec<String>, String> {
    parse_name_list(text, &NameList::SENDER_ROWS)
}

fn parse_name_list(text: &str, kind: &NameList) -> Result<Vec<String>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = Vec::new();
    for (index, raw) in text.split(NAME_SEPARATOR).enumerate() {
        let name = raw.trim();
        if name.is_empty() {
            return Err(format!(
                "{} {} has no name. Separate {} names with commas, and give every one of \
                 them a name.",
                kind.capitalised,
                index + 1,
                kind.noun,
            ));
        }
        if name.contains(['=', '#', '\n', '\r']) {
            return Err(format!(
                "\"{name}\" cannot be a {} name: `=`, `#` and line breaks are not allowed, \
                 because a {}'s name is what LunaLux writes down to remember its identity \
                 across restarts.",
                kind.noun, kind.noun,
            ));
        }
        if names.iter().any(|existing| existing == name) {
            return Err(format!(
                "There is more than one {} called \"{name}\". Every {} needs its own name — {}",
                kind.noun, kind.noun, kind.duplicate_reason,
            ));
        }
        names.push(name.to_string());
    }
    if names.len() > kind.max {
        return Err(format!(
            "{} {}s is more than one machine {}: the most is {}.",
            names.len(),
            kind.noun,
            kind.too_many_verb,
            kind.max,
        ));
    }
    Ok(names)
}

/// How this machine's senders are given groups (ADR 0037).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendSettings {
    /// The site's pool: where a new sender's suggested group comes from.
    /// Each sender keeps its own group once it has one.
    pub groups: MulticastRange,
    /// Groups the site keeps for senders that do not advertise: listed as
    /// in use, never suggested.
    pub reserved: Vec<GroupSpan>,
    /// Multicast TTL for outgoing streams.
    pub ttl: u32,
}

impl SendSettings {
    /// `reserved` as the settings file spells it.
    pub fn reserved_setting(&self) -> String {
        self.reserved
            .iter()
            .map(GroupSpan::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The reserved span `group` falls in, if any.
    pub fn reserved_span(&self, group: Ipv4Addr) -> Option<GroupSpan> {
        self.reserved
            .iter()
            .copied()
            .find(|span| span.contains(group))
    }
}

impl Default for SendSettings {
    fn default() -> Self {
        Self {
            groups: MulticastRange::default(),
            reserved: Vec::new(),
            ttl: lunalux_net::DEFAULT_MULTICAST_TTL,
        }
    }
}

/// The groups and ports this machine expects to receive on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiveSettings {
    pub groups: MulticastRange,
}

/// Settings that belong to LunaLux Bench specifically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchSettings {
    /// The loopback port the web UI is served on.
    pub port: u16,
    /// Where run evidence is written.
    pub results: PathBuf,
    /// Whether Bench writes a run log (L-01).
    ///
    /// **Off by default, and off is the shipped state.** It is here rather
    /// than only in memory because R-01's rule is that an operator's
    /// choices about this machine survive a restart — a person who turned
    /// logging on to catch an intermittent fault should not have to
    /// remember to turn it on again tomorrow. Turning it on still opens a
    /// *new* file for each launch: one run, one file.
    pub logging: bool,
    /// The site token (ADR 0033 §4, N-12): the shared secret that lets
    /// another machine's LunaLux Settings reach this engine's page and
    /// `/api/v1`. Empty — the default — means no other machine may: the
    /// engine then answers every request that did not come over loopback
    /// with a refusal that says so. Loopback never needs it.
    pub site_token: String,
}

impl Default for BenchSettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_BENCH_PORT,
            results: PathBuf::new(),
            logging: false,
            site_token: String::new(),
        }
    }
}

/// Where this machine keeps the streams it has been told about by hand.
///
/// The manual-mode stand-in for what an NMOS registry answers for free:
/// until M6 there is nothing to *ask* what streams exist, so the ones an
/// operator has pasted in are written down here instead. See
/// [`streams`] for why they are a directory of `.sdp` files rather than a
/// table in this file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamSettings {
    /// The directory saved streams live in. Empty until discovery fills
    /// it, exactly like [`BenchSettings::results`].
    pub directory: PathBuf,
}

/// Everything a LunaLux install knows about the machine it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub network: NetworkSettings,
    pub device: DeviceSettings,
    pub registry: RegistrySettings,
    pub node: NodeSettings,
    pub ptp: PtpSettings,
    pub viewer: ViewerSettings,
    pub sender: SenderSettings,
    pub send: SendSettings,
    pub receive: ReceiveSettings,
    pub bench: BenchSettings,
    pub streams: StreamSettings,
}

/// A configuration and everything worth saying about where it came from.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    /// The file the settings came from, or would be written to.
    pub path: PathBuf,
    /// Settings in the file that this version of LunaLux does not know.
    /// Not an error — a file written by a newer LunaLux must still open —
    /// but worth showing rather than swallowing.
    pub warnings: Vec<String>,
    /// True when the file did not exist and defaults were used (and, for
    /// [`Config::open_or_create`], written).
    pub created: bool,
}

// ---------------------------------------------------------------- precedence

impl Config {
    /// The interface name to use: flag, then file. `None` leaves the
    /// choice to the kernel.
    pub fn interface(&self, flag: Option<&str>) -> Option<String> {
        flag.map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.network
                    .interface
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            })
    }

    /// [`Config::interface`] as the selector every socket in this project
    /// takes, so no tool has to spell the `Option` → selector step itself.
    pub fn interface_selector(&self, flag: Option<&str>) -> InterfaceSelector {
        match self.interface(flag) {
            Some(name) => InterfaceSelector::Name(name),
            None => InterfaceSelector::Default,
        }
    }

    /// The device's address and port: each half resolved on its own, so
    /// `--device-port` can be given without repeating the address.
    pub fn device_endpoint(&self, address: Option<&str>, port: Option<u16>) -> (String, u16) {
        let address = address
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.device.address.trim().to_string());
        (address, port.unwrap_or(self.device.port))
    }

    /// The registry endpoint, or `None` when neither flag nor file names
    /// one.
    pub fn registry_endpoint(&self, address: Option<&str>, port: Option<u16>) -> Option<String> {
        let port = port.unwrap_or(self.registry.port);
        address
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .or_else(|| self.registry.address.clone())
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .map(|address| format!("{address}:{port}"))
    }

    /// The port this machine's IS-04 Node API is served on.
    pub fn node_port(&self, flag: Option<u16>) -> u16 {
        flag.unwrap_or(self.node.port)
    }

    /// The interface NMOS runs on: `node.interface` when one is named,
    /// otherwise `network.interface`.
    ///
    /// `None` means neither names one, and that is **not** "every
    /// interface" — it is a machine with no NMOS link chosen, whose node
    /// does not come up (ADR 0020 §3). A node that fails to start is a
    /// better outcome than one that announces this machine's label, its
    /// API endpoint and its whole resource list onto the office Wi-Fi.
    ///
    /// Deliberately takes no flag: unlike the media interface there is no
    /// `--nmos-iface`, because the node's identity is settled at startup
    /// from the file a person can read (`interfaces/configuration.md`).
    ///
    /// ```
    /// use lunalux_config::Config;
    ///
    /// let mut config = Config::default();
    /// assert_eq!(config.node_interface(), None);
    ///
    /// // Unset follows the media network…
    /// config.network.interface = Some("en7".into());
    /// assert_eq!(config.node_interface().as_deref(), Some("en7"));
    ///
    /// // …and naming one is how control goes out of band.
    /// config.node.interface = Some("en0".into());
    /// assert_eq!(config.node_interface().as_deref(), Some("en0"));
    /// ```
    pub fn node_interface(&self) -> Option<String> {
        self.node
            .interface
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| self.interface(None))
    }

    /// Which interface the PTP follower listens on: the named PTP link,
    /// or the media network when none is named.
    ///
    /// The precedence rule in one place, like every other resolver here,
    /// so no tool re-derives "empty means the media NIC" and gets it
    /// subtly different. `None` means this machine has neither, which is
    /// the one state in which PTP cannot start at all.
    pub fn ptp_interface(&self, flag: Option<&str>) -> Option<String> {
        flag.map(str::to_string)
            .or_else(|| self.ptp.interface.clone())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| self.interface(None))
    }

    /// The name a controller shows for this machine's node.
    ///
    /// The operator's label when they have typed one, and otherwise the
    /// machine's own host name — `the-brain` (N-28). Every machine on a
    /// LunaLux network runs LunaLux, so the product's name identifies
    /// nothing, and in a controller's narrow column it pushed out the part
    /// that does (the owner, bench day 3: "lunalux is an application not a
    /// machine"). Lists show the address beside the name, never inside it.
    /// Only a machine that will not say its host name is called by
    /// `address`, which still tells two machines apart.
    pub fn node_label(&self, address: &str) -> String {
        let chosen = self.node.label.trim();
        if !chosen.is_empty() {
            return chosen.to_string();
        }
        host_name().unwrap_or_else(|| address.to_string())
    }

    /// What this machine is called in the name a stream carries (ADR 0033
    /// §5, MV-09): `the-brain` in `the-brain · Pattern 1`.
    ///
    /// The node label, when an operator has given one — that is already
    /// where they say which machine this is — and otherwise the machine's
    /// own host name without its domain. Only when the system will not say
    /// even that is it the generic `LunaLux`.
    ///
    /// The same name [`Config::node_label`] gives the node (N-28), so the
    /// words a wall burns into a picture and the name a controller lists
    /// are one name. They part only on a machine with no host name, where
    /// the node falls back to its address.
    pub fn host_label(&self) -> String {
        let chosen = self.node.label.trim();
        if !chosen.is_empty() {
            return chosen.to_string();
        }
        host_name().unwrap_or_else(|| "LunaLux".to_string())
    }

    /// The name a stream from this machine goes by when nobody named it
    /// (MV-09): `<host> · <thing>`, the spelling ADR 0033 §5 gives, so
    /// that two machines' `Pattern 1` are told apart at a glance on a wall.
    pub fn stream_name(&self, thing: &str) -> String {
        format!("{}{STREAM_NAME_SEPARATOR}{thing}", self.host_label())
    }

    /// The viewer slots this machine offers, in the order they are listed.
    ///
    /// The one place anything asks "how many destinations does this
    /// machine have, and what are they called" — so that the node, the
    /// page and the Settings panel cannot answer it differently. Names
    /// are trimmed and de-duplicated on the way in ([`parse_slot_list`]),
    /// so what comes back here is always usable as a resource key.
    pub fn viewer_slots(&self) -> Vec<String> {
        self.viewer.slots.clone()
    }

    /// The Test Pattern Sender rows this machine offers, in the order they
    /// are listed (ADR 0024).
    ///
    /// [`Config::viewer_slots`] in the other direction, and the one place
    /// anything asks "how many sources does this machine have, and what
    /// are they called" — so that the node, the page and the Settings
    /// panel cannot answer it differently. Names are trimmed and
    /// de-duplicated on the way in ([`parse_row_list`]), so what comes
    /// back here is always usable as a resource key.
    pub fn sender_rows(&self) -> Vec<String> {
        self.sender.rows.clone()
    }

    /// The port LunaLux Bench serves its page on.
    pub fn bench_port(&self, flag: Option<u16>) -> u16 {
        flag.unwrap_or(self.bench.port)
    }

    /// Whether Bench should write a run log (L-01). A flag wins over the
    /// file, exactly as everywhere else here.
    pub fn bench_logging(&self, flag: Option<bool>) -> bool {
        flag.unwrap_or(self.bench.logging)
    }

    /// Where results go. Falls back to discovery if the file has nothing,
    /// which is the case for a `Config::default()` built in a test.
    ///
    /// An installed binary never writes into a development checkout
    /// (R-45): a file that names a repository's `fixtures/validation` —
    /// written there by a development build's first run, since the settings
    /// file is one per machine — is honoured by development builds and
    /// read as this machine's own results folder by an installed one.
    /// Otherwise the installed wall's log lands in
    /// `~/Desktop/Project 2110/…` and macOS asks, on every build, whether
    /// LunaLux may read the Desktop.
    pub fn results_dir(&self, flag: Option<&Path>) -> PathBuf {
        if let Some(path) = flag {
            return path.to_path_buf();
        }
        let stored = &self.bench.results;
        if stored.as_os_str().is_empty() {
            return discover_results_dir();
        }
        if is_repository_results(stored) && !running_from_build_tree() {
            return installed_results_dir();
        }
        stored.clone()
    }

    /// Where saved streams live. Falls back to discovery for the same
    /// reason [`Config::results_dir`] does: a `Config::default()` built in
    /// a test has nothing written down.
    pub fn streams_dir(&self, flag: Option<&Path>) -> PathBuf {
        if let Some(path) = flag {
            return path.to_path_buf();
        }
        if !self.streams.directory.as_os_str().is_empty() {
            return self.streams.directory.clone();
        }
        discover_streams_dir()
    }

    /// The saved-stream library this machine's settings point at — what
    /// every tool that offers a stream by name uses, so none of them has
    /// to know how streams are stored.
    pub fn stream_library(&self, flag: Option<&Path>) -> StreamLibrary {
        StreamLibrary::new(self.streams_dir(flag))
    }

    /// Where to send when a sender was given no destination: the first
    /// group of the send range.
    pub fn send_destination(&self, flag: Option<SocketAddrV4>) -> SocketAddrV4 {
        flag.unwrap_or_else(|| self.send.groups.first())
    }

    /// Multicast TTL for a sender.
    pub fn send_ttl(&self, flag: Option<u32>) -> u32 {
        flag.unwrap_or(self.send.ttl)
    }

    /// Where to listen when a receiver was given no address or no port:
    /// the first group of the receive range, and its port.
    pub fn receive_destination(
        &self,
        address: Option<Ipv4Addr>,
        port: Option<u16>,
    ) -> SocketAddrV4 {
        SocketAddrV4::new(
            address.unwrap_or(self.receive.groups.first_group),
            port.unwrap_or(self.receive.groups.port),
        )
    }
}

// ----------------------------------------------------------------- discovery

/// The interface a first run should choose, given the machine's real
/// interfaces.
///
/// Up, running, multicast-capable, not loopback, and with an IPv4 address
/// — the precondition for receiving a 2110 flow at all. Among those
/// candidates, **an interface with no default route on it wins**, and
/// otherwise kernel order decides.
///
/// # Why the default route is the tie-break
///
/// The original version of this function took kernel order alone and said
/// so in its own doc comment: "on a machine with a management NIC and a
/// media NIC there is no reliable way to tell them apart from
/// `getifaddrs`". That was true of `getifaddrs`, and it made a first run
/// on the project's own two-NIC Linux box (LX-03) choose the management
/// port, which cannot see a single 2110 flow.
///
/// The routing table is the signal `getifaddrs` does not carry, and it is
/// not a guess at intent so much as a structural fact about these
/// networks: **a 2110 media network is an island.** It has no gateway
/// because there is nowhere for a gateway to go — the whole reason the
/// project's own notes warn never to route package installs over the media
/// NIC. The interface holding `0.0.0.0/0` is by construction the one that
/// reaches the world, which is by construction the one that is not the
/// media network.
///
/// This stays within the spirit the original comment asked for, which is
/// the part worth keeping: predictable beats clever. The rule is one
/// sentence, it is stated here, the Settings page still outranks it, and
/// an operator who has to correct it can see why it chose what it did.
///
/// # What it does on a single-homed machine, and on macOS
///
/// A laptop with one NIC has the default route on that NIC, so there is no
/// route-free candidate and kernel order picks it — the same answer as
/// before. On macOS, [`lunalux_net::default_route_interfaces`] answered
/// nothing until OBS-08, and now asks the kernel which interface its
/// default route leaves from — so a Mac with a management NIC and a media
/// NIC chooses the media one on its first run, as the Linux box does, and
/// a LunaLux source added in OBS makes the same choice Bench does. See that
/// function for how, and for its one limit.
pub fn discover_interface(interfaces: &[Interface]) -> Option<String> {
    pick_interface(interfaces, &lunalux_net::default_route_interfaces())
}

/// [`discover_interface`]'s rule, with the routing table passed in.
///
/// Split out so the choice can be tested against machines this one is not:
/// the two-NIC case the rule exists for cannot be exercised on a laptop,
/// and reading the real routing table would make the test assert whatever
/// the machine running it happens to be plugged into.
fn pick_interface(interfaces: &[Interface], default_routes: &[String]) -> Option<String> {
    let candidates = || {
        interfaces
            .iter()
            .filter(|i| i.is_usable_for_multicast() && !i.flags.is_loopback)
            .filter(|i| i.primary_ipv4().is_some())
    };
    candidates()
        .find(|i| !default_routes.iter().any(|r| r == &i.name))
        .or_else(|| candidates().next())
        .map(|i| i.name.clone())
}

/// Where a first run should put results.
///
/// If this looks like a checkout of the engine repository — there is a
/// `fixtures/validation` at or above the working directory — results go
/// there, where every earlier bench run in this project already is.
/// Otherwise they go to the platform's data directory. That is discovery
/// rather than invention: a developer's runs keep landing where their
/// analysis sessions look for them, and an installed copy with no
/// repository around it still has somewhere sensible to write.
///
/// Only a binary run out of a Cargo build tree looks (R-45). An installed
/// one — inside an `.app`, under `~/Applications/LunaLux`, started by
/// launchd — never goes looking in whatever folder it was started from:
/// that folder may be the Desktop, and merely checking for a
/// `fixtures/validation` there is enough to make macOS ask.
pub fn discover_results_dir() -> PathBuf {
    if running_from_build_tree() {
        if let Ok(cwd) = std::env::current_dir() {
            for base in cwd.ancestors().take(5) {
                let candidate = base.join("fixtures").join("validation");
                if candidate.is_dir() {
                    return candidate;
                }
            }
        }
    }
    installed_results_dir()
}

/// This machine's own results folder: `results` in the platform's data
/// directory (`~/Library/Application Support/LunaLux/results` on macOS).
fn installed_results_dir() -> PathBuf {
    data_dir()
        .map(|dir| dir.join("results"))
        .unwrap_or_else(|| PathBuf::from("lunalux-results"))
}

/// Whether this process is a development build: its executable sits in a
/// Cargo build tree (`…/target/debug/…`, `…/target/release/…`, or under
/// a target triple). Everything else — an `.app`, `~/Applications/
/// LunaLux/bin`, `~/.local/bin`, a `.deb` — is an installed copy.
pub fn running_from_build_tree() -> bool {
    std::env::current_exe()
        .map(|exe| in_build_tree(&exe))
        .unwrap_or(false)
}

fn in_build_tree(exe: &Path) -> bool {
    // The binary's own folder, and up to three above it: `target/debug`,
    // `target/debug/deps` (a test), `target/<triple>/release`.
    exe.ancestors().skip(1).take(4).any(|dir| {
        let profile = dir.file_name().and_then(|name| name.to_str());
        let parent = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        matches!(profile, Some("debug" | "release"))
            && (parent == Some("target")
                || dir
                    .parent()
                    .and_then(Path::parent)
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("target"))
    })
}

/// Whether `path` is a development checkout's evidence folder — the
/// `fixtures/validation` a development build's first run discovers.
fn is_repository_results(path: &Path) -> bool {
    let mut components = path.components().rev();
    matches!(
        (components.next(), components.next()),
        (Some(last), Some(parent))
            if last.as_os_str() == "validation" && parent.as_os_str() == "fixtures"
    )
}

/// Where a first run should keep saved streams: beside the settings file
/// that names them.
///
/// Deliberately *not* next to results. Results are evidence about one run
/// and grow without bound; saved streams are part of this machine's
/// configuration, and an operator copying their setup to a second machine
/// should get the streams by copying the settings folder — which is what
/// `configuration.md` already tells them to do with `config.toml`.
pub fn discover_streams_dir() -> PathBuf {
    config_dir()
        .map(|dir| dir.join("streams"))
        .unwrap_or_else(|| PathBuf::from("lunalux-streams"))
}

impl Config {
    /// Built-in defaults with the machine's own answers filled in — what a
    /// first run writes.
    ///
    /// Takes the interface list rather than enumerating, so that this is
    /// testable without a network stack and so a caller that already
    /// listed the interfaces does not do it twice.
    pub fn filled_from(interfaces: &[Interface]) -> Self {
        let mut config = Config::default();
        config.fill_gaps(interfaces);
        config
    }

    /// Fills in anything the file left empty, from discovery. Never
    /// overwrites a value that is already set: the file outranks discovery
    /// (see the precedence rule in the crate docs).
    pub fn fill_gaps(&mut self, interfaces: &[Interface]) {
        if self.interface(None).is_none() {
            self.network.interface = discover_interface(interfaces);
        }
        if self.bench.results.as_os_str().is_empty() {
            self.bench.results = discover_results_dir();
        }
        if self.streams.directory.as_os_str().is_empty() {
            self.streams.directory = discover_streams_dir();
        }
    }
}

// -------------------------------------------------------------- file location

/// The settings file's path: `$LUNALUX_CONFIG` if set, otherwise the
/// platform's normal location.
pub fn default_path() -> Result<PathBuf, ConfigError> {
    if let Some(explicit) = std::env::var_os(CONFIG_ENV) {
        if !explicit.is_empty() {
            return Ok(PathBuf::from(explicit));
        }
    }
    Ok(config_dir().ok_or(ConfigError::NoHome)?.join("config.toml"))
}

/// The directory the settings file lives in.
fn config_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty());
    if cfg!(target_os = "macos") {
        return home.map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("LunaLux")
        });
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        if xdg.is_absolute() {
            return Some(xdg.join("lunalux"));
        }
    }
    home.map(|h| h.join(".config").join("lunalux"))
}

/// The directory data (results) goes in when there is no repository to
/// write into.
fn data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty());
    if cfg!(target_os = "macos") {
        return home.map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("LunaLux")
        });
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        if xdg.is_absolute() {
            return Some(xdg.join("lunalux"));
        }
    }
    home.map(|h| h.join(".local").join("share").join("lunalux"))
}

// --------------------------------------------------------------- load & save

impl Config {
    /// Reads the settings file, or returns the built-in defaults when
    /// there is none. Never writes, and **never discovers**.
    ///
    /// `explicit` is a `--config` flag, which outranks `$LUNALUX_CONFIG`
    /// and the platform location.
    ///
    /// The missing discovery step is deliberate, and was learned the hard
    /// way. "No interface chosen" is a real answer — it means *let the
    /// kernel route*, which is what every tool here did before this crate
    /// existed and what a unicast loopback stream needs. If `open` filled
    /// that gap by picking the first usable NIC, a `probe live` on
    /// `127.0.0.1` would quietly bind the machine's Ethernet port and
    /// receive nothing, with no flag able to say "no, the kernel's
    /// choice". Discovery therefore happens exactly once, when the file is
    /// created ([`Config::open_or_create`]), where its result is written
    /// down for a person to see and correct.
    pub fn open(explicit: Option<&Path>) -> Result<Loaded, ConfigError> {
        Self::read(&Self::locate(explicit)?)
    }

    /// [`Config::open`], plus the "created on first run with discovered
    /// values" behaviour: gaps the file left are filled by enumerating
    /// this machine, and a file that was not there at all is written.
    ///
    /// This is the operator-facing app's entry point (LunaLux Bench), not
    /// the CLI tools' — a tool that leaves a settings file behind as a
    /// side effect of analysing a capture would be a surprise, and a tool
    /// that guesses at a NIC nobody chose would be a worse one.
    pub fn open_or_create(explicit: Option<&Path>) -> Result<Loaded, ConfigError> {
        let path = Self::locate(explicit)?;
        let mut loaded = Self::read(&path)?;
        loaded.config.fill_gaps(&list_interfaces_or_empty());
        if loaded.created {
            loaded.config.write(&path)?;
        }
        Ok(loaded)
    }

    /// `--config`, then `$LUNALUX_CONFIG`, then the platform location.
    fn locate(explicit: Option<&Path>) -> Result<PathBuf, ConfigError> {
        match explicit {
            Some(path) => Ok(path.to_path_buf()),
            None => default_path(),
        }
    }

    /// Reads one file by path. A file that is not there is not an error:
    /// it means "this machine has not been configured yet", and the
    /// defaults come back with `created: true`.
    ///
    /// Does *not* run discovery — [`Config::open`] does that — so this
    /// stays a pure function of the file's bytes and is what tests use.
    pub fn read(path: &Path) -> Result<Loaded, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Loaded {
                    config: Config::default(),
                    path: path.to_path_buf(),
                    warnings: Vec::new(),
                    created: true,
                })
            }
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let (config, warnings) = Self::from_toml(&text).map_err(|e| match e {
            ConfigError::Syntax { source, .. } => ConfigError::Syntax {
                path: path.to_path_buf(),
                source,
            },
            other => other,
        })?;
        Ok(Loaded {
            config,
            path: path.to_path_buf(),
            warnings,
            created: false,
        })
    }

    /// Writes the settings file, creating its directory if needed.
    pub fn write(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                    path: path.to_path_buf(),
                    source,
                })?;
            }
        }
        std::fs::write(path, self.to_toml()).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })
    }
}

fn list_interfaces_or_empty() -> Vec<Interface> {
    lunalux_net::list_interfaces().unwrap_or_default()
}

// ------------------------------------------------------------------ the file

impl Config {
    /// The file this configuration would be written as: the settings, with
    /// the sentences that say what each one is for.
    pub fn to_toml(&self) -> String {
        let mut w = Writer::new();
        w.comment(
            "LunaLux settings for this machine.\n\
             \n\
             Written by LunaLux, and safe to edit by hand — or from the Settings\n\
             panel in LunaLux Bench, which validates what you type. A command-line\n\
             flag always overrides what is here.",
        )
        .blank()
        .integer("version", SCHEMA_VERSION)
        .blank();

        w.comment("Which network interface carries LunaLux's video.")
            .table("network")
            .comment("Kernel name, e.g. \"en7\" on macOS or \"eth0\" on Linux. Leave\nempty to let the kernel choose, which on a machine with more than\none network is rarely what you meant.")
            .string("interface", self.network.interface.as_deref().unwrap_or(""))
            .blank();

        w.comment(
            "The control address for a video device on this network (NMOS IS-04/IS-05).\n\
             Optional — sending, receiving, and looping a stream back to yourself need\n\
             none of this. Only set it to drive a third-party converter directly.",
        )
        .table("device")
        .comment("Hostname or IP address. Empty is the normal, unconfigured state.")
        .string("address", self.device.address.trim())
        .integer("port", i64::from(self.device.port))
        .blank();

        w.comment("The NMOS registry, if this network has one.")
            .table("registry")
            .comment("Leave the address empty for a bench where devices are talked to\ndirectly.")
            .string("address", self.registry.address.as_deref().unwrap_or(""))
            .integer("port", i64::from(self.registry.port))
            .comment(
                "Whether this machine hosts the registry itself, and on which port.\n\
                 Leave this off if the facility already has a registry: a second one\n\
                 is how two halves of a plant stop seeing each other.",
            )
            .boolean("serve", self.registry.serve)
            .integer("serve_port", i64::from(self.registry.serve_port))
            .blank();

        w.comment(
            "This machine as an NMOS node: what other tools on the network find\n\
             when they look for it. Bench serves this while it is running.",
        )
        .table("node")
        .comment("Port the Node API is served on.")
        .integer("port", i64::from(self.node.port))
        .comment("The NMOS link: which interface this machine's node is advertised on\nand serves its API from. Leave empty to use the same interface as\n[network] above, which is the usual answer; name another one when\nNMOS control runs on its own network. It is never \"all of them\" —\nwhatever is named here is the only network that can see this\nmachine's node or reach its API.")
        .string("interface", self.node.interface.as_deref().unwrap_or(""))
        .comment("What a controller's list calls this machine. Leave empty for\nLunaLux and this machine's address, which is what keeps two\nLunaLux machines on one bench apart. Changing it takes effect\nnext time Bench starts: a node that renamed itself mid-session\nwould look like a different node to everything watching.")
        .string("label", self.node.label.trim())
        .blank();

        w.comment(
            "This machine's PTP clock (ADR 0030).\n\
             \n\
             When this is on, LunaLux keeps one follower locked to the house\n\
             grandmaster for the whole machine, and every LunaLux tool here\n\
             sends on that clock and declares it — which is what real broadcast\n\
             gear needs before it will embed our audio. When it is off, streams\n\
             are free-running and say so (`ts-refclk:localmac`).\n\
             \n\
             LunaLux is never a grandmaster; it only follows one.",
        )
        .table("ptp")
        .comment("Whether this machine follows PTP at all.")
        .boolean("enabled", self.ptp.enabled)
        .comment("Which interface the clock lives on. Leave empty to use the same\ninterface as [network] above, which is the usual answer; name\nanother one when the house clock is on its own network.")
        .string("interface", self.ptp.interface.as_deref().unwrap_or(""))
        .comment("The PTP domain. SMPTE ST 2059-2 gear commonly ships on 127, but\nfacilities vary — check what your grandmaster is on.")
        .integer("domain", i64::from(self.ptp.domain))
        .blank();

        w.comment(
            "The destinations this machine offers — one viewer tile each.\n\
             \n\
             Every name here becomes a receiver a controller anywhere on the\n\
             network can route video to, whether or not a window is open yet;\n\
             routing to one is what opens it. Name them for what they are on\n\
             screen (\"MultiviewTopLeft\", \"Confidence\"): another machine sees\n\
             this list flat, next to every other machine's.\n\
             \n\
             Comma-separated. Rename a slot and controllers see a new\n\
             destination; leave a name alone and it keeps its identity across\n\
             restarts. Empty means this machine offers no destinations at all.",
        )
        .table("viewer")
        .string("slots", &self.viewer.to_setting())
        .blank();

        w.comment(
            "The test patterns this machine offers — one sender each (ADR 0024).\n\
             \n\
             Every name here becomes a source a controller anywhere on the\n\
             network can find and switch on, whether or not anybody has opened\n\
             Bench's page. Name them for what they are (\"Bars\", \"Slate 2\"):\n\
             another machine sees this list flat, next to every other\n\
             machine's, with this machine's name in front.\n\
             \n\
             Comma-separated. Each row keeps its own group, chosen when it\n\
             was added (pattern-rows.groups.json beside this file): a new row\n\
             is offered the first free group of [send] below. Rename a row and\n\
             controllers see a new source; leave a name alone and it keeps its\n\
             identity across restarts. Empty means this machine offers no test\n\
             patterns at all.",
        )
        .table("sender")
        .string("rows", &self.sender.to_setting())
        .blank();

        w.comment(
            "The site's pool of send groups (ADR 0037). A new sender is offered\n\
             the first group here that no sender on the network uses; any\n\
             multicast group can be typed instead. Keep it the same on every\n\
             machine.",
        )
        .table("send")
        .string("first_group", &self.send.groups.first_group.to_string())
        .string("last_group", &self.send.groups.last_group.to_string())
        .integer("port", i64::from(self.send.groups.port))
        .comment(
            "Groups kept for senders that do not announce themselves over\n\
                 NMOS: listed as in use, never offered. Comma-separated; each\n\
                 one group, a range (239.10.10.1-239.10.10.40) or a block\n\
                 (239.10.10.0/24).",
        )
        .string("reserved", &self.send.reserved_setting())
        .comment("Multicast TTL for outgoing streams.")
        .integer("ttl", i64::from(self.send.ttl))
        .blank();

        w.comment("Multicast groups this machine expects to receive on.")
            .table("receive")
            .string("first_group", &self.receive.groups.first_group.to_string())
            .string("last_group", &self.receive.groups.last_group.to_string())
            .integer("port", i64::from(self.receive.groups.port))
            .blank();

        w.comment(
            "Streams this machine has been told about by hand.\n\
             \n\
             Each one is a `<name>.sdp` file in this folder, so a stream can be\n\
             copied in or out with the file manager and read with any editor.\n\
             This is manual mode's stand-in for an NMOS registry; when one is\n\
             configured it will answer the same question without the pasting.",
        )
        .table("streams")
        .string("directory", &self.streams.directory.to_string_lossy())
        .blank();

        w.comment("LunaLux Bench.")
            .table("bench")
            .comment("Port the local web page is served on (loopback only).")
            .integer("port", i64::from(self.bench.port))
            .comment("Where run evidence is written. Nothing here is ever deleted or\noverwritten.")
            .string("results", &self.bench.results.to_string_lossy())
            .comment(
                "Whether to write a run log: one JSON Lines file per launch, under\n\
                 <results>/logs/, holding this run's stats ticks and state changes.\n\
                 Off by default. Unlike the results folder, only the last few are\n\
                 kept and older ones are rotated away.",
            )
            .boolean("logging", self.bench.logging)
            .comment(
                "The site token: set the same one on every LunaLux machine on this\n\
                 network, and each one's Settings can open every other's. Empty means\n\
                 no other machine may reach this one's Settings or its /api/v1.",
            )
            .string("site_token", &self.bench.site_token);

        w.finish()
    }

    /// Reads the file's text. Returns the settings and any keys this
    /// version does not know about.
    pub fn from_toml(text: &str) -> Result<(Config, Vec<String>), ConfigError> {
        let doc = Document::parse(text).map_err(|source| ConfigError::Syntax {
            path: PathBuf::new(),
            source,
        })?;
        let mut config = Config::default();

        if let Some(name) = string(&doc, "network", "interface")? {
            config.network.interface = Some(name).filter(|n| !n.trim().is_empty());
        }

        if let Some(address) = string(&doc, "device", "address")? {
            config.device.address = address.trim().to_string();
        }
        if let Some(port) = port(&doc, "device", "port")? {
            config.device.port = port;
        }

        if let Some(address) = string(&doc, "registry", "address")? {
            config.registry.address = Some(address).filter(|a| !a.trim().is_empty());
        }
        if let Some(port) = port(&doc, "registry", "port")? {
            config.registry.port = port;
        }
        if let Some(serve) = boolean(&doc, "registry", "serve")? {
            config.registry.serve = serve;
        }
        if let Some(port) = port(&doc, "registry", "serve_port")? {
            config.registry.serve_port = port;
        }

        if let Some(port) = port(&doc, "node", "port")? {
            config.node.port = port;
        }
        if let Some(label) = string(&doc, "node", "label")? {
            config.node.label = label.trim().to_string();
        }
        if let Some(name) = string(&doc, "node", "interface")? {
            config.node.interface = Some(name).filter(|n| !n.trim().is_empty());
        }

        if let Some(on) = boolean(&doc, "ptp", "enabled")? {
            config.ptp.enabled = on;
        }
        if let Some(name) = string(&doc, "ptp", "interface")? {
            config.ptp.interface = Some(name).filter(|n| !n.trim().is_empty());
        }
        if let Some(domain) = integer(&doc, "ptp", "domain")? {
            config.ptp.domain =
                u8::try_from(domain)
                    .ok()
                    .filter(|d| *d <= 127)
                    .ok_or_else(|| {
                        ConfigError::setting(
                            "ptp.domain",
                            format!("{domain} is not a PTP domain — those run from 0 to 127."),
                        )
                    })?;
        }

        if let Some(slots) = string(&doc, "viewer", "slots")? {
            config.viewer.slots = parse_slot_list(&slots)
                .map_err(|message| ConfigError::setting("viewer.slots", message))?;
        }

        if let Some(rows) = string(&doc, "sender", "rows")? {
            config.sender.rows = parse_row_list(&rows)
                .map_err(|message| ConfigError::setting("sender.rows", message))?;
        }

        read_range(&doc, "send", &mut config.send.groups)?;
        if let Some(reserved) = string(&doc, "send", "reserved")? {
            config.send.reserved = parse_reserved_list(&reserved)
                .map_err(|message| ConfigError::setting("send.reserved", message))?;
        }
        if let Some(ttl) = integer(&doc, "send", "ttl")? {
            config.send.ttl = u32::try_from(ttl).map_err(|_| {
                ConfigError::setting("send.ttl", format!("{ttl} is not a TTL between 0 and 255."))
            })?;
            if config.send.ttl > 255 {
                return Err(ConfigError::setting(
                    "send.ttl",
                    format!("{ttl} is not a TTL between 0 and 255."),
                ));
            }
        }
        read_range(&doc, "receive", &mut config.receive.groups)?;

        if let Some(directory) = string(&doc, "streams", "directory")? {
            if !directory.trim().is_empty() {
                config.streams.directory = PathBuf::from(directory);
            }
        }

        if let Some(port) = port(&doc, "bench", "port")? {
            config.bench.port = port;
        }
        if let Some(results) = string(&doc, "bench", "results")? {
            if !results.trim().is_empty() {
                config.bench.results = PathBuf::from(results);
            }
        }
        if let Some(on) = boolean(&doc, "bench", "logging")? {
            config.bench.logging = on;
        }
        if let Some(token) = string(&doc, "bench", "site_token")? {
            config.bench.site_token = token.trim().to_string();
        }

        let known = KNOWN_KEYS;
        let warnings = doc
            .keys()
            .into_iter()
            .filter(|key| !known.contains(&key.as_str()))
            .map(|key| {
                format!(
                    "`{key}` is not a setting this version of LunaLux knows about; it was ignored."
                )
            })
            .collect();
        Ok((config, warnings))
    }
}

/// Every key [`Config::from_toml`] reads, so anything else can be reported
/// rather than silently dropped.
const KNOWN_KEYS: &[&str] = &[
    "version",
    "network.interface",
    "device.address",
    "device.port",
    "registry.address",
    "registry.port",
    "registry.serve",
    "registry.serve_port",
    "node.port",
    "node.label",
    "node.interface",
    "ptp.enabled",
    "ptp.interface",
    "ptp.domain",
    "viewer.slots",
    "sender.rows",
    "send.first_group",
    "send.last_group",
    // Before N-29 (ADR 0037) a machine's block of groups. Read past
    // without a warning so an older file loads quietly, and never
    // written again.
    "send.group_count",
    "send.reserved",
    "send.port",
    "send.ttl",
    "receive.first_group",
    "receive.last_group",
    "receive.group_count",
    "receive.port",
    "streams.directory",
    "bench.port",
    "bench.results",
    "bench.logging",
    "bench.site_token",
];

fn read_range(doc: &Document, table: &str, range: &mut MulticastRange) -> Result<(), ConfigError> {
    if let Some(group) = string(doc, table, "first_group")? {
        let setting = format!("{table}.first_group");
        let parsed: Ipv4Addr = group.trim().parse().map_err(|_| {
            ConfigError::setting(&setting, format!("`{group}` is not an IPv4 address."))
        })?;
        if !parsed.is_multicast() {
            return Err(ConfigError::setting(
                &setting,
                format!("{parsed} is not a multicast group (those run from 224.0.0.0 to 239.255.255.255)."),
            ));
        }
        range.first_group = parsed;
        range.last_group = default_last_group(parsed);
    }
    if let Some(group) = string(doc, table, "last_group")? {
        let setting = format!("{table}.last_group");
        let parsed: Ipv4Addr = group.trim().parse().map_err(|_| {
            ConfigError::setting(&setting, format!("`{group}` is not an IPv4 address."))
        })?;
        range.last_group = parsed;
    }
    if let Some(port) = port(doc, table, "port")? {
        range.port = port;
    }
    Ok(())
}

fn string(doc: &Document, table: &str, key: &str) -> Result<Option<String>, ConfigError> {
    match doc.get(table, key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(ConfigError::setting(
            format!("{table}.{key}"),
            format!("expected text in quotes, found {}.", other.type_name()),
        )),
    }
}

fn integer(doc: &Document, table: &str, key: &str) -> Result<Option<i64>, ConfigError> {
    match doc.get(table, key) {
        None => Ok(None),
        Some(Value::Integer(value)) => Ok(Some(*value)),
        Some(other) => Err(ConfigError::setting(
            format!("{table}.{key}"),
            format!("expected a whole number, found {}.", other.type_name()),
        )),
    }
}

fn boolean(doc: &Document, table: &str, key: &str) -> Result<Option<bool>, ConfigError> {
    match doc.get(table, key) {
        None => Ok(None),
        Some(Value::Boolean(value)) => Ok(Some(*value)),
        Some(other) => Err(ConfigError::setting(
            format!("{table}.{key}"),
            format!("expected true or false, found {}.", other.type_name()),
        )),
    }
}

fn port(doc: &Document, table: &str, key: &str) -> Result<Option<u16>, ConfigError> {
    let Some(value) = integer(doc, table, key)? else {
        return Ok(None);
    };
    let setting = format!("{table}.{key}");
    if value == 0 {
        return Err(ConfigError::setting(
            &setting,
            "port 0 means \"any port the kernel likes\", which is never what a stream wants.",
        ));
    }
    u16::try_from(value)
        .map(Some)
        .map_err(|_| ConfigError::setting(&setting, format!("{value} is not a port number.")))
}

// ---------------------------------------------------------------- validation

/// One thing wrong with the settings, named and explained in a sentence.
///
/// The point of the type is the Settings page: "an unreachable device or a
/// nonexistent interface is told to the operator in a sentence, not
/// discovered later as a mysterious failure" (R-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The setting, spelled the way the file spells it (`network.interface`).
    pub setting: String,
    /// What is wrong, and what to do, for a person.
    pub message: String,
    /// Whether this stops LunaLux working (`true`) or is only worth
    /// knowing (`false`). A missing device control address is never
    /// blocking: sending, receiving, and looping a stream back to yourself
    /// need no device at all (R-17) — it is only IS-05-driven runs, the
    /// ones that ask a third-party box to switch a channel or change
    /// format, that cannot proceed without one, and *that* run reports it
    /// as its own failure when it happens, not this settings check.
    pub blocking: bool,
}

impl Problem {
    fn blocking(setting: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            setting: setting.into(),
            message: message.into(),
            blocking: true,
        }
    }

    fn advisory(setting: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            setting: setting.into(),
            message: message.into(),
            blocking: false,
        }
    }
}

impl Config {
    /// Everything wrong with these settings, checked against the machine's
    /// real interfaces.
    ///
    /// Takes the interface list rather than enumerating it, for the same
    /// two reasons as [`Config::filled_from`]: a caller that has already
    /// listed them should not list them twice, and a test must be able to
    /// describe a machine it is not running on.
    ///
    /// Reachability is *not* checked here — that needs a socket and a
    /// timeout, and belongs to the caller that can afford to wait (the
    /// Settings page does it on save).
    pub fn problems(&self, interfaces: &[Interface]) -> Vec<Problem> {
        let mut problems = Vec::new();

        match self.network.interface.as_deref().map(str::trim) {
            None | Some("") => problems.push(Problem::advisory(
                "network.interface",
                "No interface is chosen, so the kernel will pick one. On a machine with both a \
                 management network and a media network that is rarely the right one.",
            )),
            Some(name) => match interfaces.iter().find(|i| i.name == name) {
                None => problems.push(Problem::blocking(
                    "network.interface",
                    format!(
                        "There is no interface called {name} on this machine. It has: {}.{}",
                        name_list(interfaces),
                        self.unclaimed_hint(interfaces)
                    ),
                )),
                Some(interface) if !interface.flags.is_up || !interface.flags.is_running => {
                    problems.push(Problem::blocking(
                        "network.interface",
                        format!(
                            "{name} cannot carry multicast video right now — it is {}. Plug it \
                             in, bring it up, or choose another interface.",
                            describe_interface_state(interface)
                        ),
                    ))
                }
                Some(interface) if interface.primary_ipv4().is_none() => {
                    problems.push(Problem::blocking(
                        "network.interface",
                        format!(
                            "{name} has no IPv4 address, so nothing can join a multicast group \
                             on it. Give it an address, or choose another interface.{}",
                            bridge0_caveat(name)
                        ),
                    ))
                }
                // A device that is up, addressed and running but was never
                // built with multicast support (Linux's `lo`, most notably)
                // is not a typo and not something plugging in a cable fixes
                // — but it is exactly the shape of the unreachable-device
                // case: the machine may carry real traffic on this name
                // tomorrow, so the setting is worth writing down and saying
                // so, not refusing outright. Note this arm sits *after* the
                // checks above: being unable to carry multicast does not
                // make being switched off or unaddressed any less blocking.
                Some(interface) if !interface.flags.supports_multicast => {
                    problems.push(Problem::advisory(
                        "network.interface",
                        format!(
                            "{name} is up, but this kind of interface cannot carry multicast at \
                             all, so no video will flow over it. Saved anyway — choose another \
                             interface when you want to move video."
                        ),
                    ))
                }
                Some(_) => {}
            },
        }

        // The control role, checked on its own terms (ADR 0020): an
        // interface can be wrong for NMOS while the media interface is
        // perfectly good, and the two must never be diagnosed by comparing
        // them against each other. Only when one is *named* here — unset
        // means "the same interface as above", and saying the same thing
        // twice about one NIC is noise rather than diligence.
        if let Some(name) = self
            .node
            .interface
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            match interfaces.iter().find(|i| i.name == name) {
                None => problems.push(Problem::blocking(
                    "node.interface",
                    format!(
                        "There is no interface called {name} on this machine, so this machine's \
                         NMOS node would have no network to appear on and would not start. It \
                         has: {}.{}",
                        name_list(interfaces),
                        self.unclaimed_hint(interfaces)
                    ),
                )),
                Some(interface) if !interface.flags.is_up || !interface.flags.is_running => {
                    problems.push(Problem::blocking(
                        "node.interface",
                        format!(
                            "NMOS is set to run on {name}, which is {}. Plug it in, bring it up, \
                             or choose another NMOS link.",
                            describe_interface_state(interface)
                        ),
                    ))
                }
                Some(interface) if interface.primary_ipv4().is_none() => {
                    problems.push(Problem::blocking(
                        "node.interface",
                        format!(
                            "NMOS is set to run on {name}, which has no IPv4 address — there is \
                             nothing for this machine's node to advertise or to serve its API \
                             on.{}",
                            bridge0_caveat(name)
                        ),
                    ))
                }
                // Not a typo and not blocking: a machine deliberately set
                // up for loopback work still runs its node, it just runs
                // it for itself. Said out loud because "the other Mac
                // cannot see me" is otherwise how it is discovered.
                Some(interface) if interface.flags.is_loopback => problems.push(Problem::advisory(
                    "node.interface",
                    format!(
                        "NMOS is set to run on {name}, which is loopback: this machine's node \
                             answers here and is announced to nothing. Choose a real interface \
                             when another machine needs to find it."
                    ),
                )),
                Some(_) => {}
            }
        }

        // The clock's own link, checked on its own terms for exactly the
        // reason the NMOS link is (ADR 0020, applied to time): an
        // interface can be wrong for PTP while the media interface is
        // perfectly good. Only when PTP is **on** — an interface named in
        // a file nobody has switched on is not a problem anybody has —
        // and only when one is *named*, since unset means the media
        // interface and that is diagnosed above.
        if self.ptp.enabled {
            match self
                .ptp
                .interface
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                None if self.interface(None).is_none() => problems.push(Problem::blocking(
                    "ptp.interface",
                    "PTP is on but this machine has no interface for it: set a PTP interface, \
                     or a media interface for it to follow.",
                )),
                None => {}
                Some(name) => match interfaces.iter().find(|i| i.name == name) {
                    None => problems.push(Problem::blocking(
                        "ptp.interface",
                        format!(
                            "There is no interface called {name} on this machine, so the PTP \
                             follower would have no network to hear the grandmaster on. It has: \
                             {}.{}",
                            name_list(interfaces),
                            self.unclaimed_hint(interfaces)
                        ),
                    )),
                    Some(interface) if !interface.flags.is_up || !interface.flags.is_running => {
                        problems.push(Problem::blocking(
                            "ptp.interface",
                            format!(
                                "PTP is set to follow on {name}, which is {}. Plug it in, bring \
                                 it up, or choose another interface for the clock.",
                                describe_interface_state(interface)
                            ),
                        ))
                    }
                    Some(interface) if interface.primary_ipv4().is_none() => {
                        problems.push(Problem::blocking(
                            "ptp.interface",
                            format!(
                                "PTP is set to follow on {name}, which has no IPv4 address — \
                                 there is nothing to join the PTP multicast groups from.{}",
                                bridge0_caveat(name)
                            ),
                        ))
                    }
                    // Said out loud rather than blocked: a machine set up
                    // for loopback work is a real configuration, and "my
                    // clock never locks" is otherwise how this is found.
                    Some(interface) if interface.flags.is_loopback => {
                        problems.push(Problem::advisory(
                            "ptp.interface",
                            format!(
                                "PTP is set to follow on {name}, which is loopback: no \
                                 grandmaster can be heard there, so the clock will never lock."
                            ),
                        ))
                    }
                    Some(_) => {}
                },
            }
        }

        if self.device.address.trim().is_empty() {
            problems.push(Problem::advisory(
                "device.address",
                "No control address is set for a video device. Not needed to send, receive, \
                 or loop a stream back to yourself — only to drive a third-party converter \
                 over its NMOS control API.",
            ));
        }

        if self.viewer.slots.is_empty() {
            problems.push(Problem::advisory(
                "viewer.slots",
                "This machine offers no viewer slots, so nothing on the network can route video \
                 to it. Name at least one slot to make this machine a destination.",
            ));
        }

        if self.sender.rows.is_empty() {
            problems.push(Problem::advisory(
                "sender.rows",
                "This machine offers no test pattern senders, so nothing on the network can \
                 route video from it. Name at least one row to make this machine a source.",
            ));
        }

        check_range("send", &self.send.groups, &mut problems);
        check_range("receive", &self.receive.groups, &mut problems);
        if self.send.ttl == 0 {
            problems.push(Problem::blocking(
                "send.ttl",
                "A TTL of 0 means the stream never leaves this machine.",
            ));
        }

        if self.bench.results.as_os_str().is_empty() {
            problems.push(Problem::blocking(
                "bench.results",
                "No results directory is set, so a run would have nowhere to write its evidence.",
            ));
        }

        problems
    }

    /// [`Config::problems`] against this machine, for a caller that has no
    /// interface list of its own.
    pub fn problems_here(&self) -> Vec<Problem> {
        self.problems(&list_interfaces_or_empty())
    }
}

fn check_range(table: &str, range: &MulticastRange, problems: &mut Vec<Problem>) {
    if !range.first_group.is_multicast() {
        problems.push(Problem::blocking(
            format!("{table}.first_group"),
            format!(
                "{} is not a multicast group — those run from 224.0.0.0 to 239.255.255.255.",
                range.first_group
            ),
        ));
    } else if !range.last_group.is_multicast() {
        problems.push(Problem::blocking(
            format!("{table}.last_group"),
            format!(
                "{} is not a multicast group — those run from 224.0.0.0 to 239.255.255.255.",
                range.last_group
            ),
        ));
    } else if range.last_group < range.first_group {
        problems.push(Problem::blocking(
            format!("{table}.last_group"),
            format!(
                "The range runs backwards: {} is below {}.",
                range.last_group, range.first_group
            ),
        ));
    }
    if range.port == 0 {
        problems.push(Problem::blocking(
            format!("{table}.port"),
            "Port 0 means \"any port the kernel likes\", which is never what a stream wants.",
        ));
    }
}

impl Config {
    /// A sentence pointing at an interface nothing has claimed, for a
    /// "there is no X on this machine" message that would otherwise read
    /// like a typo when it is really a renumbering (R-26): macOS gives a
    /// Thunderbolt adapter a new kernel name (`en5` → `en3`) across a
    /// replug or a reboot, with nothing about the hardware changed and
    /// nothing an operator edited.
    ///
    /// Restricted to names that look like a physical NIC (`en`, `eth`,
    /// `wlan` — the shapes macOS and Linux hand out for real adapters) and
    /// that no setting already names: a Mac routinely carries a dozen
    /// virtual interfaces (`utun*`, `awdl0`, `bridge100`, …) that are
    /// addressless as a matter of course, and naming all of them would be
    /// exactly the noise this hint exists to avoid — "beats listing every
    /// interface on the machine" is the bar, not "lists one more of them".
    fn unclaimed_hint(&self, interfaces: &[Interface]) -> String {
        let claimed: Vec<&str> = [
            self.network.interface.as_deref(),
            self.node.interface.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .collect();
        let candidates: Vec<&Interface> = interfaces
            .iter()
            .filter(|i| looks_like_a_nic(&i.name) && !claimed.contains(&i.name.as_str()))
            .filter(|i| i.ipv4.is_empty() || i.ipv4.iter().copied().all(is_apipa))
            .collect();

        match candidates.as_slice() {
            [] => String::new(),
            [only] => format!(
                " {} is not named by any setting and {} — worth checking whether it is the \
                 same adapter under a new name after a replug or reboot.",
                only.name,
                if only.ipv4.is_empty() {
                    "has no IPv4 address".to_string()
                } else {
                    format!(
                        "only has a self-assigned address ({})",
                        only.primary_ipv4().expect("checked non-empty above")
                    )
                }
            ),
            many => format!(
                " {} are not named by any setting and have no address a person set up — one of \
                 them may be the same adapter under a new name after a replug or reboot.",
                many.iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Whether `name` reads as a physical network adapter rather than one of
/// the virtual interfaces a modern OS carries by the dozen.
fn looks_like_a_nic(name: &str) -> bool {
    ["en", "eth", "wlan"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// `169.254.0.0/16` — the range a NIC gives itself when nothing else
/// answered, which on a Mac is exactly the state an adapter is in for the
/// first moment after a replug, before DHCP has run or a person has set a
/// static address.
fn is_apipa(addr: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = addr.octets();
    a == 169 && b == 254
}

fn name_list(interfaces: &[Interface]) -> String {
    if interfaces.is_empty() {
        return "nothing this program could enumerate".to_string();
    }
    interfaces
        .iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe_interface_state(interface: &Interface) -> String {
    let mut reasons = Vec::new();
    if !interface.flags.is_up {
        reasons.push("switched off");
    }
    if !interface.flags.is_running {
        reasons.push("not connected");
    }
    if !interface.flags.supports_multicast {
        reasons.push("unable to carry multicast");
    }
    if reasons.is_empty() {
        return "unusable for a reason this program cannot name".to_string();
    }
    reasons.join(" and ")
}

/// The extra sentence `bridge0` earns on any message about it having no
/// address, said nowhere else on the list (R-28).
///
/// macOS's Thunderbolt Bridge service exists on every Mac whether or not
/// anything is plugged into Thunderbolt, so it always appears in the
/// interface list and always looks like a legitimate choice — unlike a
/// USB-C dongle that vanishes when unplugged. Picking it with nothing
/// plugged in produces a machine that looks configured and cannot send,
/// receive, or advertise anything, and that is worth naming rather than
/// leaving as a generic "no address" a person has to already know to
/// distrust.
pub fn bridge0_caveat(name: &str) -> &'static str {
    if name == "bridge0" {
        " bridge0 is the Thunderbolt Bridge. macOS keeps it even when nothing is plugged in, \
         so it looks fine while carrying nothing."
    } else {
        ""
    }
}

#[cfg(test)]
mod tests;
