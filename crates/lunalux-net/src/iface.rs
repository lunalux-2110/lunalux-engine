//! Interface enumeration: what NICs exist, which are up, what they can do.
//!
//! Tools and the future Settings app ask "what's 10G, what's up, what's the
//! MTU"; the RX path asks "which local address do I join this group on".
//! Both are answered here, from `getifaddrs(3)` plus one `SIOCGIFMTU` ioctl
//! per interface. There is no std equivalent for either — this is the
//! crate's justification for the `libc` dependency.

use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::ptr;

use socket2::{Domain, Socket, Type};

use crate::error::NetError;

/// The `SIOCGIFMTU` ioctl request number.
///
/// Hard-coded per platform rather than taken from `libc` because the
/// constant is not exposed for every target we build on. Both values are
/// fixed kernel ABI: Linux `include/uapi/linux/sockios.h` defines `0x8921`;
/// Darwin `sys/sockio.h` defines `_IOWR('i', 51, struct ifreq)`, which
/// encodes to `0xc020_6933` for the 32-byte Darwin `ifreq`.
#[cfg(target_os = "linux")]
const SIOCGIFMTU: libc::c_ulong = 0x8921;
#[cfg(target_vendor = "apple")]
const SIOCGIFMTU: libc::c_ulong = 0xc020_6933;

/// A `struct ifreq` big enough for every platform we target.
///
/// Declared locally instead of using `libc::ifreq` because the union member
/// layout differs across targets and we only ever read `ifr_mtu`, which is
/// the first member of the union (an `int`) on both Linux and Darwin. The
/// payload is sized to the largest `ifreq` we care about (Linux, 40 bytes
/// total) so the kernel can never write past it.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[repr(C)]
struct IfReq {
    name: [libc::c_char; libc::IF_NAMESIZE],
    payload: [u8; 24],
}

/// What an interface says about itself, decoded from `ifa_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InterfaceFlags {
    /// `IFF_UP`: administratively enabled.
    pub is_up: bool,
    /// `IFF_RUNNING`: the driver believes the link is usable (cable in).
    pub is_running: bool,
    /// `IFF_LOOPBACK`.
    pub is_loopback: bool,
    /// `IFF_MULTICAST`: the interface can carry multicast. Notably *false*
    /// for Linux's `lo`, which is why multicast-on-loopback tests skip
    /// there — see `tests/loopback_rx.rs`.
    pub supports_multicast: bool,
}

/// One network interface as the OS describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    /// Kernel name (`en0`, `eth0`, `lo0`, …).
    pub name: String,
    /// Kernel interface index, as used by `IP_ADD_MEMBERSHIP` with
    /// `ip_mreqn` and by IPv6 scope IDs. Never 0 for a real interface.
    pub index: u32,
    /// IPv4 addresses assigned to the interface, in `getifaddrs` order.
    pub ipv4: Vec<Ipv4Addr>,
    /// The subnet mask that goes with each entry of [`Interface::ipv4`], at
    /// the same index. `255.255.255.255` (a /32, no other host on the same
    /// wire) for any address whose `ifa_netmask` the kernel did not hand
    /// back — a conservative default that under-reports a subnet collision
    /// rather than inventing one.
    pub netmask: Vec<Ipv4Addr>,
    /// Decoded `ifa_flags`.
    pub flags: InterfaceFlags,
    /// Link MTU, or `None` if the `SIOCGIFMTU` ioctl was refused.
    pub mtu: Option<u32>,
    /// The interface's 48-bit hardware (MAC) address, or `None` for an
    /// interface that has none — loopback, tunnels, and anything whose
    /// link-layer address is not 6 bytes.
    ///
    /// Read from the same `getifaddrs` walk as everything else here (the
    /// `AF_LINK` entry on Darwin, `AF_PACKET` on Linux). M4-02 needs it
    /// for one thing: RFC 7273's `a=ts-refclk:localmac=<mac>`, which is
    /// how a free-running sender *identifies* the clock it is free-running
    /// on, so that a receiver can tell two streams off one sender's clock
    /// from two streams off two.
    pub mac: Option<[u8; 6]>,
}

impl Interface {
    /// The address to hand to an IPv4 multicast join for this interface.
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4.first().copied()
    }

    /// This interface's MAC formatted the way RFC 7273 spells one:
    /// six upper-case hex octets separated by dashes.
    pub fn mac_string(&self) -> Option<String> {
        self.mac.map(|m| {
            let mut s = String::with_capacity(17);
            for (i, byte) in m.iter().enumerate() {
                if i > 0 {
                    s.push('-');
                }
                s.push_str(&format!("{byte:02X}"));
            }
            s
        })
    }

    /// Up, running, and able to carry multicast — the precondition for
    /// receiving a 2110 flow on it.
    pub fn is_usable_for_multicast(&self) -> bool {
        self.flags.is_up && self.flags.is_running && self.flags.supports_multicast
    }

    /// The network prefix [`Interface::primary_ipv4`] sits on, and the mask
    /// that produced it.
    ///
    /// This is what a same-subnet foot-gun check needs — two interfaces
    /// whose addresses both fall in `10.0.0.0/24` is a configuration macOS
    /// resolves by guessing which one traffic leaves by, and this is the
    /// arithmetic behind naming that (R-26). `None` when the interface has
    /// no address at all.
    pub fn primary_network(&self) -> Option<(Ipv4Addr, Ipv4Addr)> {
        let addr = self.primary_ipv4()?;
        let mask = self.netmask.first().copied().unwrap_or(Ipv4Addr::BROADCAST);
        let network = Ipv4Addr::from(u32::from(addr) & u32::from(mask));
        Some((network, mask))
    }
}

/// How a caller names the interface a socket should use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InterfaceSelector {
    /// Let the kernel pick (`INADDR_ANY`) — fine for a single-homed host,
    /// wrong for anything with a media network and a management network,
    /// which is every real 2110 deployment.
    #[default]
    Default,
    /// By kernel name, e.g. `en7`.
    Name(String),
    /// By kernel index.
    Index(u32),
    /// By one of the interface's IPv4 addresses.
    Address(Ipv4Addr),
}

/// An [`InterfaceSelector`] resolved against the live interface list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedInterface {
    /// Empty for [`InterfaceSelector::Default`].
    pub name: String,
    /// 0 for [`InterfaceSelector::Default`].
    pub index: u32,
    /// `INADDR_ANY` for [`InterfaceSelector::Default`]; this is what the
    /// IPv4 multicast join options take.
    pub addr: Ipv4Addr,
}

impl InterfaceSelector {
    pub(crate) fn resolve(&self) -> Result<ResolvedInterface, NetError> {
        let matched = match self {
            InterfaceSelector::Default => {
                return Ok(ResolvedInterface {
                    name: String::new(),
                    index: 0,
                    addr: Ipv4Addr::UNSPECIFIED,
                })
            }
            InterfaceSelector::Name(name) => {
                let all = list_interfaces()?;
                match all.iter().find(|i| &i.name == name) {
                    Some(found) => found.clone(),
                    // The refusal names what this host does have, so a Mac
                    // name typed at a Linux box is corrected in one line
                    // instead of sending the operator to `ip link`.
                    None => {
                        return Err(NetError::InterfaceNotFound {
                            name: name.clone(),
                            available: usable_interface_names(&all),
                        })
                    }
                }
            }
            InterfaceSelector::Index(index) => list_interfaces()?
                .into_iter()
                .find(|i| i.index == *index)
                .ok_or(NetError::InterfaceIndexNotFound { index: *index })?,
            InterfaceSelector::Address(addr) => list_interfaces()?
                .into_iter()
                .find(|i| i.ipv4.contains(addr))
                .ok_or(NetError::InterfaceAddressNotFound { addr: *addr })?,
        };
        let addr = matched
            .primary_ipv4()
            .ok_or_else(|| NetError::InterfaceHasNoIpv4 {
                name: matched.name.clone(),
            })?;
        Ok(ResolvedInterface {
            name: matched.name,
            index: matched.index,
            addr,
        })
    }
}

/// Decode `ifa_flags` into the four bits we care about.
///
/// Split out from the FFI walk so it can be tested without a kernel.
fn decode_flags(flags: u32) -> InterfaceFlags {
    let has = |bit: libc::c_int| flags & (bit as u32) != 0;
    InterfaceFlags {
        is_up: has(libc::IFF_UP),
        is_running: has(libc::IFF_RUNNING),
        is_loopback: has(libc::IFF_LOOPBACK),
        supports_multicast: has(libc::IFF_MULTICAST),
    }
}

/// Every interface the OS reports, in `getifaddrs` order.
///
/// Interfaces with no IPv4 address are included (with an empty `ipv4`) —
/// callers diagnosing "why can't I see my stream" need to know the NIC
/// exists but has no address.
pub fn list_interfaces() -> Result<Vec<Interface>, NetError> {
    let raw = raw_interfaces().map_err(|source| NetError::EnumerateInterfaces { source })?;

    // One scratch socket for every MTU ioctl; failures are non-fatal.
    let scratch = Socket::new(Domain::IPV4, Type::DGRAM, None).ok();

    Ok(raw
        .into_iter()
        .map(|(name, flags, ipv4, netmask, mac)| {
            let index = if_nametoindex(&name);
            let mtu = scratch.as_ref().and_then(|s| interface_mtu(s, &name));
            Interface {
                index,
                ipv4,
                netmask,
                flags: decode_flags(flags),
                mtu,
                // An all-zero hardware address is not a hardware address:
                // Linux's `lo` reports six zero bytes where macOS's `lo0`
                // reports no link-layer address at all. Normalising here
                // means `Some` always means "this interface told us who it
                // is" on every platform, and keeps a half-decoded
                // `sockaddr` reading as zero from sailing through as a
                // plausible-looking MAC.
                mac: mac.filter(|m| *m != [0u8; 6]),
                name,
            }
        })
        .collect())
}

/// The interface with this kernel name, if any.
pub fn find_interface(name: &str) -> Result<Option<Interface>, NetError> {
    Ok(list_interfaces()?.into_iter().find(|i| i.name == name))
}

/// ST 2110-10 §6.4's Extended UDP Size Limit: the largest datagram a
/// LunaLux receiver may advertise it takes (ADR 0035 decision 4) — a
/// 9000-byte jumbo frame's payload less 40 bytes of IPv6 headroom.
pub const EXTENDED_UDP_SIZE_LIMIT: u32 = 8960;

/// The link MTU a media interface needs before this machine advertises
/// [`EXTENDED_UDP_SIZE_LIMIT`] instead of saying nothing (ADR 0035
/// decision 4): the standard jumbo-frame size.
pub const JUMBO_MTU: u32 = 9000;

/// What this machine's own receiver cap is (ADR 0035 decision 4), for an
/// interface whose link MTU is `mtu` — `None` if it could not be read, or
/// belongs to no interface at all.
///
/// `None` here is the standard default: ST 2110-10 §6.3's 1460 octets,
/// taken by advertising nothing at all, exactly as an SDP that says
/// nothing about `MAXUDP` means the same thing to a receiver reading it.
/// `Some(`[`EXTENDED_UDP_SIZE_LIMIT`]`)` is what a jumbo-capable interface
/// advertises instead. Never negotiated automatically (ADR 0035 "Not
/// decided here") — this is only ever the largest a machine *could* take.
pub fn max_udp_cap(mtu: Option<u32>) -> Option<u32> {
    mtu.filter(|&mtu| mtu >= JUMBO_MTU)
        .map(|_| EXTENDED_UDP_SIZE_LIMIT)
}

/// The names worth suggesting when someone asks for an interface that is
/// not here: the ones that could actually carry a 2110 flow.
///
/// Loopback and down interfaces are filtered out deliberately. A list that
/// includes every `docker0`, `veth…` and `lo` is a haystack, and the whole
/// value of naming alternatives is that the right answer is visible in it.
fn usable_interface_names(all: &[Interface]) -> Vec<String> {
    all.iter()
        .filter(|i| i.is_usable_for_multicast() && !i.flags.is_loopback)
        .map(|i| i.name.clone())
        .collect()
}

/// Kernel names of the interfaces that carry a default route (`0.0.0.0/0`).
///
/// This is the one signal a machine gives for free about *what an interface
/// is for*. A 2110 media network is an island: it has no gateway, because
/// there is nowhere for a gateway to go. The management network is the one
/// with the default route on it, because that is the one that reaches the
/// world. So "not the default route's interface" is a much better first
/// guess at the media NIC than kernel order is — see
/// [`crate::iface`]'s callers in `lunalux-config`.
///
/// It is a *hint*, never a rule. Returning an empty list is always a legal
/// answer and means "no opinion": a single-homed laptop's only NIC holds
/// the default route and is still the right choice, and a host with policy
/// routing may have no `0.0.0.0/0` entry at all.
///
/// # Platforms
///
/// **Linux** reads `/proc/net/route`, which is a stable, documented text
/// interface and needs no privilege, no netlink socket and no new
/// dependency.
///
/// **macOS and the other BSDs** ask the kernel which way it would send an
/// off-link packet: a UDP socket `connect`ed to a documentation address
/// (TEST-NET-1, RFC 5737) sends nothing, and `getsockname` then says which
/// local address the default route leaves from; the interface holding that
/// address is the answer. No privilege, no packet, no new dependency — and
/// no `sysctl` `NET_RT_DUMP` walk over variable-length `rt_msghdr` records,
/// which is the one other way to ask. It names the *primary* default route
/// only: a Mac with a second, scoped default on another NIC reports the
/// first. That is the one the kernel uses, and the one that matters here.
///
/// LX-03 left macOS out, to keep a first run on every Mac choosing what it
/// always had. OBS-08 is the Mac wanting it: a LunaLux source added in OBS
/// on the project's own bench joined on the management NIC, and the rule
/// that chooses a new source's interface has to be the rule Bench's first
/// run uses, or the two disagree about which NIC is the media network.
///
/// **Anywhere else** this returns an empty list — no opinion.
pub fn default_route_interfaces() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        parse_proc_net_route(&std::fs::read_to_string("/proc/net/route").unwrap_or_default())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        default_route_source()
            .and_then(|address| {
                let interfaces = list_interfaces().ok()?;
                holding(&interfaces, address)
            })
            .into_iter()
            .collect()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// The local address the kernel would send an off-link packet from, if it
/// has anywhere to send one.
#[cfg(all(unix, not(target_os = "linux")))]
fn default_route_source() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // With no default route this fails with ENETUNREACH, which is the
    // honest "no opinion".
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(address) if !address.is_unspecified() => Some(address),
        _ => None,
    }
}

/// The non-loopback interface that holds `address`, by kernel name.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn holding(interfaces: &[Interface], address: Ipv4Addr) -> Option<String> {
    interfaces
        .iter()
        .find(|i| !i.flags.is_loopback && i.ipv4.contains(&address))
        .map(|i| i.name.clone())
}

/// The interface names holding a default route, out of `/proc/net/route`'s
/// text.
///
/// Split from the file read so the parsing is testable without a kernel —
/// including the malformed and truncated lines a `/proc` read can hand back
/// while the routing table is changing under it.
///
/// Format (`net/ipv4/fib_trie.c`'s seq_file): a header line, then one route
/// per line, tab-separated. Field 0 is the interface, 1 the destination and
/// 7 the mask, both as little-endian hex. A default route is destination
/// `00000000` with mask `00000000`.
#[cfg(target_os = "linux")]
fn parse_proc_net_route(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let is_zero = |hex: &str| u32::from_str_radix(hex, 16) == Ok(0);
        if is_zero(fields[1]) && is_zero(fields[7]) && !out.contains(&fields[0].to_string()) {
            out.push(fields[0].to_string());
        }
    }
    out
}

/// Walk `getifaddrs` once, aggregating addresses per interface name.
///
/// Returns `(name, ifa_flags, ipv4 addresses, their netmasks, mac)` in
/// first-seen order. The netmask vector is index-aligned with the address
/// one: entry `i` of each describes the same `ifa_addr`/`ifa_netmask` pair.
type RawInterface = (String, u32, Vec<Ipv4Addr>, Vec<Ipv4Addr>, Option<[u8; 6]>);

fn raw_interfaces() -> io::Result<Vec<RawInterface>> {
    let mut list: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `getifaddrs` writes a linked list pointer into `list` on
    // success and touches nothing else. We free it exactly once below,
    // after the walk, and never return early in between.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let mut order: Vec<RawInterface> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();

    let mut cur = list;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node of the list `getifaddrs` just
        // built; it stays valid until `freeifaddrs`. `ifa_name` is a
        // NUL-terminated string owned by that allocation.
        let (name, flags, addr, netmask) = unsafe {
            let node = &*cur;
            cur = node.ifa_next;
            let name = CStr::from_ptr(node.ifa_name).to_string_lossy().into_owned();
            (name, node.ifa_flags as u32, node.ifa_addr, node.ifa_netmask)
        };

        let slot = match seen.get(&name) {
            Some(&i) => i,
            None => {
                seen.insert(name.clone(), order.len());
                order.push((name, flags, Vec::new(), Vec::new(), None));
                order.len() - 1
            }
        };
        // Flags are per-interface, but only the entry that carries them
        // first is authoritative; later entries for the same interface
        // repeat them, so OR-ing would be wrong. Keep the first.
        if let Some(v4) = ipv4_of(addr) {
            order[slot].2.push(v4);
            // `ifa_netmask` is a sibling field of the same node, so it
            // describes the address just pushed — index-aligned by
            // construction rather than matched up afterwards. Missing or
            // unreadable falls back to a /32: under-reporting a shared
            // subnet is the safe direction for a check that exists to warn
            // about one.
            order[slot]
                .3
                .push(ipv4_of(netmask).unwrap_or(Ipv4Addr::BROADCAST));
        }
        // The link-layer entry is a separate node of the same list, so the
        // MAC arrives on its own pass over this interface's name.
        if let Some(mac) = mac_of(addr) {
            order[slot].4 = Some(mac);
        }
    }

    // SAFETY: `list` is exactly what `getifaddrs` returned and has not been
    // freed yet; the walk above only read from it.
    unsafe { libc::freeifaddrs(list) };
    Ok(order)
}

/// Extract an IPv4 address from a `sockaddr`, if that's what it is.
fn ipv4_of(addr: *const libc::sockaddr) -> Option<Ipv4Addr> {
    if addr.is_null() {
        return None;
    }
    // SAFETY: `addr` points to a `sockaddr` inside the `getifaddrs`
    // allocation. We read `sa_family` first and only reinterpret as
    // `sockaddr_in` once it says `AF_INET`, which guarantees the larger
    // read is in bounds. Unaligned reads keep this sound regardless of how
    // the kernel packed the list.
    unsafe {
        if (*addr).sa_family as libc::c_int != libc::AF_INET {
            return None;
        }
        let sin = ptr::read_unaligned(addr as *const libc::sockaddr_in);
        Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
    }
}

/// Extract a 48-bit hardware address from a `sockaddr`, if that's what it
/// is: the `AF_LINK` node `getifaddrs` emits for each interface on Darwin.
///
/// The address does not sit at a fixed offset — a `sockaddr_dl` packs the
/// interface *name* and then the link address into one variable-length
/// `sdl_data` tail — so the walk is: check the family, read the two
/// lengths, and only then read the address, having proved it lies inside
/// the `sdl_len` bytes the kernel says this node occupies.
#[cfg(target_vendor = "apple")]
fn mac_of(addr: *const libc::sockaddr) -> Option<[u8; 6]> {
    if addr.is_null() {
        return None;
    }
    // The offset of `sdl_data` within `sockaddr_dl`, computed from a local
    // of that type rather than hard-coded, so a platform that lays the
    // header out differently is still read correctly. `addr_of!` on an
    // uninitialized local forms a pointer without reading through it.
    let probe = std::mem::MaybeUninit::<libc::sockaddr_dl>::uninit();
    let probe_base = probe.as_ptr();
    // SAFETY: `probe_base` points at a live (if uninitialized) local of
    // exactly this type, so the field pointer is in bounds; nothing is
    // dereferenced, only its address taken.
    let data_offset =
        unsafe { ptr::addr_of!((*probe_base).sdl_data) as usize - probe_base as usize };

    // SAFETY: `addr` points to a `sockaddr` inside the `getifaddrs`
    // allocation, which is at least `sa_len` bytes long. `sa_family` is
    // read first and the three length fields only once it says `AF_LINK`;
    // every subsequent byte read is bounds-checked against `sdl_len`, the
    // kernel's own statement of this node's size. Unaligned reads
    // throughout, because nothing promises how the list was packed.
    unsafe {
        if (*addr).sa_family as libc::c_int != libc::AF_LINK {
            return None;
        }
        let dl = addr as *const libc::sockaddr_dl;
        let total = ptr::addr_of!((*dl).sdl_len).read_unaligned() as usize;
        let name_len = ptr::addr_of!((*dl).sdl_nlen).read_unaligned() as usize;
        let addr_len = ptr::addr_of!((*dl).sdl_alen).read_unaligned() as usize;
        if addr_len != 6 || data_offset + name_len + addr_len > total {
            return None;
        }
        let base = (addr as *const u8).add(data_offset + name_len);
        let mut mac = [0u8; 6];
        for (i, byte) in mac.iter_mut().enumerate() {
            *byte = base.add(i).read_unaligned();
        }
        Some(mac)
    }
}

/// The Linux spelling of the same thing: an `AF_PACKET` node carrying a
/// fixed-layout `sockaddr_ll`.
#[cfg(target_os = "linux")]
fn mac_of(addr: *const libc::sockaddr) -> Option<[u8; 6]> {
    if addr.is_null() {
        return None;
    }
    // SAFETY: as `ipv4_of` — `sa_family` is read first and the larger
    // read only happens once it says `AF_PACKET`, which guarantees the
    // node really is a `sockaddr_ll`. Unaligned, for the same reason.
    unsafe {
        if (*addr).sa_family as libc::c_int != libc::AF_PACKET {
            return None;
        }
        let ll = ptr::read_unaligned(addr as *const libc::sockaddr_ll);
        if ll.sll_halen != 6 {
            return None;
        }
        Some([
            ll.sll_addr[0],
            ll.sll_addr[1],
            ll.sll_addr[2],
            ll.sll_addr[3],
            ll.sll_addr[4],
            ll.sll_addr[5],
        ])
    }
}

/// Other Unixes enumerate without hardware addresses rather than guess at
/// a third link-layer `sockaddr` layout.
#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn mac_of(_addr: *const libc::sockaddr) -> Option<[u8; 6]> {
    None
}

/// `if_nametoindex`, or 0 if the interface vanished between calls.
/// The kernel index of an interface, or 0 if this machine has no such
/// interface.
///
/// Allocation-free and one syscall, which is what makes it the check the
/// idle receive loop can afford once a second (see `crate::rejoin`).
pub(crate) fn if_nametoindex(name: &str) -> u32 {
    let Some(cname) = c_ifname(name) else {
        return 0;
    };
    // SAFETY: `cname` is a NUL-terminated buffer of at least IF_NAMESIZE
    // bytes that outlives the call.
    unsafe { libc::if_nametoindex(cname.as_ptr()) }
}

/// Ask the kernel for an interface's MTU. `None` if the ioctl is refused.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn interface_mtu(scratch: &Socket, name: &str) -> Option<u32> {
    let cname = c_ifname(name)?;
    let mut req = IfReq {
        name: cname,
        payload: [0u8; 24],
    };
    // SAFETY: `SIOCGIFMTU` reads the name out of `req` and writes an `int`
    // MTU back into the union at the start of `payload`. `IfReq` is at
    // least as large as the `ifreq` the kernel expects on both targets, so
    // the kernel cannot write out of bounds. `scratch` owns a live fd.
    let rc = unsafe { libc::ioctl(scratch.as_raw_fd(), SIOCGIFMTU as _, &mut req) };
    if rc != 0 {
        return None;
    }
    let mtu = i32::from_ne_bytes([
        req.payload[0],
        req.payload[1],
        req.payload[2],
        req.payload[3],
    ]);
    u32::try_from(mtu).ok()
}

/// Other Unixes get `None` rather than a guessed ioctl number. macOS and
/// Linux are the supported targets; anything else still enumerates, it just
/// does not report MTU.
#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn interface_mtu(_scratch: &Socket, _name: &str) -> Option<u32> {
    None
}

/// A NUL-terminated, `IF_NAMESIZE`-sized copy of an interface name.
fn c_ifname(name: &str) -> Option<[libc::c_char; libc::IF_NAMESIZE]> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= libc::IF_NAMESIZE || bytes.contains(&0) {
        return None;
    }
    let mut out = [0 as libc::c_char; libc::IF_NAMESIZE];
    for (dst, src) in out.iter_mut().zip(bytes) {
        *dst = *src as libc::c_char;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever this machine's interfaces are, the hardware addresses
    /// read off them have to be either absent or well-formed — a
    /// half-decoded `sockaddr_dl` would show up here as a MAC of the
    /// wrong shape rather than as a plausible-looking wrong number.
    #[test]
    fn hardware_addresses_are_absent_or_well_formed() {
        let interfaces = list_interfaces().expect("this host has interfaces");
        assert!(!interfaces.is_empty());
        for iface in &interfaces {
            if iface.flags.is_loopback {
                assert_eq!(
                    iface.mac, None,
                    "loopback has no link-layer address: {iface:?}"
                );
            }
            let Some(text) = iface.mac_string() else {
                continue;
            };
            assert_eq!(text.len(), 17, "{text} is not six dashed octets");
            assert_eq!(text.split('-').count(), 6, "{text}");
            assert!(
                text.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
                "{text} is not hex"
            );
            assert!(
                text.chars().all(|c| !c.is_ascii_lowercase()),
                "RFC 7273 spells a MAC in upper case: {text}"
            );
        }
    }

    #[test]
    fn flags_decode_independently() {
        let none = decode_flags(0);
        assert_eq!(none, InterfaceFlags::default());

        let up = decode_flags(libc::IFF_UP as u32);
        assert!(up.is_up);
        assert!(!up.is_running && !up.is_loopback && !up.supports_multicast);

        let all = decode_flags(
            (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_LOOPBACK | libc::IFF_MULTICAST) as u32,
        );
        assert_eq!(
            all,
            InterfaceFlags {
                is_up: true,
                is_running: true,
                is_loopback: true,
                supports_multicast: true,
            }
        );
    }

    #[test]
    fn ifname_rejects_unusable_names() {
        assert!(c_ifname("").is_none());
        assert!(c_ifname("en0\0bad").is_none());
        assert!(c_ifname(&"e".repeat(libc::IF_NAMESIZE)).is_none());
        assert!(c_ifname("en0").is_some());
    }

    /// Every host we support has a loopback interface with 127.0.0.1 on it.
    #[test]
    fn enumerates_loopback() {
        let ifaces = list_interfaces().expect("getifaddrs");
        assert!(!ifaces.is_empty(), "no interfaces at all");

        let lo = ifaces
            .iter()
            .find(|i| i.flags.is_loopback)
            .expect("no loopback interface");
        assert!(lo.flags.is_up, "loopback should be up");
        assert!(lo.index > 0, "loopback should have a kernel index");
        assert!(
            lo.ipv4.contains(&Ipv4Addr::LOCALHOST),
            "loopback {} has no 127.0.0.1: {:?}",
            lo.name,
            lo.ipv4
        );
        assert!(
            lo.mtu.is_some_and(|m| m >= 1024),
            "loopback MTU looks wrong: {:?}",
            lo.mtu
        );
        assert_eq!(
            lo.netmask.len(),
            lo.ipv4.len(),
            "a netmask has to be reported per address, or not counted at all"
        );
    }

    /// The network prefix an address sits on is `address & netmask` — real
    /// enumerated data, so this only pins the arithmetic rather than a
    /// specific machine's addressing.
    #[test]
    fn primary_network_masks_the_primary_address() {
        let lo = list_interfaces()
            .expect("getifaddrs")
            .into_iter()
            .find(|i| i.flags.is_loopback && i.primary_ipv4().is_some())
            .expect("no addressed loopback");
        let (network, mask) = lo.primary_network().expect("loopback has an address");
        assert_eq!(
            Ipv4Addr::from(u32::from(lo.primary_ipv4().unwrap()) & u32::from(mask)),
            network
        );

        let addressless = Interface {
            name: "nope0".into(),
            index: 9,
            ipv4: vec![],
            netmask: vec![],
            flags: InterfaceFlags::default(),
            mtu: None,
            mac: None,
        };
        assert_eq!(addressless.primary_network(), None);

        // A missing netmask entry falls back to a /32 rather than treating
        // two unrelated machines as sharing a subnet.
        let unmasked = Interface {
            ipv4: vec![Ipv4Addr::new(10, 0, 0, 5)],
            ..addressless
        };
        assert_eq!(
            unmasked.primary_network(),
            Some((Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::BROADCAST))
        );
    }

    #[test]
    fn find_interface_matches_enumeration() {
        let first = list_interfaces().expect("getifaddrs").remove(0);
        let found = find_interface(&first.name).expect("getifaddrs");
        assert_eq!(found.as_ref(), Some(&first));
        assert_eq!(
            find_interface("definitely-not-an-interface").expect("getifaddrs"),
            None
        );
    }

    #[test]
    fn selector_resolves_by_name_index_and_address() {
        let lo = list_interfaces()
            .expect("getifaddrs")
            .into_iter()
            .find(|i| i.flags.is_loopback && !i.ipv4.is_empty())
            .expect("no addressed loopback");

        let by_name = InterfaceSelector::Name(lo.name.clone()).resolve().unwrap();
        let by_index = InterfaceSelector::Index(lo.index).resolve().unwrap();
        let by_addr = InterfaceSelector::Address(lo.ipv4[0]).resolve().unwrap();
        assert_eq!(by_name, by_index);
        assert_eq!(by_name, by_addr);
        assert_eq!(by_name.addr, lo.ipv4[0]);

        let default = InterfaceSelector::Default.resolve().unwrap();
        assert_eq!(default.addr, Ipv4Addr::UNSPECIFIED);
        assert_eq!(default.index, 0);
    }

    /// The refusal for a name this host does not have must *name the
    /// alternatives*, not just say no.
    ///
    /// The bug this guards is a platform-names one and therefore invisible
    /// on a single platform: a Mac calls its ports `en5`, a Linux box
    /// calls them `eno1`/`ens6`, and the operator who types the wrong
    /// family gets "no network interface named 'en5'" with no hint that
    /// the machine has two perfectly good ports. Asserting on the message
    /// rather than the variant is deliberate — the variant was always
    /// right; the sentence was the part that was useless.
    /// `/proc/net/route`'s default-route rows, and the rows that must not
    /// be mistaken for them.
    ///
    /// The fixture is a real two-NIC table of the shape the project's own
    /// Linux box has: a management port with the default route, a media
    /// port with only its on-link subnet. Getting this backwards is the
    /// whole failure mode — it would make discovery choose the interface
    /// that cannot see a single 2110 flow.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_route_is_told_from_an_on_link_subnet() {
        // Destination and Mask are little-endian hex: 0x0101A8C0 is
        // 192.168.1.1, and 0x0000FFFF... the masks here are what the
        // kernel prints for /24 (00FFFFFF) and for a default (00000000).
        let table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
eno1\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eno1\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
ens6\t0000000A\t00000000\t0001\t0\t0\t101\t00FFFFFF\t0\t0\t0
";
        assert_eq!(parse_proc_net_route(table), vec!["eno1".to_string()]);
    }

    /// A `/proc` read can land mid-update, and a routing table can have
    /// two default routes. Neither may panic or duplicate.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_torn_or_doubled_route_table_is_survivable() {
        assert!(parse_proc_net_route("").is_empty());
        assert!(parse_proc_net_route("Iface\tDestination\n").is_empty());
        // Truncated mid-line: too few fields to judge, so judge nothing.
        assert!(parse_proc_net_route("Iface\tDest\neno1\t00000000\t0101A8C0\n").is_empty());
        // Not hex where hex belongs.
        let junk =
            "Iface\tD\tG\tF\tR\tU\tM\tMask\tMTU\tW\tI\neno1\tzzzz\t0\t0\t0\t0\t0\tzzzz\t0\t0\t0\n";
        assert!(parse_proc_net_route(junk).is_empty());
        // Two defaults on one interface are named once.
        let doubled = "H\n\
eno1\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
eno1\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n";
        assert_eq!(parse_proc_net_route(doubled), vec!["eno1".to_string()]);
    }

    /// Whatever `default_route_interfaces` claims must be an interface
    /// this host actually has — on Linux it is read from a second, quite
    /// separate kernel interface from `getifaddrs`, and a name that
    /// matches nothing would silently disable the tie-break rather than
    /// fail.
    #[test]
    fn default_route_names_are_real_interfaces() {
        let names: Vec<String> = list_interfaces()
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        for routed in default_route_interfaces() {
            assert!(
                names.contains(&routed),
                "default route names '{routed}', which is not in {names:?}"
            );
        }
    }

    /// The Darwin arm's matching half: the address the default route leaves
    /// from names the interface holding it, and never loopback.
    #[test]
    fn the_default_route_source_names_the_interface_holding_it() {
        let mut interfaces = list_interfaces().unwrap();
        let Some(real) = interfaces
            .iter()
            .find(|i| !i.flags.is_loopback && i.primary_ipv4().is_some())
            .cloned()
        else {
            return; // a host with no addressed NIC has nothing to match
        };
        let address = real.primary_ipv4().unwrap();
        assert_eq!(holding(&interfaces, address), Some(real.name.clone()));
        assert_eq!(holding(&interfaces, Ipv4Addr::new(192, 0, 2, 77)), None);
        for i in &mut interfaces {
            if i.flags.is_loopback {
                i.ipv4.push(Ipv4Addr::new(192, 0, 2, 78));
            }
        }
        assert_eq!(holding(&interfaces, Ipv4Addr::new(192, 0, 2, 78)), None);
    }

    #[test]
    fn a_missing_interface_is_refused_with_the_ones_this_host_has() {
        let err = InterfaceSelector::Name("definitely-not-a-nic0".into())
            .resolve()
            .unwrap_err();
        let NetError::InterfaceNotFound { available, .. } = &err else {
            panic!("wrong variant: {err:?}");
        };
        let message = err.to_string();
        assert!(
            message.contains("definitely-not-a-nic0"),
            "the refusal must repeat what was asked for: {message}"
        );
        // Every machine this suite runs on has at least one usable NIC, so
        // the populated branch is the one under test here; the empty
        // branch is covered by `no_candidates_is_said_plainly`.
        assert!(
            !available.is_empty(),
            "this host reported no multicast-capable interface at all"
        );
        for name in available {
            assert!(
                message.contains(name.as_str()),
                "'{name}' is a candidate but is not in the refusal: {message}"
            );
            assert_ne!(name, "lo", "loopback is not a 2110 interface");
            assert_ne!(name, "lo0", "loopback is not a 2110 interface");
        }
    }

    /// A host with nothing usable must say so in words rather than print
    /// "this host has " and trail off.
    #[test]
    fn no_candidates_is_said_plainly() {
        let message = NetError::InterfaceNotFound {
            name: "en5".into(),
            available: Vec::new(),
        }
        .to_string();
        assert!(message.contains("en5"), "{message}");
        assert!(
            message.contains("no other interface"),
            "an empty candidate list needs its own sentence: {message}"
        );
    }

    #[test]
    fn selector_reports_missing_interfaces() {
        let err = InterfaceSelector::Name("nope0".into())
            .resolve()
            .unwrap_err();
        assert!(matches!(err, NetError::InterfaceNotFound { .. }), "{err:?}");

        let err = InterfaceSelector::Index(u32::MAX).resolve().unwrap_err();
        assert!(
            matches!(err, NetError::InterfaceIndexNotFound { .. }),
            "{err:?}"
        );

        let err = InterfaceSelector::Address(Ipv4Addr::new(203, 0, 113, 7))
            .resolve()
            .unwrap_err();
        assert!(
            matches!(err, NetError::InterfaceAddressNotFound { .. }),
            "{err:?}"
        );
    }

    /// ADR 0035 decision 4: a machine advertises the Extended UDP Size
    /// Limit only when its media interface actually has room for a jumbo
    /// frame, and says nothing — never a smaller number — otherwise.
    #[test]
    fn max_udp_cap_needs_a_full_jumbo_mtu() {
        assert_eq!(max_udp_cap(None), None, "an unreadable MTU takes 1460");
        assert_eq!(max_udp_cap(Some(1500)), None, "the standard MTU takes 1460");
        assert_eq!(
            max_udp_cap(Some(JUMBO_MTU - 1)),
            None,
            "just short of jumbo is still 1460"
        );
        assert_eq!(max_udp_cap(Some(JUMBO_MTU)), Some(EXTENDED_UDP_SIZE_LIMIT));
        assert_eq!(
            max_udp_cap(Some(JUMBO_MTU + 198)),
            Some(EXTENDED_UDP_SIZE_LIMIT),
            "a bigger jumbo MTU still advertises the one size ADR 0035 offers"
        );
    }
}
