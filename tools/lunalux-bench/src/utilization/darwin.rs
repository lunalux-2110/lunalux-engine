//! macOS's counters, read the way Activity Monitor's own sources are, and
//! without root.
//!
//! - **CPU**: `host_statistics(HOST_CPU_LOAD_INFO)` for the machine, and
//!   `proc_pidinfo(PROC_PIDTASKINFO)` per process. Task times are in mach
//!   absolute-time units, which on Apple Silicon are *not* nanoseconds
//!   (the timebase is 125/3), so they are converted with
//!   `mach_timebase_info` — skipping that is the classic "a process at
//!   2,400 %" bug.
//! - **Memory**: `host_statistics64(HOST_VM_INFO64)` and `hw.memsize`.
//! - **Interfaces**: `sysctl(NET_RT_IFLIST2)`, whose `if_data64` counters
//!   are 64-bit. The 32-bit `if_data` that `getifaddrs` returns wraps every
//!   3.4 seconds at 10 Gb/s — under a second at 40 — so it cannot be used.
//! - **Link speed**: the active media (`SIOCGIFXMEDIA`, what `ifconfig`
//!   prints as `10Gbase-T`), because `ifi_baudrate` is still a 32-bit
//!   value inside the 64-bit struct: a 10 Gb/s link reports 4,294,967,295
//!   and would read 2.6 Gb/s as 61 % busy (found against a live 1080p60
//!   sender on en5). The baud rate is used only when it is not saturated
//!   and the media says nothing (Wi-Fi's current rate).
//! - **GPU**: the `IOAccelerator`'s `PerformanceStatistics` dictionary in
//!   the I/O Registry (what `ioreg` shows). It has a utilization figure and
//!   no clock; the clock is `powermetrics`' and needs root, so a Mac's GPU
//!   clock is reported as unknown rather than guessed.
//!
//! Every call is the established pattern of `lunalux-net/src/sys.rs` and
//! `lunalux-surface/src/darwin.rs`: system frameworks only, a SAFETY
//! comment per block, nothing another module must uphold.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{Counters, CpuTicks, GpuReading, Memory, NicCounters, ProcessTime};

/// `struct mach_timebase_info` — `<mach/mach_time.h>`. Declared here, as
/// `lunalux-net/src/sys.rs` and `lunalux-ptp` do, rather than through
/// `libc`'s deprecated copies of the mach calls.
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
    fn mach_host_self() -> libc::mach_port_t;
}

pub struct Probe {
    host: libc::mach_port_t,
    /// mach absolute time → nanoseconds.
    numer: u64,
    denom: u64,
    /// The CPU tick counters are 32-bit and wrap (after about two months
    /// on an eight-core machine); the last raw reading and a 64-bit total
    /// are kept so what the sampler sees never goes backwards.
    last_ticks: Option<[u32; 4]>,
    total: CpuTicks,
    page_size: u64,
    memory_total: Option<u64>,
    /// A UDP socket for the media ioctl, which needs one to be asked on.
    scratch: Option<OwnedFd>,
}

impl Probe {
    pub fn new() -> Probe {
        let mut timebase = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `timebase` is a valid out-pointer for the call.
        unsafe { mach_timebase_info(&mut timebase) };
        // SAFETY: `sysconf` reads a constant.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Probe {
            // SAFETY: no preconditions. Taken once: each call hands out
            // another send right, which a per-second call would leak.
            host: unsafe { mach_host_self() },
            numer: u64::from(timebase.numer.max(1)),
            denom: u64::from(timebase.denom.max(1)),
            last_ticks: None,
            total: CpuTicks::default(),
            page_size: u64::try_from(page_size).unwrap_or(16384),
            memory_total: sysctl_u64(c"hw.memsize"),
            // SAFETY: plain socket creation; on success the descriptor is
            // owned here and closed when `OwnedFd` drops.
            scratch: {
                let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
                (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
            },
        }
    }

    pub fn read(&mut self) -> Counters {
        Counters {
            cores: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1),
            cpu: self.cpu(),
            processes: self.processes(),
            memory: self.memory(),
            nics: nics(self.scratch.as_ref()),
            gpus: gpus(),
        }
    }

    fn cpu(&mut self) -> Option<CpuTicks> {
        let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: `info` is a `host_cpu_load_info`, which is what this
        // flavour writes, and `count` says how many `integer_t`s it holds.
        let status = unsafe {
            libc::host_statistics(
                self.host,
                libc::HOST_CPU_LOAD_INFO,
                (&mut info as *mut libc::host_cpu_load_info).cast(),
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            return None;
        }
        let now = info.cpu_ticks;
        let before = self.last_ticks.replace(now).unwrap_or(now);
        let step = |state: c_int| {
            let i = state as usize;
            u64::from(now[i].wrapping_sub(before[i]))
        };
        self.total.busy +=
            step(libc::CPU_STATE_USER) + step(libc::CPU_STATE_SYSTEM) + step(libc::CPU_STATE_NICE);
        self.total.idle += step(libc::CPU_STATE_IDLE);
        Some(self.total)
    }

    fn memory(&self) -> Option<Memory> {
        // SAFETY: an all-zero `vm_statistics64` is a valid value of a
        // plain-integer C struct.
        let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `vm` is the struct this flavour writes and `count` its
        // size in `integer_t`s; the kernel writes at most that many.
        let status = unsafe {
            libc::host_statistics64(
                self.host,
                libc::HOST_VM_INFO64,
                (&mut vm as *mut libc::vm_statistics64).cast(),
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            return None;
        }
        // Activity Monitor's "Memory Used": app memory (anonymous pages
        // less the purgeable ones) plus wired plus compressed.
        let pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count))
            + u64::from(vm.wire_count)
            + u64::from(vm.compressor_page_count);
        Some(Memory {
            used_bytes: pages * self.page_size,
            total_bytes: self.memory_total?,
        })
    }

    fn processes(&self) -> Vec<ProcessTime> {
        // SAFETY: a null buffer asks only for the count.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        // Room for processes started between the two calls.
        let mut pids = vec![0 as libc::pid_t; count + 64];
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as c_int;
        // SAFETY: `pids` is writable for `bytes` bytes.
        let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(usize::try_from(filled).unwrap_or(0));

        let size = std::mem::size_of::<libc::proc_taskinfo>() as c_int;
        pids.into_iter()
            .filter(|&pid| pid > 0)
            .filter_map(|pid| {
                // SAFETY: an all-zero `proc_taskinfo` is a valid value of
                // a plain-integer C struct.
                let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
                // SAFETY: `info` is writable for `size` bytes, the size
                // this flavour writes. Another user's process refuses
                // (EPERM) and is skipped.
                let got = unsafe {
                    libc::proc_pidinfo(
                        pid,
                        libc::PROC_PIDTASKINFO,
                        0,
                        (&mut info as *mut libc::proc_taskinfo).cast(),
                        size,
                    )
                };
                if got != size {
                    return None;
                }
                let ticks = info.pti_total_user + info.pti_total_system;
                Some(ProcessTime {
                    pid: pid as u32,
                    name: process_name(pid)?,
                    cpu_ns: (u128::from(ticks) * u128::from(self.numer) / u128::from(self.denom))
                        as u64,
                })
            })
            .collect()
    }
}

fn process_name(pid: libc::pid_t) -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: `buffer` is writable for the length passed; `proc_name`
    // writes a NUL-terminated name no longer than that.
    let len = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let len = usize::try_from(len).ok().filter(|&l| l > 0)?;
    Some(String::from_utf8_lossy(&buffer[..len.min(buffer.len())]).into_owned())
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `value` is writable for `len` bytes and `name` is
    // NUL-terminated; no new value is set.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut value as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && len == std::mem::size_of::<u64>()).then_some(value)
}

fn nics(scratch: Option<&OwnedFd>) -> Vec<NicCounters> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len: usize = 0;
    // SAFETY: a null buffer asks only for the size needed.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len == 0 {
        return Vec::new();
    }
    // Interfaces can appear between the two calls.
    len += len / 8;
    let mut buffer = vec![0u8; len];
    // SAFETY: `buffer` is writable for `len` bytes; the kernel writes at
    // most that and sets `len` to what it wrote.
    let filled = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if filled != 0 {
        return Vec::new();
    }
    buffer.truncate(len);

    let addressed = super::addressed_interfaces();
    let header = std::mem::size_of::<libc::if_msghdr2>();
    let mut nics = Vec::new();
    let mut at = 0;
    while at + 4 <= buffer.len() {
        let msglen = usize::from(u16::from_ne_bytes([buffer[at], buffer[at + 1]]));
        if msglen == 0 || at + msglen > buffer.len() {
            break;
        }
        let kind = c_int::from(buffer[at + 3]);
        if kind == libc::RTM_IFINFO2 && msglen >= header {
            // SAFETY: at least `header` bytes of this message are in the
            // buffer, and an `if_msghdr2` is plain integers; the read is
            // unaligned because routing messages are packed back to back.
            let message: libc::if_msghdr2 =
                unsafe { std::ptr::read_unaligned(buffer[at..].as_ptr().cast()) };
            if let Some(name) = interface_name(u32::from(message.ifm_index)) {
                let data = message.ifm_data;
                let link_bps = scratch
                    .and_then(|fd| active_media(fd, &name))
                    .and_then(media_speed)
                    .or_else(|| {
                        Some(data.ifi_baudrate).filter(|&b| b > 0 && b < u64::from(u32::MAX))
                    });
                if super::worth_a_row(&name, &addressed, link_bps) && !name.starts_with("lo") {
                    nics.push(NicCounters {
                        name,
                        rx_bytes: data.ifi_ibytes,
                        tx_bytes: data.ifi_obytes,
                        link_bps,
                    });
                }
            }
        }
        at += msglen;
    }
    nics
}

/// `struct ifmediareq` — `<net/if.h>`, declared under `#pragma pack(4)`.
#[repr(C, packed(4))]
struct IfMediaReq {
    name: [c_char; libc::IF_NAMESIZE],
    current: c_int,
    mask: c_int,
    status: c_int,
    active: c_int,
    count: c_int,
    ulist: *mut c_int,
}

/// `_IOWR('i', 72, struct ifmediareq)` — `<sys/sockio.h>`. The extended
/// form: the compatible `SIOCGIFMEDIA` folds every subtype above 31 (25,
/// 40 and 100 Gb/s among them) into `IFM_OTHER`.
const SIOCGIFXMEDIA: c_ulong = 0xC02C_6948;

const IFM_ETHER: c_int = 0x20;
const IFM_NMASK: c_int = 0xe0;
const IFM_AVALID: c_int = 0x1;
const IFM_ACTIVE: c_int = 0x2;

/// The active media word of an Ethernet interface with a working link, or
/// `None` (Wi-Fi, no carrier, a virtual interface).
fn active_media(scratch: &OwnedFd, name: &str) -> Option<c_int> {
    let mut request = IfMediaReq {
        name: [0; libc::IF_NAMESIZE],
        current: 0,
        mask: 0,
        status: 0,
        active: 0,
        count: 0,
        ulist: std::ptr::null_mut(),
    };
    let bytes = name.as_bytes();
    if bytes.len() >= libc::IF_NAMESIZE {
        return None;
    }
    for (slot, byte) in request.name.iter_mut().zip(bytes) {
        *slot = *byte as c_char;
    }
    // SAFETY: `request` is the `ifmediareq` this ioctl reads the name from
    // and writes the status words into; `count` is 0 and `ulist` null, so
    // the kernel writes no media list anywhere. `scratch` is a live socket.
    let rc = unsafe { libc::ioctl(scratch.as_raw_fd(), SIOCGIFXMEDIA, &mut request) };
    let (status, active) = (request.status, request.active);
    (rc == 0 && status & (IFM_AVALID | IFM_ACTIVE) == IFM_AVALID | IFM_ACTIVE).then_some(active)
}

/// An Ethernet media word's speed, from `<net/if_media.h>`'s subtypes.
/// `None` for a subtype this does not know (`IFM_OTHER` among them) — an
/// unknown link speed, not a guessed one.
fn media_speed(word: c_int) -> Option<u64> {
    if word & IFM_NMASK != IFM_ETHER {
        return None;
    }
    // IFM_X_SUBTYPE, undone: five low bits and four extended ones.
    let subtype = (word & 0x1f) | ((word & 0x000f_0000) >> 11);
    let mbps: u64 = match subtype {
        3 | 4 | 5 | 12 | 13 => 10,
        6..=10 | 52 | 62 => 100,
        11 | 14 | 15 | 16 | 24 | 25 | 41 => 1_000,
        22 | 32 | 36 | 63 => 2_500,
        23 | 64 | 69 | 70 => 5_000,
        18..=21 | 26..=29 | 33..=35 | 42 | 59 => 10_000,
        30 => 20_000,
        40 | 53..=55 | 58 | 60 | 61 | 65..=68 | 71 | 86 => 25_000,
        37 | 38 | 43..=45 | 72..=74 => 40_000,
        39 | 56 | 57 | 75..=85 | 87 | 88 => 50_000,
        51 => 56_000,
        47..=50 | 89..=95 => 100_000,
        _ => return None,
    };
    Some(mbps * 1_000_000)
}

fn interface_name(index: u32) -> Option<String> {
    let mut name = [0 as c_char; libc::IF_NAMESIZE];
    // SAFETY: `name` is `IF_NAMESIZE` bytes, the size `if_indextoname`
    // requires; it returns null for an index that has gone.
    let found = unsafe { libc::if_indextoname(index, name.as_mut_ptr()) };
    if found.is_null() {
        return None;
    }
    // SAFETY: on success the buffer holds a NUL-terminated name.
    Some(
        unsafe { CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFAllocatorRef = *const c_void;
type IoObject = libc::mach_port_t;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(
        alloc: CFAllocatorRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value: *mut c_void) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingServices(
        main_port: libc::mach_port_t,
        matching: CFTypeRef,
        existing: *mut IoObject,
    ) -> libc::kern_return_t;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> libc::kern_return_t;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
}

/// A CoreFoundation object this module created, released when dropped
/// (the Create Rule).
struct Owned(CFTypeRef);

impl Owned {
    fn new(raw: CFTypeRef) -> Option<Owned> {
        (!raw.is_null()).then_some(Owned(raw))
    }

    fn string(text: &CStr) -> Option<Owned> {
        // SAFETY: `text` is NUL-terminated UTF-8; a null allocator is
        // the default allocator.
        Owned::new(unsafe {
            CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is non-null and this module owns one reference.
        unsafe { CFRelease(self.0) }
    }
}

/// Every GPU's utilization, from the I/O Registry.
fn gpus() -> Vec<GpuReading> {
    let (Some(stats_key), Some(model_key), Some(busy_key)) = (
        Owned::string(c"PerformanceStatistics"),
        Owned::string(c"model"),
        Owned::string(c"Device Utilization %"),
    ) else {
        return Vec::new();
    };
    // SAFETY: a NUL-terminated class name. The dictionary returned is
    // consumed by `IOServiceGetMatchingServices` below, so it is not
    // released here.
    let matching = unsafe { IOServiceMatching(c"IOAccelerator".as_ptr()) };
    if matching.is_null() {
        return Vec::new();
    }
    let mut iterator: IoObject = 0;
    // SAFETY: port 0 is `kIOMainPortDefault`; `iterator` is a valid
    // out-pointer.
    if unsafe { IOServiceGetMatchingServices(0, matching, &mut iterator) } != libc::KERN_SUCCESS {
        return Vec::new();
    }
    let mut gpus = Vec::new();
    loop {
        // SAFETY: `iterator` came from the call above.
        let entry = unsafe { IOIteratorNext(iterator) };
        if entry == 0 {
            break;
        }
        let property = |key: &Owned| {
            // SAFETY: `entry` is a live registry entry and `key` a
            // CFString; the property returned follows the Create Rule.
            Owned::new(unsafe {
                IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0)
            })
        };
        let percent = property(&stats_key).and_then(|stats| {
            // SAFETY: type IDs are plain queries on a live object.
            if unsafe { CFGetTypeID(stats.0) != CFDictionaryGetTypeID() } {
                return None;
            }
            // SAFETY: `stats` is a dictionary; the value is borrowed (Get
            // Rule), used before `stats` drops.
            let value = unsafe { CFDictionaryGetValue(stats.0, busy_key.0) };
            number(value)
        });
        let name = property(&model_key)
            .and_then(|model| string(model.0))
            .unwrap_or_else(|| "GPU".to_string());
        // A virtual accelerator with no statistics is not a GPU to show.
        if percent.is_some() {
            gpus.push(GpuReading {
                name,
                percent: percent.map(|p| p as f64),
                clock_mhz: None,
            });
        }
        // SAFETY: `entry` came from the iterator and is released once.
        unsafe { IOObjectRelease(entry) };
    }
    // SAFETY: released once, after the last `IOIteratorNext`.
    unsafe { IOObjectRelease(iterator) };
    gpus
}

fn number(value: CFTypeRef) -> Option<i64> {
    // SAFETY: a type query on a non-null object.
    if value.is_null() || unsafe { CFGetTypeID(value) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: `value` is a CFNumber and `out` is an i64 out-pointer.
    let exact = unsafe {
        CFNumberGetValue(
            value,
            K_CF_NUMBER_SINT64_TYPE,
            (&mut out as *mut i64).cast(),
        )
    };
    (exact != 0).then_some(out)
}

fn string(value: CFTypeRef) -> Option<String> {
    // SAFETY: a type query on a non-null object.
    if value.is_null() || unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
        return None;
    }
    let mut buffer = [0 as c_char; 128];
    // SAFETY: `value` is a CFString; `buffer` is writable for its length
    // and is NUL-terminated on success.
    let ok = unsafe {
        CFStringGetCString(
            value,
            buffer.as_mut_ptr(),
            buffer.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    // SAFETY: NUL-terminated on success.
    (ok != 0).then(|| {
        unsafe { CStr::from_ptr(buffer.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<net/if.h>` declares it under `#pragma pack(4)`: 16 + 5 x 4 + 8.
    /// The ioctl number carries this size, so the two must agree.
    #[test]
    fn the_media_request_is_the_kernels_size() {
        assert_eq!(std::mem::size_of::<IfMediaReq>(), 44);
        assert_eq!((SIOCGIFXMEDIA >> 16) & 0x1fff, 44);
    }

    /// The subtype numbers are `<net/if_media.h>`'s, including the
    /// extended ones only `SIOCGIFXMEDIA` returns.
    #[test]
    fn media_words_decode_to_their_link_speed() {
        let x = |n: c_int| (n & 0x1f) | ((n & 0x1e0) << 11); // IFM_X_SUBTYPE
        assert_eq!(media_speed(IFM_ETHER | 21), Some(10_000_000_000)); // 10GbaseT
        assert_eq!(media_speed(IFM_ETHER | 16), Some(1_000_000_000)); // 1000baseT
        assert_eq!(media_speed(IFM_ETHER | 6), Some(100_000_000)); // 100baseTX
        assert_eq!(media_speed(IFM_ETHER | 22), Some(2_500_000_000)); // 2500baseT
        assert_eq!(media_speed(IFM_ETHER | x(37)), Some(40_000_000_000)); // 40G-CR4
        assert_eq!(media_speed(IFM_ETHER | x(55)), Some(25_000_000_000)); // 25G-SR
        assert_eq!(media_speed(IFM_ETHER | x(48)), Some(100_000_000_000)); // 100G-SR4
                                                                           // Full-duplex and other option bits do not change the answer.
        assert_eq!(
            media_speed(IFM_ETHER | 21 | 0x0010_0000),
            Some(10_000_000_000)
        );
        assert_eq!(media_speed(IFM_ETHER | 31), None); // IFM_OTHER
        assert_eq!(media_speed(0x80 | 21), None); // not Ethernet (802.11)
    }
}
