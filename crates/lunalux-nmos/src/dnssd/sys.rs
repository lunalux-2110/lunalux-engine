//! The four `dns_sd.h` calls this project makes, and nothing else.
//!
//! Declared here rather than taken as a crate: see the module docs of
//! [`crate::dnssd`] for the dependency argument. Every signature below is
//! transcribed from `/usr/include/dns_sd.h` (Apple's Bonjour API, stable
//! since Mac OS X 10.3 and unchanged in any way that matters since), and
//! the same names and shapes are what `avahi-compat-libdns_sd` exposes on
//! Linux — which is why the safe wrapper above this file is written
//! platform-independently even though only macOS links it today.
//!
//! # Which of these are real, and where that is decided
//!
//! `build.rs` decides, not the target triple. On macOS these symbols live
//! in libSystem, so nothing is linked and the whole API is simply there.
//! On Linux they live in `libdns_sd.so` from `avahi-compat-libdns_sd`,
//! which the build script finds and links — refusing the build with the
//! one apt package named when it is absent, rather than degrading in
//! silence (LX-04). It sets two cfgs:
//!
//! - `lunalux_dnssd` — there is an API to call. Without it every symbol
//!   below is a stub answering `kDNSServiceErr_Unsupported`, which the
//!   wrapper turns into [`crate::dnssd::DnsSdError::Unsupported`]:
//!   discovery reports itself unavailable and the rest of LunaLux carries
//!   on. `LUNALUX_NO_DNSSD=1` is how a machine with no mDNS at all asks
//!   for that deliberately.
//! - `lunalux_dnssd_bonjour` — the backend is Apple's *complete* API.
//!
//! # What avahi-compat does not have (LX-04, measured on the-brain)
//!
//! It is a compatibility layer, not a port, and two gaps matter here.
//! Both were established by calling them rather than by reading about
//! them:
//!
//! - **`DNSServiceGetAddrInfo` does not exist.** Not in its `dns_sd.h`,
//!   not in `libdns_sd.so`'s exported symbols — a build that declared it
//!   unconditionally would fail at the link line. It is therefore
//!   declared only under `lunalux_dnssd_bonjour`, and
//!   [`crate::dnssd::resolve_address`] reaches the same answer on Avahi
//!   through an interface-scoped `A` record query, which is supported.
//! - **The local-only interface index is refused.** The constant is in
//!   its header, but `DNSServiceRegister` and `DNSServiceBrowse` both
//!   answer `kDNSServiceErr_Unsupported` when given it.
//!   [`SUPPORTS_LOCAL_ONLY`] is how the layer above says so in advance
//!   instead of passing it down and reporting the platform as unsupported
//!   when it plainly is not.

#![allow(non_snake_case, non_upper_case_globals)]

use std::os::raw::{c_char, c_int, c_void};

/// An opaque handle to one DNS-SD operation. `dns_sd.h` calls this
/// `DNSServiceRef`, a pointer to an incomplete struct.
pub type DNSServiceRef = *mut c_void;
pub type DNSServiceFlags = u32;
pub type DNSServiceErrorType = i32;

pub const kDNSServiceErr_NoError: DNSServiceErrorType = 0;
/// `kDNSServiceErr_Unknown`. Apple's catch-all — and what
/// `avahi-compat-libdns_sd` answers when it cannot reach `avahi-daemon`
/// at all, where Bonjour would say [`kDNSServiceErr_ServiceNotRunning`]
/// (LX-04, measured by pointing the compat layer at a dead D-Bus socket).
pub const kDNSServiceErr_Unknown: DNSServiceErrorType = -65537;
pub const kDNSServiceErr_Unsupported: DNSServiceErrorType = -65544;
pub const kDNSServiceErr_NameConflict: DNSServiceErrorType = -65548;
pub const kDNSServiceErr_ServiceNotRunning: DNSServiceErrorType = -65563;

/// The service in this browse callback appeared (rather than went away).
pub const kDNSServiceFlagsAdd: DNSServiceFlags = 0x2;

/// This machine and nothing else: registrations made with it never reach
/// a wire, and a browse made with it sees only what this machine has
/// registered. `dns_sd.h` spells it `(uint32_t)-1`.
///
/// It is how a LunaLux configured for loopback still finds its own node,
/// and how this crate's tests browse for a service they registered a
/// moment earlier without announcing anything on the developer's network.
pub const kDNSServiceInterfaceIndexLocalOnly: u32 = u32::MAX;

/// `kDNSServiceProtocol_IPv4` — restricts `DNSServiceGetAddrInfo` to `A`
/// records. This project has no IPv6 story anywhere else, so there is
/// nothing to gain from also asking for `AAAA` and then throwing it away.
///
/// Bonjour-only, like the one call that takes it. The backend without
/// that call asks for the `A` record by [type](kDNSServiceType_A)
/// instead, which is the same restriction said the other way round.
#[cfg(lunalux_dnssd_bonjour)]
pub const kDNSServiceProtocol_IPv4: u32 = 0x01;

// There is deliberately no `kDNSServiceInterfaceIndexAny` here. It is 0,
// and it means "every interface the daemon has" — Wi-Fi, Thunderbolt
// bridges, guest networks, anything plugged in. ADR 0020 rules that out
// for both advertising and browsing: NMOS runs on exactly one named
// interface, so announcing this machine's identity and API endpoint onto
// networks nobody nominated cannot happen by passing the wrong constant.
// [`crate::dnssd::InterfaceIndex::new`] refuses 0 for the same reason.

/// DNS record type 16, `TXT`. What a node's `ver_*` counters live in.
pub const kDNSServiceType_TXT: u16 = 16;
/// DNS record type 1, `A` — one IPv4 address. Queried directly where
/// `DNSServiceGetAddrInfo` is absent; it is the record that call reads.
#[cfg(not(lunalux_dnssd_bonjour))]
pub const kDNSServiceType_A: u16 = 1;
/// DNS class 1, `IN` (the Internet class).
pub const kDNSServiceClass_IN: u16 = 1;

pub type DNSServiceBrowseReply = unsafe extern "C" fn(
    sdRef: DNSServiceRef,
    flags: DNSServiceFlags,
    interfaceIndex: u32,
    errorCode: DNSServiceErrorType,
    serviceName: *const c_char,
    regtype: *const c_char,
    replyDomain: *const c_char,
    context: *mut c_void,
);

pub type DNSServiceResolveReply = unsafe extern "C" fn(
    sdRef: DNSServiceRef,
    flags: DNSServiceFlags,
    interfaceIndex: u32,
    errorCode: DNSServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txtLen: u16,
    txtRecord: *const u8,
    context: *mut c_void,
);

pub type DNSServiceQueryRecordReply = unsafe extern "C" fn(
    sdRef: DNSServiceRef,
    flags: DNSServiceFlags,
    interfaceIndex: u32,
    errorCode: DNSServiceErrorType,
    fullname: *const c_char,
    rrtype: u16,
    rrclass: u16,
    rdlen: u16,
    rdata: *const c_void,
    ttl: u32,
    context: *mut c_void,
);

pub type DNSServiceRegisterReply = unsafe extern "C" fn(
    sdRef: DNSServiceRef,
    flags: DNSServiceFlags,
    errorCode: DNSServiceErrorType,
    name: *const c_char,
    regtype: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
);

#[cfg(lunalux_dnssd_bonjour)]
pub type DNSServiceGetAddrInfoReply = unsafe extern "C" fn(
    sdRef: DNSServiceRef,
    flags: DNSServiceFlags,
    interfaceIndex: u32,
    errorCode: DNSServiceErrorType,
    hostname: *const c_char,
    address: *const libc::sockaddr,
    ttl: u32,
    context: *mut c_void,
);

#[cfg(lunalux_dnssd)]
extern "C" {
    /// `DNSServiceBrowse(3)` — ask the daemon to report instances of
    /// `regtype` as they appear and disappear. Runs until the ref is
    /// deallocated.
    pub fn DNSServiceBrowse(
        sdRef: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interfaceIndex: u32,
        regtype: *const c_char,
        domain: *const c_char,
        callBack: DNSServiceBrowseReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;

    /// `DNSServiceResolve(3)` — turn one browsed instance into the host,
    /// port and TXT record it is actually reachable at.
    pub fn DNSServiceResolve(
        sdRef: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interfaceIndex: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        callBack: DNSServiceResolveReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;

    /// `DNSServiceQueryRecord(3)` — watch one DNS record. Used for the TXT
    /// record of an already-resolved node, which is how a controller sees
    /// a `ver_*` counter move without polling the Node API.
    pub fn DNSServiceQueryRecord(
        sdRef: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interfaceIndex: u32,
        fullname: *const c_char,
        rrtype: u16,
        rrclass: u16,
        callBack: DNSServiceQueryRecordReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;

    /// `DNSServiceRegister(3)` — advertise a service of our own. The
    /// registration lasts exactly as long as the ref.
    pub fn DNSServiceRegister(
        sdRef: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interfaceIndex: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txtLen: u16,
        txtRecord: *const c_void,
        callBack: Option<DNSServiceRegisterReply>,
        context: *mut c_void,
    ) -> DNSServiceErrorType;

    /// `DNSServiceUpdateRecord(3)` — replace the TXT record of a live
    /// registration in place, without withdrawing and re-announcing the
    /// service (which every controller watching would see as the node
    /// going away and coming back).
    pub fn DNSServiceUpdateRecord(
        sdRef: DNSServiceRef,
        recordRef: *mut c_void,
        flags: DNSServiceFlags,
        rdlen: u16,
        rdata: *const c_void,
        ttl: u32,
    ) -> DNSServiceErrorType;

    /// `DNSServiceRefSockFD(3)` — the socket to the daemon, for a caller
    /// that wants to wait on several operations at once instead of
    /// blocking in `DNSServiceProcessResult`.
    pub fn DNSServiceRefSockFD(sdRef: DNSServiceRef) -> c_int;

    /// `DNSServiceProcessResult(3)` — read one message from the daemon and
    /// dispatch it to the callback. Blocks if nothing is waiting, which is
    /// why every caller here polls the fd first.
    pub fn DNSServiceProcessResult(sdRef: DNSServiceRef) -> DNSServiceErrorType;

    /// `DNSServiceRefDeallocate(3)` — end the operation. For a browse this
    /// stops the reports; for a registration it withdraws the service.
    pub fn DNSServiceRefDeallocate(sdRef: DNSServiceRef);
}

// `DNSServiceGetAddrInfo(3)`, which only Apple's implementation has.
//
// Declared apart from the rest because `avahi-compat-libdns_sd` does not
// export it: linking a call to it on a Linux box is an undefined symbol,
// not a runtime error. `crate::dnssd::resolve_address` uses it where it
// exists and an `A` record query where it does not, so callers see one
// behaviour on both.
#[cfg(lunalux_dnssd_bonjour)]
extern "C" {
    /// `DNSServiceGetAddrInfo(3)` — turn a hostname into the address it
    /// resolves to *on this interface*, the way [`DNSServiceResolve`]'s
    /// `hosttarget` needs to be turned into something a socket can dial.
    /// The interface scoping is the whole reason this is called rather
    /// than handing the hostname to the system resolver: a `.local.` name
    /// answered over one interface can still resolve, unscoped, to an
    /// address this machine no longer has on another (R-26).
    pub fn DNSServiceGetAddrInfo(
        sdRef: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interfaceIndex: u32,
        protocol: u32,
        hostname: *const c_char,
        callBack: DNSServiceGetAddrInfoReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
}

#[cfg(not(lunalux_dnssd))]
mod unsupported {
    use super::*;

    /// # Safety
    /// Never dereferences anything: the platform has no DNS-SD daemon
    /// bound here, so the call fails before touching an argument.
    pub unsafe fn DNSServiceBrowse(
        _sdRef: *mut DNSServiceRef,
        _flags: DNSServiceFlags,
        _interfaceIndex: u32,
        _regtype: *const c_char,
        _domain: *const c_char,
        _callBack: DNSServiceBrowseReply,
        _context: *mut c_void,
    ) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    /// The argument count is `dns_sd.h`'s, transcribed; a stub that
    /// disagreed with the real symbol's shape would defeat its purpose.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn DNSServiceResolve(
        _sdRef: *mut DNSServiceRef,
        _flags: DNSServiceFlags,
        _interfaceIndex: u32,
        _name: *const c_char,
        _regtype: *const c_char,
        _domain: *const c_char,
        _callBack: DNSServiceResolveReply,
        _context: *mut c_void,
    ) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    /// The argument count is `dns_sd.h`'s, transcribed; a stub that
    /// disagreed with the real symbol's shape would defeat its purpose.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn DNSServiceQueryRecord(
        _sdRef: *mut DNSServiceRef,
        _flags: DNSServiceFlags,
        _interfaceIndex: u32,
        _fullname: *const c_char,
        _rrtype: u16,
        _rrclass: u16,
        _callBack: DNSServiceQueryRecordReply,
        _context: *mut c_void,
    ) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn DNSServiceRegister(
        _sdRef: *mut DNSServiceRef,
        _flags: DNSServiceFlags,
        _interfaceIndex: u32,
        _name: *const c_char,
        _regtype: *const c_char,
        _domain: *const c_char,
        _host: *const c_char,
        _port: u16,
        _txtLen: u16,
        _txtRecord: *const c_void,
        _callBack: Option<DNSServiceRegisterReply>,
        _context: *mut c_void,
    ) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    pub unsafe fn DNSServiceUpdateRecord(
        _sdRef: DNSServiceRef,
        _recordRef: *mut c_void,
        _flags: DNSServiceFlags,
        _rdlen: u16,
        _rdata: *const c_void,
        _ttl: u32,
    ) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    pub unsafe fn DNSServiceRefSockFD(_sdRef: DNSServiceRef) -> c_int {
        -1
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    pub unsafe fn DNSServiceProcessResult(_sdRef: DNSServiceRef) -> DNSServiceErrorType {
        kDNSServiceErr_Unsupported
    }

    /// # Safety
    /// See [`DNSServiceBrowse`].
    pub unsafe fn DNSServiceRefDeallocate(_sdRef: DNSServiceRef) {}
}

#[cfg(not(lunalux_dnssd))]
pub use unsupported::*;

/// Whether this build can talk to a DNS-SD daemon at all.
pub const SUPPORTED: bool = cfg!(lunalux_dnssd);

/// Whether this build's DNS-SD is Apple's own implementation rather than
/// `avahi-compat-libdns_sd`.
///
/// The two are the same API and very nearly the same behaviour; where
/// they differ, this is what says which one is underneath — the daemon to
/// name in an operator's error message included.
pub const BONJOUR: bool = cfg!(lunalux_dnssd_bonjour);

/// Whether this build's daemon honours [the local-only interface
/// index](kDNSServiceInterfaceIndexLocalOnly).
///
/// True on Apple's implementation, false on `avahi-compat-libdns_sd`,
/// which answers `kDNSServiceErr_Unsupported` to both a registration and
/// a browse made with it. A machine whose NMOS link is loopback therefore
/// has no mDNS on Avahi — worth saying plainly at the point of the call,
/// because "unsupported" about a Linux box that is running avahi-daemon
/// and discovering devices over its media NIC reads as a lie otherwise.
pub const SUPPORTS_LOCAL_ONLY: bool = BONJOUR;
