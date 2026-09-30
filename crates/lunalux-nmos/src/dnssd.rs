//! DNS-SD through the machine's own mDNS daemon: browse, resolve, watch a
//! TXT record, and advertise.
//!
//! This is the transport under [`crate::discovery`]. It knows nothing about
//! NMOS — it browses a service type, hands back instances with their host,
//! port and TXT, and registers one of ours — and everything NMOS-shaped
//! (which service type, what `api_ver` means, which node is which) lives
//! one layer up.
//!
//! # Why the system daemon rather than an mDNS crate (ADR 0003, M6-03)
//!
//! Multicast DNS is a *singleton service on a machine*, not a library
//! function. macOS runs `mDNSResponder`; a Linux box with any zeroconf at
//! all runs Avahi. Both own UDP port 5353, both already hold the answers
//! for every service on the link, and both expose the same C API —
//! `dns_sd.h` on macOS, `avahi-compat-libdns_sd` on Linux. A pure-Rust
//! responder would parse the same packets a second time in our process,
//! keep a second cache, and — the part that decides it — bring up a
//! *second responder* beside the system one, which is precisely the
//! configuration mDNS conflict detection is designed to complain about.
//! It would also have to be right about the whole protocol, whereas this
//! has to be right about seven function signatures.
//!
//! Against: the calls are `unsafe` FFI (`sys::SUPPORTED` says whether this
//! build has any). Both are accepted deliberately — this project
//! already reaches for the OS this way in `lunalux-net` (BPF, `getifaddrs`,
//! `recvmsg_x`) and in `lunalux-timebase` (mach), and the unsupported path
//! degrades to "discovery is unavailable" rather than to a broken build.
//! The full argument, licence and maintenance included, is in M6-03's
//! SESSION-NOTES.
//!
//! # Blocking, and who owns a handle
//!
//! Every type here wraps a `DNSServiceRef`, which is a connection to the
//! daemon and is **not** thread-safe: none of them is `Send`, on purpose,
//! so a handle stays on the thread that made it. Nothing blocks except
//! where it says so ([`resolve`]); a caller waits on [`wait_readable`] and
//! then reads whatever is ready, which is what lets one thread drive a
//! browse and a dozen TXT watches at once ([`crate::discovery`]).

mod sys;

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};

/// Whether this build of LunaLux can use DNS-SD at all — true on macOS
/// through libSystem and on Linux through `avahi-compat-libdns_sd`, and
/// the thing to check before reporting "no nodes found" as if it were an
/// answer rather than an absence.
pub const SUPPORTED: bool = sys::SUPPORTED;

/// Silences `avahi-compat`'s startup lecture. **Call it first thing in
/// `main`**, and nowhere else.
///
/// The compatibility layer prints four `*** WARNING ***` lines to stderr
/// the first time a program calls it, telling the *developer* to use
/// Avahi's native API instead. That advice was weighed and declined with
/// reasons (this module's header), and an operator starting LunaLux on a
/// Linux box should not be shown four lines of shouting about a decision
/// that is not theirs and is not a fault. `AVAHI_COMPAT_NOWARN` is the
/// layer's own switch for exactly this case.
///
/// The placement rule is not style: this writes a process environment
/// variable, which is sound only while the process is still
/// single-threaded and nothing is reading the environment beside it. It
/// does nothing at all on any other backend, so a caller does not have to
/// know which one it has.
pub fn quiet_compat_warnings() {
    #[cfg(all(lunalux_dnssd, not(lunalux_dnssd_bonjour)))]
    std::env::set_var("AVAHI_COMPAT_NOWARN", "1");
}

/// Whether this machine's daemon honours
/// [`InterfaceIndex::LOCAL_ONLY`].
///
/// True on Apple's implementation and false on `avahi-compat-libdns_sd`,
/// which refuses it (LX-04). A caller that has a *choice* of interface —
/// this project's own tests, mostly — reads this and picks a real one
/// instead; a caller acting on an operator's loopback NMOS link has no
/// second choice and gets [`DnsSdError::NoLocalOnly`] when it tries.
pub const LOCAL_ONLY_SUPPORTED: bool = sys::SUPPORTS_LOCAL_ONLY;

/// The one interface a DNS-SD operation happens on.
///
/// Every call in this module takes one, and there is no way to construct
/// the daemon's "any interface" value (0) through it. That is ADR 0020
/// made unrepresentable rather than merely documented: an NMOS node
/// announced on every interface the responder has puts this machine's
/// label, its IS-04 endpoint and its whole resource list in front of
/// anything on the office Wi-Fi or a guest VLAN, and it is also how
/// R-26's two Macs discovered each other perfectly over a network their
/// video could never take. The value was never chosen — it is what you
/// write while getting the first version working, and on a one-NIC bench
/// it is indistinguishable from correct.
///
/// A node whose interface cannot be resolved therefore has nothing to
/// pass here, and the right answer is that it does not come up (ADR 0020
/// §3) rather than that it falls back to everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterfaceIndex(u32);

impl InterfaceIndex {
    /// This machine only — nothing reaches a wire, and a browse sees only
    /// what this machine registered.
    ///
    /// The honest index for a LunaLux set up on loopback: the daemon does
    /// not run multicast DNS over `lo0`, so naming loopback's kernel index
    /// would be a browse that can never hear anything, while this finds
    /// the node this machine is hosting. It is also what this project's
    /// own tests use, so running `cargo test` does not advertise half a
    /// dozen imaginary nodes onto whatever network the developer is on.
    ///
    /// **Not every daemon has it.** `avahi-compat-libdns_sd` answers
    /// `kDNSServiceErr_Unsupported` to a registration or a browse made
    /// with this index, so on a Linux box it is refused up front and in
    /// those words ([`DnsSdError::NoLocalOnly`]) rather than passed down
    /// to come back as if the whole platform had no discovery.
    /// [`sys::SUPPORTS_LOCAL_ONLY`] is the check.
    pub const LOCAL_ONLY: InterfaceIndex = InterfaceIndex(sys::kDNSServiceInterfaceIndexLocalOnly);

    /// One interface by its kernel index, as `if_nametoindex` — or
    /// `lunalux_net::Interface::index`, which comes from the same
    /// `getifaddrs` walk — gives it.
    ///
    /// `None` for 0, which is not an interface: the daemon reads it as
    /// *every* interface, which is the leak this type exists to prevent.
    /// A caller holding a 0 has failed to resolve an interface and should
    /// say so, not carry on.
    pub fn new(index: u32) -> Option<InterfaceIndex> {
        (index != 0).then_some(InterfaceIndex(index))
    }

    /// The index as the daemon's C API takes it.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for InterfaceIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if *self == InterfaceIndex::LOCAL_ONLY {
            f.write_str("this machine only")
        } else {
            write!(f, "interface {}", self.0)
        }
    }
}

/// Why a DNS-SD operation did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DnsSdError {
    /// This build has no DNS-SD to call: LunaLux was not built for a
    /// platform where the daemon's API is linked.
    #[error("this build of LunaLux cannot browse the network for devices — {0}")]
    Unsupported(String),
    /// This machine's daemon has no local-only mode: Avahi's compatibility
    /// layer implements the constant but refuses every call that uses it.
    ///
    /// Distinct from [`DnsSdError::Unsupported`] on purpose. A Linux box
    /// running `avahi-daemon` discovers devices perfectly well over a real
    /// interface, and telling its operator that "this build cannot browse
    /// the network" because they picked loopback would be false about
    /// everything except the one thing that went wrong.
    #[error("{0}")]
    NoLocalOnly(String),
    /// The daemon refused, or is not there.
    #[error("{call} failed: {detail}")]
    Failed {
        call: &'static str,
        code: i32,
        detail: String,
    },
    /// A string we were asked to pass to the daemon cannot be a C string
    /// (it contains a zero byte), or a name is longer than DNS allows.
    #[error("{0}")]
    BadName(String),
}

impl DnsSdError {
    /// What an operator should do about it, in a sentence — the same
    /// contract [`crate::NmosError::what_to_do`] keeps.
    pub fn what_to_do(&self) -> &'static str {
        match self {
            DnsSdError::Unsupported(_) => {
                "Name devices by address in Settings; this build has no network discovery."
            }
            DnsSdError::NoLocalOnly(_) => {
                "Choose a real network interface as the NMOS link in Settings — Avahi has no \
                 loopback-only mode."
            }
            // Avahi says "unknown" where Bonjour says "not running": the
            // compat layer reports a D-Bus socket it cannot reach as
            // `kDNSServiceErr_Unknown`, so on that backend the two codes
            // point at the same one thing to check (LX-04).
            DnsSdError::Failed { code, .. }
                if *code == sys::kDNSServiceErr_ServiceNotRunning
                    || (!sys::BONJOUR && *code == sys::kDNSServiceErr_Unknown) =>
            {
                if sys::BONJOUR {
                    "The machine's mDNS daemon is not running. On macOS it is mDNSResponder, and \
                     a restart brings it back."
                } else {
                    // R-49: what is wrong and what the operator does, with no
                    // command. The .deb's postinst turns avahi-daemon on;
                    // the command is in the log, for developers
                    // (`log_daemon_command`).
                    "This machine's discovery service is off.\nInstalling LunaLux again turns it \
                     on."
                }
            }
            DnsSdError::Failed { code, .. } if *code == sys::kDNSServiceErr_NameConflict => {
                "Another device on this network is already using that name. Give this machine a \
                 different one in Settings."
            }
            DnsSdError::Failed { .. } => {
                "Check that this machine is on the network you expect, then try again."
            }
            DnsSdError::BadName(_) => "Choose a name without unusual characters.",
        }
    }

    fn from_code(call: &'static str, code: i32) -> Self {
        if !sys::BONJOUR
            && (code == sys::kDNSServiceErr_ServiceNotRunning
                || code == sys::kDNSServiceErr_Unknown)
        {
            log_daemon_command();
        }
        if code == sys::kDNSServiceErr_Unsupported {
            return DnsSdError::Unsupported(
                "the system's DNS-SD API is not available in this build".to_string(),
            );
        }
        DnsSdError::Failed {
            call,
            code,
            detail: describe(code),
        }
    }
}

/// The command that starts Avahi, in this process's own log and nowhere
/// an operator reads (R-49, as R-48 did for capture). Once per process:
/// discovery retries every few seconds, and the log is for reading.
fn log_daemon_command() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "mDNS (developers only): avahi-daemon is not answering; \
             `sudo systemctl enable --now avahi-daemon` starts it."
        );
    });
}

/// The daemon's error codes, in words. Only the ones a bench can actually
/// produce are named; the rest carry their number, which is what
/// `dns_sd.h` calls them.
fn describe(code: i32) -> String {
    match code {
        -65537 if !sys::BONJOUR => {
            "the mDNS daemon did not answer — avahi-daemon may not be running".to_string()
        }
        -65537 => "the mDNS daemon reported an unknown error".to_string(),
        -65538 => "no such name".to_string(),
        -65540 => "the mDNS daemon rejected the request as malformed".to_string(),
        -65548 => "that service name is already taken on this network".to_string(),
        -65553 => "the mDNS daemon refused the request".to_string(),
        -65563 => "the mDNS daemon is not running".to_string(),
        other => format!("the mDNS daemon returned error {other}"),
    }
}

fn check(call: &'static str, code: i32) -> Result<(), DnsSdError> {
    if code == sys::kDNSServiceErr_NoError {
        Ok(())
    } else {
        Err(DnsSdError::from_code(call, code))
    }
}

/// Refuses [`InterfaceIndex::LOCAL_ONLY`] on a daemon that does not
/// implement it, before the call goes down to a layer that would answer
/// "unsupported" about the wrong thing.
///
/// Note it is *not* where [`quiet_compat_warnings`] is called from, even
/// though every daemon call passes through here: by this point the
/// process is long since multi-threaded, and that has to happen in
/// `main`.
///
/// Every operation that reaches a daemon calls this, and calls it *after*
/// its names have been checked, so "that name has a zero byte in it" stays
/// the answer to a bad name on every platform.
fn interface_is_honoured(interface: InterfaceIndex) -> Result<(), DnsSdError> {
    if interface == InterfaceIndex::LOCAL_ONLY && !sys::SUPPORTS_LOCAL_ONLY {
        return Err(DnsSdError::NoLocalOnly(
            "this machine's mDNS daemon cannot advertise or browse on loopback only".to_string(),
        ));
    }
    Ok(())
}

fn c_string(what: &str, value: &str) -> Result<CString, DnsSdError> {
    CString::new(value)
        .map_err(|_| DnsSdError::BadName(format!("{what} cannot contain a zero byte")))
}

/// Reads a C string the daemon owns. Empty for null, which the API only
/// produces on an error callback.
///
/// # Safety
/// `ptr` is null or points at a NUL-terminated string valid for this call.
unsafe fn owned(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

// ------------------------------------------------------------------- the TXT

/// A DNS-SD TXT record: the key/value pairs a service advertises about
/// itself, in the order they arrived.
///
/// For an NMOS node these are `api_ver`, `api_proto`, `api_auth` and the
/// `ver_*` change counters. Keys are matched case-insensitively, as
/// RFC 6763 §6.4 requires.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Txt {
    entries: Vec<(String, String)>,
}

impl Txt {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces one pair.
    pub fn set(&mut self, key: &str, value: &str) -> &mut Self {
        match self
            .entries
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            Some(entry) => entry.1 = value.to_string(),
            None => self.entries.push((key.to_string(), value.to_string())),
        }
        self
    }

    /// The value for `key`, or `None` when the service did not advertise
    /// it. A key present with no `=` reads as an empty value, per
    /// RFC 6763 §6.4.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Every pair, in the order the record carried them.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Reads the wire form: a run of length-prefixed strings, each
    /// `key=value` or a bare `key` (RFC 6763 §6.1).
    ///
    /// Never fails. A TXT record is something a *device* sends us, and a
    /// malformed one is a device being odd rather than a reason to lose
    /// the node it belongs to — so a truncated final string ends the
    /// record and anything unreadable is dropped, in the spirit of
    /// `conventions.md`'s rule that malformed network data is expected
    /// input.
    pub fn parse(bytes: &[u8]) -> Txt {
        let mut entries = Vec::new();
        let mut at = 0usize;
        while at < bytes.len() {
            let len = usize::from(bytes[at]);
            at += 1;
            if len == 0 {
                // The empty string an otherwise-empty TXT record carries.
                continue;
            }
            let end = match at.checked_add(len) {
                Some(end) if end <= bytes.len() => end,
                // Truncated: the daemon told us more than it gave us.
                _ => break,
            };
            let text = String::from_utf8_lossy(&bytes[at..end]);
            at = end;
            match text.split_once('=') {
                Some((key, value)) if !key.is_empty() => {
                    entries.push((key.to_string(), value.to_string()))
                }
                // A bare key is legal and means "present, no value".
                None if !text.is_empty() => entries.push((text.to_string(), String::new())),
                _ => continue,
            }
        }
        Txt { entries }
    }

    /// The wire form, for a registration of our own.
    ///
    /// A pair whose `key=value` would exceed the 255 bytes one TXT string
    /// holds is dropped rather than truncated: half a `ver_snd` counter is
    /// worse than none, and nothing this project advertises comes close to
    /// the limit.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (key, value) in &self.entries {
            let pair = format!("{key}={value}");
            if pair.len() > 255 {
                continue;
            }
            out.push(pair.len() as u8);
            out.extend_from_slice(pair.as_bytes());
        }
        out
    }
}

// -------------------------------------------------------------- the raw handle

/// One live DNS-SD operation. Deallocating it ends the operation: a browse
/// stops reporting, a registration withdraws the service from the network.
struct Handle {
    raw: sys::DNSServiceRef,
}

impl Handle {
    /// The daemon socket, for [`wait_readable`].
    fn fd(&self) -> RawFd {
        // SAFETY: `raw` is a ref the daemon handed us and has not been
        // deallocated — `Handle` owns it for its whole life.
        unsafe { sys::DNSServiceRefSockFD(self.raw) }
    }

    /// Dispatches one message from the daemon to this operation's
    /// callback. **Blocks** if none is waiting, so every caller polls
    /// [`Handle::fd`] first.
    fn process(&self, call: &'static str) -> Result<(), DnsSdError> {
        // SAFETY: as `fd`. The callback the daemon invokes is the one
        // registered with this ref, and its context pointer outlives the
        // handle by construction (see each wrapper's field order).
        check(call, unsafe { sys::DNSServiceProcessResult(self.raw) })
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.raw.is_null() {
            return;
        }
        // SAFETY: called exactly once, from the thread that owns the
        // handle, and nothing uses `raw` afterwards.
        unsafe { sys::DNSServiceRefDeallocate(self.raw) };
    }
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DNSServiceRef")
    }
}

/// Waits until at least one of `fds` has something to read, or `timeout`
/// passes. Returns one flag per fd, in the order given.
///
/// This is what makes a single thread enough for a browse plus a TXT watch
/// per node: `DNSServiceProcessResult` blocks, so nothing calls it until
/// this says that handle has a message waiting.
pub fn wait_readable(fds: &[RawFd], timeout: Duration) -> std::io::Result<Vec<bool>> {
    let mut poll_fds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if poll_fds.is_empty() {
        std::thread::sleep(timeout);
        return Ok(Vec::new());
    }
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `poll` reads and writes exactly `poll_fds.len()` entries
    // through the pointer, and the vector is live for the call.
    let result = unsafe {
        libc::poll(
            poll_fds.as_mut_ptr(),
            poll_fds.len() as libc::nfds_t,
            millis,
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        // A signal during the wait is not a failure; it is a shorter wait.
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(vec![false; fds.len()]);
        }
        return Err(error);
    }
    Ok(poll_fds
        .iter()
        .map(|entry| entry.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
        .collect())
}

// ---------------------------------------------------------------- browsing

/// One instance appearing on, or disappearing from, the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseEvent {
    /// True when the instance appeared, false when it went away.
    pub added: bool,
    /// Which of this machine's interfaces saw it. The same service on a
    /// machine with several networks arrives once per interface, which is
    /// what [`crate::discovery`] de-duplicates.
    pub interface_index: u32,
    /// The instance name, e.g. `bmd_nmos_10-0-0-2:8090`.
    pub name: String,
    /// The service type it was found under, e.g. `_nmos-node._tcp.`.
    pub service_type: String,
    /// The domain, `local.` on a bench.
    pub domain: String,
}

#[derive(Debug, Default)]
struct BrowseSink {
    events: Vec<BrowseEvent>,
    error: Option<i32>,
}

/// A running browse for one service type.
///
/// Field order matters: `handle` is declared first so it is deallocated
/// before `sink`, which the daemon's callback writes through.
#[derive(Debug)]
pub struct Browse {
    handle: Handle,
    sink: Box<BrowseSink>,
}

impl Browse {
    /// Starts browsing `service_type` (e.g. `_nmos-node._tcp`) in `local.`
    /// on one interface.
    ///
    /// One, never all: browsing narrows with advertising (ADR 0020), so a
    /// node found here is a node on the network this machine's own node is
    /// announced on — which is the only network video could be routed over
    /// anyway. An operator who wants to look somewhere else changes the
    /// NMOS link in Settings.
    pub fn start(service_type: &str, interface: InterfaceIndex) -> Result<Browse, DnsSdError> {
        let regtype = c_string("a service type", service_type)?;
        interface_is_honoured(interface)?;
        let mut sink = Box::new(BrowseSink::default());
        let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
        // SAFETY: `regtype` outlives the call (the daemon copies it), and
        // the context pointer is the heap address of `sink`, which lives
        // in the returned struct alongside — and is dropped after — the
        // handle whose callback uses it.
        let code = unsafe {
            sys::DNSServiceBrowse(
                &mut raw,
                0,
                interface.get(),
                regtype.as_ptr(),
                std::ptr::null(),
                browse_reply,
                &mut *sink as *mut BrowseSink as *mut c_void,
            )
        };
        check("DNSServiceBrowse", code)?;
        Ok(Browse {
            handle: Handle { raw },
            sink,
        })
    }

    /// The daemon socket to wait on.
    pub fn fd(&self) -> RawFd {
        self.handle.fd()
    }

    /// Reads whatever the daemon has ready. Call only when
    /// [`wait_readable`] says this fd has something.
    pub fn read(&mut self) -> Result<Vec<BrowseEvent>, DnsSdError> {
        self.handle.process("DNSServiceProcessResult")?;
        if let Some(code) = self.sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceBrowse", code));
        }
        Ok(std::mem::take(&mut self.sink.events))
    }
}

unsafe extern "C" fn browse_reply(
    _sd: sys::DNSServiceRef,
    flags: sys::DNSServiceFlags,
    interface_index: u32,
    error: sys::DNSServiceErrorType,
    name: *const c_char,
    regtype: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: `context` is the pointer given to `DNSServiceBrowse`, which
    // is the heap address of a `BrowseSink` that outlives the operation.
    // The daemon calls back only from inside `DNSServiceProcessResult`, on
    // the one thread that owns both, so this reference is exclusive.
    let sink = unsafe { &mut *(context as *mut BrowseSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    sink.events.push(BrowseEvent {
        added: flags & sys::kDNSServiceFlagsAdd != 0,
        interface_index,
        // SAFETY: the daemon passes NUL-terminated strings it owns for the
        // duration of the callback; `owned` copies them.
        name: unsafe { owned(name) },
        service_type: unsafe { owned(regtype) },
        domain: unsafe { owned(domain) },
    });
}

// ---------------------------------------------------------------- resolving

/// Where a browsed instance actually is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The instance's full DNS name, e.g.
    /// `fake-node._nmos-node._tcp.local.` — the name a TXT watch takes.
    pub fullname: String,
    /// The host it is reachable at. Usually a `.local.` name rather than
    /// an address, even when the instance name has an address in it: the
    /// bench converter advertises `bmd_nmos_10-0-0-2:8090` and resolves to
    /// `IP-Video-Converter-3x3G.local.`, and the resolution is the
    /// authoritative half.
    pub host: String,
    pub port: u16,
    pub txt: Txt,
}

#[derive(Debug, Default)]
struct ResolveSink {
    resolved: Option<Resolved>,
    error: Option<i32>,
}

/// Resolves one browsed instance, waiting up to `timeout`.
///
/// **Blocks**, unlike everything else here, because a caller has nothing
/// to do until it answers and the answer comes off the local link in
/// milliseconds. `Ok(None)` means the timeout passed with no reply —
/// normal for a service that went away between the browse and the resolve.
pub fn resolve(
    name: &str,
    service_type: &str,
    domain: &str,
    interface: InterfaceIndex,
    timeout: Duration,
) -> Result<Option<Resolved>, DnsSdError> {
    let c_name = c_string("a service name", name)?;
    let c_type = c_string("a service type", service_type)?;
    let c_domain = c_string("a domain", domain)?;
    interface_is_honoured(interface)?;
    let mut sink = Box::new(ResolveSink::default());
    let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
    // SAFETY: as `Browse::start` — the strings outlive the call and the
    // context is a heap pointer that outlives `handle` below.
    let code = unsafe {
        sys::DNSServiceResolve(
            &mut raw,
            0,
            interface.get(),
            c_name.as_ptr(),
            c_type.as_ptr(),
            c_domain.as_ptr(),
            resolve_reply,
            &mut *sink as *mut ResolveSink as *mut c_void,
        )
    };
    check("DNSServiceResolve", code)?;
    let handle = Handle { raw };

    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let ready = wait_readable(&[handle.fd()], left).map_err(|e| DnsSdError::Failed {
            call: "poll",
            code: e.raw_os_error().unwrap_or(0),
            detail: e.to_string(),
        })?;
        if ready.first() != Some(&true) {
            continue;
        }
        handle.process("DNSServiceProcessResult")?;
        if let Some(code) = sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceResolve", code));
        }
        if let Some(resolved) = sink.resolved.take() {
            return Ok(Some(resolved));
        }
    }
}

unsafe extern "C" fn resolve_reply(
    _sd: sys::DNSServiceRef,
    _flags: sys::DNSServiceFlags,
    _interface_index: u32,
    error: sys::DNSServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt: *const u8,
    context: *mut c_void,
) {
    // SAFETY: as `browse_reply`.
    let sink = unsafe { &mut *(context as *mut ResolveSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    // SAFETY: the daemon guarantees `txt` points at `txt_len` readable
    // bytes for the duration of the callback.
    let record = unsafe { txt_bytes(txt, txt_len) };
    sink.resolved = Some(Resolved {
        // SAFETY: as `browse_reply`.
        fullname: unsafe { owned(fullname) },
        host: unsafe { owned(hosttarget) },
        // The API documents this as network byte order.
        port: u16::from_be(port),
        txt: Txt::parse(&record),
    });
}

/// Copies a TXT record out of daemon-owned memory.
///
/// # Safety
/// `ptr` points at `len` readable bytes, or `len` is zero.
unsafe fn txt_bytes(ptr: *const u8, len: u16) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(ptr, usize::from(len)) }.to_vec()
}

// ------------------------------------------------------------ addressing

/// Turns a resolved instance's host into an address, scoped to the same
/// interface the resolve happened on.
///
/// **Why this exists rather than handing [`Resolved::host`] to
/// `to_socket_addrs`**: the system resolver answers from every source it
/// has — every interface's mDNS responder, unicast DNS, `/etc/hosts` —
/// with no way to say "only what interface 21 would tell you". A `.local.`
/// name can carry more than one address (this machine's Wi-Fi and its
/// Thunderbolt bridge both know the same node), and an unscoped lookup can
/// return one this machine no longer has, or a link-local IPv6 next to it
/// with no zone id to make it dialable. This project's own bug report
/// (R-26): a controller shown `prawnstar.local:7811` reached for an
/// address the OS resolver handed back that was not the one the mDNS
/// browse — pinned to one interface since R-30 — had just answered on.
///
/// `Ok(None)` when nothing answered within `timeout`, which a caller
/// should treat as "connect by name instead", not as a hard failure: a
/// node the browse just resolved is still real, and losing the ability to
/// *dial* it a moment later is a worse outcome than a name-based connect
/// occasionally guessing wrong.
pub fn resolve_address(
    hostname: &str,
    interface: InterfaceIndex,
    timeout: Duration,
) -> Result<Option<std::net::Ipv4Addr>, DnsSdError> {
    let c_hostname = c_string("a hostname", hostname)?;
    interface_is_honoured(interface)?;
    address_of(&c_hostname, interface, timeout)
}

/// [`resolve_address`] on Apple's implementation: one call that exists to
/// do exactly this.
#[cfg(lunalux_dnssd_bonjour)]
fn address_of(
    c_hostname: &CStr,
    interface: InterfaceIndex,
    timeout: Duration,
) -> Result<Option<std::net::Ipv4Addr>, DnsSdError> {
    let mut sink = Box::new(AddrSink::default());
    let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
    // SAFETY: as `resolve` — `c_hostname` outlives the call and the
    // context is a heap pointer that outlives `handle` below.
    let code = unsafe {
        sys::DNSServiceGetAddrInfo(
            &mut raw,
            0,
            interface.get(),
            sys::kDNSServiceProtocol_IPv4,
            c_hostname.as_ptr(),
            get_addr_info_reply,
            &mut *sink as *mut AddrSink as *mut c_void,
        )
    };
    check("DNSServiceGetAddrInfo", code)?;
    let handle = Handle { raw };

    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let ready = wait_readable(&[handle.fd()], left).map_err(|e| DnsSdError::Failed {
            call: "poll",
            code: e.raw_os_error().unwrap_or(0),
            detail: e.to_string(),
        })?;
        if ready.first() != Some(&true) {
            continue;
        }
        handle.process("DNSServiceProcessResult")?;
        if let Some(code) = sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceGetAddrInfo", code));
        }
        if let Some(address) = sink.address.take() {
            return Ok(Some(address));
        }
    }
}

/// [`resolve_address`] where there is no `DNSServiceGetAddrInfo` — which
/// is every build on `avahi-compat-libdns_sd`, and the fully unlinked
/// build, whose `DNSServiceQueryRecord` stub reports the platform as
/// unsupported exactly as before.
///
/// An `A` record *is* what `DNSServiceGetAddrInfo` reads, and
/// `DNSServiceQueryRecord` takes the same interface index, so the
/// property R-26 needed survives the change of mechanism: the address
/// comes back from the one interface the browse happened on, not from
/// whatever the system resolver would volunteer. IPv4 only, like the call
/// it stands in for.
#[cfg(not(lunalux_dnssd_bonjour))]
fn address_of(
    c_hostname: &CStr,
    interface: InterfaceIndex,
    timeout: Duration,
) -> Result<Option<std::net::Ipv4Addr>, DnsSdError> {
    let mut sink = Box::new(AddrSink::default());
    let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
    // SAFETY: as `resolve` — `c_hostname` outlives the call and the
    // context is a heap pointer that outlives `handle` below.
    let code = unsafe {
        sys::DNSServiceQueryRecord(
            &mut raw,
            0,
            interface.get(),
            c_hostname.as_ptr(),
            sys::kDNSServiceType_A,
            sys::kDNSServiceClass_IN,
            a_record_reply,
            &mut *sink as *mut AddrSink as *mut c_void,
        )
    };
    check("DNSServiceQueryRecord", code)?;
    let handle = Handle { raw };

    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let ready = wait_readable(&[handle.fd()], left).map_err(|e| DnsSdError::Failed {
            call: "poll",
            code: e.raw_os_error().unwrap_or(0),
            detail: e.to_string(),
        })?;
        if ready.first() != Some(&true) {
            continue;
        }
        handle.process("DNSServiceProcessResult")?;
        if let Some(code) = sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceQueryRecord", code));
        }
        if let Some(address) = sink.address.take() {
            return Ok(Some(address));
        }
    }
}

#[derive(Debug, Default)]
struct AddrSink {
    address: Option<std::net::Ipv4Addr>,
    error: Option<i32>,
}

#[cfg(lunalux_dnssd_bonjour)]
unsafe extern "C" fn get_addr_info_reply(
    _sd: sys::DNSServiceRef,
    flags: sys::DNSServiceFlags,
    _interface_index: u32,
    error: sys::DNSServiceErrorType,
    _hostname: *const c_char,
    address: *const libc::sockaddr,
    _ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: as `browse_reply`.
    let sink = unsafe { &mut *(context as *mut AddrSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    // A record going away (the daemon's TTL expiring) arrives without the
    // add flag. There is nothing to do with a withdrawal here: a caller
    // asked once and is not watching, unlike a TXT record.
    if flags & sys::kDNSServiceFlagsAdd == 0 {
        return;
    }
    // SAFETY: `address` points at a `sockaddr` the daemon owns for the
    // duration of the callback. `sa_family` is read first and the larger
    // read only happens once it says `AF_INET`, exactly as `ipv4_of` in
    // `lunalux-net` does for the same shape of pointer.
    let ipv4 = unsafe {
        if address.is_null() || (*address).sa_family as libc::c_int != libc::AF_INET {
            None
        } else {
            let sin = std::ptr::read_unaligned(address as *const libc::sockaddr_in);
            Some(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
        }
    };
    if let Some(ipv4) = ipv4 {
        sink.address = Some(ipv4);
    }
}

/// The four bytes of an `A` record, which is all an address is on the
/// wire. A record going away arrives without the add flag and is not an
/// answer, exactly as in [`get_addr_info_reply`]'s Bonjour equivalent.
#[cfg(not(lunalux_dnssd_bonjour))]
unsafe extern "C" fn a_record_reply(
    _sd: sys::DNSServiceRef,
    flags: sys::DNSServiceFlags,
    _interface_index: u32,
    error: sys::DNSServiceErrorType,
    _fullname: *const c_char,
    _rrtype: u16,
    _rrclass: u16,
    rdlen: u16,
    rdata: *const c_void,
    _ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: as `browse_reply`.
    let sink = unsafe { &mut *(context as *mut AddrSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    if flags & sys::kDNSServiceFlagsAdd == 0 {
        return;
    }
    // SAFETY: the daemon guarantees `rdlen` readable bytes at `rdata`.
    let bytes = unsafe { txt_bytes(rdata as *const u8, rdlen) };
    // Anything but four bytes is not an `A` record. A device sending one
    // is a device being odd, not a reason to fail the lookup — the caller
    // falls back to connecting by name.
    if let Ok(octets) = <[u8; 4]>::try_from(bytes.as_slice()) {
        sink.address = Some(std::net::Ipv4Addr::from(octets));
    }
}

// ------------------------------------------------------------- watching TXT

#[derive(Debug, Default)]
struct TxtSink {
    updates: Vec<Txt>,
    error: Option<i32>,
}

/// A standing query for one instance's TXT record.
///
/// This is the cheap change detection IS-04 peer-to-peer mode is built
/// around: a node bumps `ver_snd` when its sender list changes, the daemon
/// pushes the new TXT record here, and a controller re-reads that one
/// node's API instead of polling every node on the network. Apple's
/// guidance is exactly this — resolve once, then watch the record — rather
/// than holding a resolve open forever.
#[derive(Debug)]
pub struct TxtWatch {
    handle: Handle,
    sink: Box<TxtSink>,
}

impl TxtWatch {
    /// Starts watching the TXT record of `fullname`, as
    /// [`Resolved::fullname`] spells it, on the interface it was found on.
    pub fn start(fullname: &str, interface: InterfaceIndex) -> Result<TxtWatch, DnsSdError> {
        let name = c_string("a service name", fullname)?;
        interface_is_honoured(interface)?;
        let mut sink = Box::new(TxtSink::default());
        let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
        // SAFETY: as `Browse::start`.
        let code = unsafe {
            sys::DNSServiceQueryRecord(
                &mut raw,
                0,
                interface.get(),
                name.as_ptr(),
                sys::kDNSServiceType_TXT,
                sys::kDNSServiceClass_IN,
                query_reply,
                &mut *sink as *mut TxtSink as *mut c_void,
            )
        };
        check("DNSServiceQueryRecord", code)?;
        Ok(TxtWatch {
            handle: Handle { raw },
            sink,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.handle.fd()
    }

    /// Every TXT record the daemon has delivered since the last read, in
    /// order. The last one is the current state.
    pub fn read(&mut self) -> Result<Vec<Txt>, DnsSdError> {
        self.handle.process("DNSServiceProcessResult")?;
        if let Some(code) = self.sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceQueryRecord", code));
        }
        Ok(std::mem::take(&mut self.sink.updates))
    }
}

unsafe extern "C" fn query_reply(
    _sd: sys::DNSServiceRef,
    flags: sys::DNSServiceFlags,
    _interface_index: u32,
    error: sys::DNSServiceErrorType,
    _fullname: *const c_char,
    _rrtype: u16,
    _rrclass: u16,
    rdlen: u16,
    rdata: *const c_void,
    _ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: as `browse_reply`.
    let sink = unsafe { &mut *(context as *mut TxtSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    // A record going away arrives without the add flag. The node itself
    // disappearing is the browse's news to deliver, not this query's, so a
    // removal is simply not an update.
    if flags & sys::kDNSServiceFlagsAdd == 0 {
        return;
    }
    // SAFETY: the daemon guarantees `rdlen` readable bytes at `rdata`.
    let bytes = unsafe { txt_bytes(rdata as *const u8, rdlen) };
    sink.updates.push(Txt::parse(&bytes));
}

// ------------------------------------------------------------- advertising

#[derive(Debug, Default)]
struct RegisterSink {
    name: Option<String>,
    error: Option<i32>,
}

/// How many names one registration will try before it gives up.
///
/// Twenty is far past a bench and far short of a loop: the case this
/// exists for is two or three machines carrying the same operator-typed
/// label, and a number this size can only be reached by something that
/// is not a LunaLux bench at all.
const RENAME_LIMIT: u32 = 20;

/// `Name`, `Name (2)`, `Name (3)` — Bonjour's own spelling for a renamed
/// service, so the two backends produce the same strings and an operator
/// who has seen one bench recognises the other.
fn numbered(name: &str, attempt: u32) -> String {
    if attempt <= 1 {
        name.to_string()
    } else {
        format!("{name} ({attempt})")
    }
}

/// Our own service, advertised for as long as this value lives.
///
/// Dropping it withdraws the service, and the daemon sends the goodbye
/// packet that makes every controller on the link drop the node
/// immediately rather than waiting for a TTL.
#[derive(Debug)]
pub struct Registration {
    handle: Handle,
    sink: Box<RegisterSink>,
    requested_name: String,
}

impl Registration {
    /// Advertises `name` as an instance of `service_type` on `port`, on
    /// one interface, with `txt` as its TXT record.
    ///
    /// **One interface, chosen by the operator** (ADR 0020). What goes out
    /// here is this machine's name and the address of an API that answers
    /// unauthenticated IS-05 PATCHes, so the network it goes out on is not
    /// a detail: it is the whole of LunaLux's security model at this
    /// stage.
    ///
    /// The daemon renames on a conflict — `LunaLux (10.0.0.5) (2)` — and
    /// [`Registration::advertised_name`] reports what it settled on once
    /// the confirmation arrives. That is deliberately *not* refused: two
    /// LunaLux machines on one bench should both be visible, which is the
    /// case this whole sprint exists for.
    ///
    /// **Avahi does not rename** (LX-04, measured: two processes, one
    /// name, the second `DNSServiceRegister` answers
    /// `kDNSServiceErr_NameConflict` on the spot where Bonjour answers
    /// `0` and renames in the callback). Left alone, the promise in the
    /// paragraph above would be false on Linux in the worst way — the
    /// *second* machine simply would not come up. So on that backend this
    /// does the renaming itself, in Bonjour's own `Name (2)` spelling,
    /// and reports the result through the same
    /// [`Registration::advertised_name`]. Callers cannot tell which
    /// daemon renamed, which is the point.
    pub fn start(
        name: &str,
        service_type: &str,
        port: u16,
        txt: &Txt,
        interface: InterfaceIndex,
    ) -> Result<Registration, DnsSdError> {
        // The name first, so "that name has a zero byte in it" is the
        // answer to a bad name on every platform rather than being
        // shadowed by whichever daemon this machine happens to run.
        c_string("a service name", name)?;
        let c_type = c_string("a service type", service_type)?;
        interface_is_honoured(interface)?;
        let record = txt.encode();
        let txt_len = u16::try_from(record.len())
            .map_err(|_| DnsSdError::BadName("that TXT record is too long".to_string()))?;

        for attempt in 1..=RENAME_LIMIT {
            let candidate = numbered(name, attempt);
            let c_name = c_string("a service name", &candidate)?;
            let mut sink = Box::new(RegisterSink::default());
            let mut raw: sys::DNSServiceRef = std::ptr::null_mut();
            // SAFETY: every pointer is either null or valid for the call —
            // the daemon copies the name, type and TXT bytes before
            // returning — and the context is the heap address of `sink`,
            // dropped after `handle`.
            let code = unsafe {
                sys::DNSServiceRegister(
                    &mut raw,
                    0,
                    interface.get(),
                    c_name.as_ptr(),
                    c_type.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    port.to_be(),
                    txt_len,
                    if record.is_empty() {
                        std::ptr::null()
                    } else {
                        record.as_ptr() as *const c_void
                    },
                    Some(register_reply),
                    &mut *sink as *mut RegisterSink as *mut c_void,
                )
            };
            match check("DNSServiceRegister", code) {
                Ok(()) => {
                    return Ok(Registration {
                        handle: Handle { raw },
                        sink,
                        requested_name: candidate,
                    })
                }
                // Bonjour is left exactly as it was: it takes the name,
                // returns success and renames in its own callback, so a
                // synchronous conflict from it is not a case this has
                // ever seen and not one to start guessing about now.
                Err(error) if sys::BONJOUR => return Err(error),
                Err(DnsSdError::Failed { code, .. })
                    if code == sys::kDNSServiceErr_NameConflict => {}
                Err(error) => return Err(error),
            }
        }
        Err(DnsSdError::Failed {
            call: "DNSServiceRegister",
            code: sys::kDNSServiceErr_NameConflict,
            detail: format!(
                "{RENAME_LIMIT} devices on this network are already called {name}, or something \
                 like it"
            ),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.handle.fd()
    }

    /// Reads the daemon's confirmation (or its rename). Call when
    /// [`wait_readable`] says the fd has something.
    pub fn read(&mut self) -> Result<(), DnsSdError> {
        self.handle.process("DNSServiceProcessResult")?;
        if let Some(code) = self.sink.error.take() {
            return Err(DnsSdError::from_code("DNSServiceRegister", code));
        }
        Ok(())
    }

    /// The name the network actually knows this service by: what was
    /// asked for until the daemon confirms, and whatever it renamed to
    /// after that.
    pub fn advertised_name(&self) -> &str {
        self.sink.name.as_deref().unwrap_or(&self.requested_name)
    }

    /// Replaces the TXT record in place — how a `ver_*` counter moves.
    ///
    /// Deliberately not a withdraw-and-re-announce: to everything watching,
    /// that would be this node going away and a new one arriving, which is
    /// the noise the counters exist to avoid.
    pub fn update_txt(&self, txt: &Txt) -> Result<(), DnsSdError> {
        let record = txt.encode();
        let len = u16::try_from(record.len())
            .map_err(|_| DnsSdError::BadName("that TXT record is too long".to_string()))?;
        // SAFETY: the handle is live, and the daemon copies `record`
        // before returning. A null `recordRef` means "the service's own
        // TXT record", which is the one we registered with.
        let code = unsafe {
            sys::DNSServiceUpdateRecord(
                self.handle.raw,
                std::ptr::null_mut(),
                0,
                len,
                if record.is_empty() {
                    std::ptr::null()
                } else {
                    record.as_ptr() as *const c_void
                },
                0,
            )
        };
        check("DNSServiceUpdateRecord", code)
    }
}

unsafe extern "C" fn register_reply(
    _sd: sys::DNSServiceRef,
    _flags: sys::DNSServiceFlags,
    error: sys::DNSServiceErrorType,
    name: *const c_char,
    _regtype: *const c_char,
    _domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: as `browse_reply`.
    let sink = unsafe { &mut *(context as *mut RegisterSink) };
    if error != sys::kDNSServiceErr_NoError {
        sink.error = Some(error);
        return;
    }
    // SAFETY: as `browse_reply`.
    sink.name = Some(unsafe { owned(name) });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R-49's landmine: nothing this module hands an operator names a
    /// terminal command — every variant, and every error code the daemon
    /// can return, in both its sentence and its what-to-do. The command
    /// lives in the log, for developers (`log_daemon_command`).
    #[test]
    fn no_operator_message_names_a_terminal_command() {
        let mut errors = vec![
            DnsSdError::Unsupported("the system's DNS-SD API is not available".into()),
            DnsSdError::NoLocalOnly("Avahi has no loopback-only mode".into()),
            DnsSdError::BadName("a name with a zero byte".into()),
        ];
        errors
            .extend((-65570..=-65537).map(|code| DnsSdError::from_code("DNSServiceBrowse", code)));
        for error in &errors {
            for said in [error.to_string(), error.what_to_do().to_string()] {
                let lower = said.to_ascii_lowercase();
                assert!(
                    !lower.contains("sudo")
                        && !lower.contains("bash ")
                        && !lower.contains("systemctl"),
                    "{error:?} tells an operator to type a command: {said:?}"
                );
            }
        }
        // And the daemon being off still says what to do about it.
        let off = DnsSdError::from_code("DNSServiceBrowse", sys::kDNSServiceErr_ServiceNotRunning);
        if sys::BONJOUR {
            assert!(
                off.what_to_do().contains("mDNSResponder"),
                "{}",
                off.what_to_do()
            );
        } else {
            assert_eq!(
                off.what_to_do(),
                "This machine's discovery service is off.\nInstalling LunaLux again turns it on."
            );
        }
    }

    #[test]
    fn a_txt_record_reads_back_the_pairs_the_bench_converter_advertises() {
        // The record `dns-sd -L` printed for the Blackmagic converter.
        let mut record = Vec::new();
        for pair in [
            "txtvers=1",
            "api_auth=false",
            "api_proto=http",
            "api_ver=v1.0,v1.1,v1.2,v1.3",
            "ver_snd=0",
        ] {
            record.push(pair.len() as u8);
            record.extend_from_slice(pair.as_bytes());
        }

        let txt = Txt::parse(&record);
        assert_eq!(txt.get("api_ver"), Some("v1.0,v1.1,v1.2,v1.3"));
        assert_eq!(txt.get("api_proto"), Some("http"));
        assert_eq!(txt.get("ver_snd"), Some("0"));
        assert_eq!(txt.get("nothing_like_this"), None);
    }

    #[test]
    fn keys_are_matched_without_regard_to_case() {
        let txt = Txt::parse(b"\x0cAPI_VER=v1.3");
        assert_eq!(txt.get("api_ver"), Some("v1.3"));
    }

    #[test]
    fn a_bare_key_is_present_with_an_empty_value() {
        let txt = Txt::parse(b"\x08api_auth");
        assert_eq!(txt.get("api_auth"), Some(""));
    }

    #[test]
    fn a_truncated_record_keeps_what_it_could_read_rather_than_losing_the_node() {
        // Second string claims 40 bytes and delivers 4.
        let mut record = vec![9];
        record.extend_from_slice(b"txtvers=1");
        record.push(40);
        record.extend_from_slice(b"ver_");

        let txt = Txt::parse(&record);
        assert_eq!(txt.get("txtvers"), Some("1"));
        assert_eq!(txt.entries().count(), 1);
    }

    #[test]
    fn an_empty_record_is_one_empty_string_and_no_pairs() {
        assert!(Txt::parse(&[0]).is_empty());
        assert!(Txt::parse(&[]).is_empty());
    }

    #[test]
    fn what_is_encoded_parses_back_to_the_same_pairs() {
        let mut txt = Txt::new();
        txt.set("txtvers", "1")
            .set("api_ver", "v1.3")
            .set("ver_snd", "7");
        assert_eq!(Txt::parse(&txt.encode()), txt);
    }

    /// ADR 0020's rule, as a type: there is no way to ask for "every
    /// interface", because that is what LunaLux was doing by accident.
    #[test]
    fn there_is_no_index_meaning_every_interface() {
        assert_eq!(
            InterfaceIndex::new(0),
            None,
            "0 is the daemon's \"any interface\", and it is the leak"
        );
        assert_eq!(InterfaceIndex::new(21).map(InterfaceIndex::get), Some(21));
        assert_ne!(
            InterfaceIndex::LOCAL_ONLY.get(),
            0,
            "local-only must not collide with any-interface"
        );
    }

    /// The index appears in operator-facing sentences, so its two shapes
    /// have to read as sentences.
    #[test]
    fn an_index_says_which_network_it_means() {
        assert_eq!(InterfaceIndex::LOCAL_ONLY.to_string(), "this machine only");
        assert_eq!(InterfaceIndex::new(21).unwrap().to_string(), "interface 21");
    }

    /// The renamed spellings are Bonjour's, so what an operator reads off
    /// a Linux box matches what they read off a Mac.
    #[test]
    fn a_renamed_service_is_numbered_the_way_bonjour_numbers_one() {
        assert_eq!(numbered("LunaLux (10.0.0.5)", 1), "LunaLux (10.0.0.5)");
        assert_eq!(numbered("LunaLux (10.0.0.5)", 2), "LunaLux (10.0.0.5) (2)");
        assert_eq!(numbered("LunaLux (10.0.0.5)", 7), "LunaLux (10.0.0.5) (7)");
    }

    #[test]
    fn setting_a_key_twice_replaces_it_rather_than_advertising_it_twice() {
        let mut txt = Txt::new();
        txt.set("ver_snd", "1").set("VER_SND", "2");
        assert_eq!(txt.entries().count(), 1);
        assert_eq!(txt.get("ver_snd"), Some("2"));
    }

    #[test]
    fn a_name_with_a_zero_byte_is_refused_before_it_reaches_the_daemon() {
        let error = Registration::start(
            "bad\0name",
            "_nmos-node._tcp",
            7811,
            &Txt::new(),
            InterfaceIndex::LOCAL_ONLY,
        )
        .expect_err("a name with a zero byte cannot be a C string");
        assert!(matches!(error, DnsSdError::BadName(_)));
    }

    /// Same refusal, for the address lookup: a hostname is a string handed
    /// to a C API and has to be checked the same way every other one here
    /// is, rather than trusting `Resolved::host` to always be well-formed.
    #[test]
    fn resolve_address_refuses_a_bad_hostname_before_it_reaches_the_daemon() {
        let error = resolve_address(
            "bad\0host.local.",
            InterfaceIndex::LOCAL_ONLY,
            Duration::from_millis(50),
        )
        .expect_err("a hostname with a zero byte cannot be a C string");
        assert!(matches!(error, DnsSdError::BadName(_)));
    }

    /// A name nothing answers to times out to `Ok(None)` rather than an
    /// error — the same "not yet, not no" contract [`resolve`] keeps, and
    /// the one a caller needs so a resolve that cannot get an address
    /// falls back to connecting by name instead of failing outright.
    /// A build with no DNS-SD linked reports that instead, and Avahi
    /// reports that it has no local-only mode — which this only requires
    /// to be a real answer either way.
    #[test]
    fn resolve_address_for_a_name_nothing_answers_to_does_not_hang_or_panic() {
        let result = resolve_address(
            "r26-nothing-answers-to-this.local.",
            InterfaceIndex::LOCAL_ONLY,
            Duration::from_millis(200),
        );
        match result {
            Ok(None) => {}
            Err(DnsSdError::Unsupported(_)) => {}
            Err(DnsSdError::NoLocalOnly(_)) => {}
            other => panic!("expected a timeout or an unsupported answer: {other:?}"),
        }
    }

    /// LX-04: the refusal that keeps a Linux box from reporting itself as
    /// having no discovery at all because loopback was chosen.
    ///
    /// It is the same assertion on both platforms, read from the same
    /// constant: where the daemon has a local-only mode the call reaches
    /// it, and where it does not the answer names that and nothing wider.
    #[test]
    fn a_daemon_without_local_only_says_so_rather_than_claiming_no_discovery() {
        let error = Registration::start(
            "lx04-local-only-probe",
            "_lunaluxlo._tcp",
            7811,
            &Txt::new(),
            InterfaceIndex::LOCAL_ONLY,
        );
        if sys::SUPPORTS_LOCAL_ONLY {
            assert!(
                !matches!(error, Err(DnsSdError::NoLocalOnly(_))),
                "this daemon has local-only, so nothing may refuse it on those grounds"
            );
            return;
        }
        let Err(DnsSdError::NoLocalOnly(_)) = error else {
            panic!("a daemon with no local-only mode must say that: {error:?}");
        };
    }

    /// The names are checked before the interface is, so a bad name reads
    /// the same on every platform rather than being shadowed by whichever
    /// daemon this machine runs.
    #[test]
    fn a_bad_name_outranks_an_unhonoured_interface() {
        let error = Registration::start(
            "bad\0name",
            "_lunaluxlo._tcp",
            7811,
            &Txt::new(),
            InterfaceIndex::LOCAL_ONLY,
        )
        .expect_err("a name with a zero byte cannot be a C string");
        assert!(matches!(error, DnsSdError::BadName(_)));
    }
}
