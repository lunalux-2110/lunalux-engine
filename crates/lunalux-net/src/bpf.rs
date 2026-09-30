//! Darwin's BPF receive backend: `/dev/bpf*` as a packet source.
//!
//! # Why this exists
//!
//! research/04 measured a hard ceiling in Darwin's protocol-input dispatch:
//! a real 1080p60 flow (259,200 pkt/s) arrives at the interface intact and
//! ~41–52% of it never reaches `ip_input`, with every socket-level counter
//! clean and every kernel tunable measured to make no difference. BPF taps
//! at `dlil` input, *above* that layer, and the same session measured it
//! carrying the whole stream with **zero** kernel drops at full snaplen.
//! ADR 0012 accepts this as a second receive backend; M2-09 is that build.
//!
//! # What we take on by using it
//!
//! BPF hands over whole link-layer frames, so this crate becomes the thing
//! that would otherwise be `ether_input`/`ip_input`/`udp_input`:
//!
//! - **Parsing** — Ethernet/VLAN/IPv4/UDP, in [`crate::link`], shared with
//!   Probe rather than re-derived.
//! - **Demux** — a tap sees the whole interface, so each datagram is
//!   matched against the configured flows by destination address and port.
//!   Anything else is counted (`packets_ignored_flow`) and dropped.
//! - **Checksums** — nothing validated the datagram before us.
//! - **Membership** — BPF is a tap, not a subscription. A UDP socket stays
//!   open and joined so IGMP works exactly as it did (see
//!   [`crate::rx`]'s membership sockets).
//!
//! # What we deliberately do not do
//!
//! - **No promiscuous mode.** A joined multicast group already reaches the
//!   interface (that is what the NIC filter and IGMP are for), so the tap
//!   sees our flow without it — and promiscuous mode would ask the kernel
//!   to copy every frame on the segment into our buffer, which on a media
//!   network is the opposite of what a receive path wants.
//! - **No transmit.** ADR 0012 is receive-side only.
//!
//! # Seam for other platforms
//!
//! Linux's equivalent is `AF_PACKET` (with `PACKET_MMAP` for the ring), and
//! Linux may need nothing at all — different stack, `recvmmsg` available,
//! and the ceiling this works around has never been measured there. The
//! shape to reuse is [`BpfTap::open`] → poll → [`BpfTap::read_chunk`] →
//! iterate frames; nothing above it is Darwin-specific.

use std::ffi::CString;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use crate::link::LinkType;

/// Devices to try before giving up. Darwin clones a new `/dev/bpfN` node
/// on demand, so a busy host can have many; 256 is the number the kernel
/// itself stops at.
const MAX_BPF_DEVICES: u32 = 256;

/// Kernel buffer to ask for **per flow** on a tap, in bytes: ~8 ms of a
/// 1080p60 raw flow (~327 MB/s on the wire, so 2.5 MiB is 8.0 ms).
///
/// A tap carries every flow on its interface, so the receive path asks
/// for this times the flows it may ever carry — the ones it opens with
/// plus its join headroom, because the kernel allocates the buffer at
/// `BIOCSETIF` and never resizes it. A 2x2 wall routed full asks for
/// 8 × 2.5 = 20 MiB, held to [`MAX_TAP_BUFFER_BYTES`]: ~24 ms of the
/// 5.5 Gb/s the 2026-09-27 bench wall carried, where macOS's
/// out-of-the-box ceiling held ~0.76 ms.
///
/// Darwin clamps the request to `debug.bpf_maxbufsize` silently (512 KiB
/// out of the box; `BPF_MAXBUFSIZE` in `<net/bpf.h>` is the same 0x80000).
/// The setup script's boot daemon raises that ceiling to the kernel's own
/// cap, `debug.bpf_bufsize_cap` (32 MiB), since R-44; the receive path
/// reads the ceiling with [`max_buffer_bytes`] and its note says what was
/// granted against what was wanted, so a machine without the daemon says
/// so rather than quietly running on 512 KiB.
///
/// P-05 saw `drops_bpf_kernel` stay at zero across 25 runs of three
/// 1080p60 streams at 512 KiB, and so did R-44's bench wall at 512 KiB
/// over 16 minutes in four runs. The 2026-09-27 wall's
/// ~15 minutes did not (1.32 M kernel-tap drops, ~6% of what it lost):
/// once a fanless Air throttles, the reader stalls too. Headroom is for
/// the stall, not the average.
///
/// **What the kernel holds is twice this** — a store buffer and a hold
/// buffer per device — and the tap mirrors one of them in user space. A
/// wall is ~48 MiB all told, allocated once at open.
pub(crate) const DEFAULT_BPF_BUFFER_BYTES: usize = 5 * 512 * 1024;

/// The most one tap asks for, whatever its flows add up to: 16 MiB is
/// ~24 ms of the 2026-09-27 bench wall's 5.5 Gb/s and ~14 ms of a full
/// 10G link. Without it every wall would take the whole ceiling — a wall
/// opens with room for 16 tiles (`lunalux-multiview`'s
/// `ROOM_FOR_RELAYOUT`), so 16 × [`DEFAULT_BPF_BUFFER_BYTES`] = 40 MiB —
/// and hold three times that between kernel and mirror, for slack R-44
/// measured it did not use (zero kernel-tap drops at 512 KiB over 16
/// minutes of the bench wall; the loss was the SoC throttling, below the
/// interface).
pub(crate) const MAX_TAP_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// The largest kernel buffer a tap on this machine can be granted:
/// `debug.bpf_maxbufsize`, or `None` if it cannot be read.
///
/// Read at every open rather than cached, because the boot daemon may
/// raise it after a receiver has already started once.
pub(crate) fn max_buffer_bytes() -> Option<usize> {
    let name = CString::new("debug.bpf_maxbufsize").ok()?;
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: `name` is NUL-terminated; `value` and `len` describe a
    // c_int-sized output buffer, which is what this sysctl returns (an
    // `int` in xnu's bpf.c); no new value is written.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut libc::c_int as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value as usize)
}

/// Default `BIOCSRTIMEOUT`: how long a reader may be kept waiting for a
/// batch to build up before the kernel wakes it with whatever it has.
///
/// This is the entire latency cost of batched mode, and it is a *bound*
/// rather than a typical figure: at 1080p60 the buffer collects ~259
/// frames in a millisecond, so the wait is only ever paid in full when the
/// stream is idle or very slow. Against a 16.67 ms frame period 1 ms is
/// ~6%, and M3-04's batch-anchored `rx_time` already spreads a multi-frame
/// batch back over the kernel's own relative spacing, so the batch does
/// not distort *within* itself either. M4-10 measured the trade rather
/// than assuming it; see that brief's SESSION-NOTES.
pub(crate) const DEFAULT_BPF_READ_TIMEOUT: Duration = Duration::from_millis(1);

/// How a tap should trade syscalls against wakeup latency, plus the two
/// sizes the kernel needs at open time.
///
/// Grouped into a struct rather than four positional arguments because
/// [`BpfTap::open`] is the one place all four are consumed and three of
/// them are integers of the same type — the shape where a transposed
/// argument compiles and then misbehaves on a bench.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TapConfig {
    /// Kernel buffer to ask for. Darwin clamps silently; see
    /// [`DEFAULT_BPF_BUFFER_BYTES`].
    pub buffer_bytes: usize,
    /// Bytes to capture per frame.
    pub snaplen: usize,
    /// `BIOCIMMEDIATE`: wake a waiting reader the instant one frame lands.
    ///
    /// **Off is the default, and off is what a video receiver wants.**
    /// With it on, `poll` reports the device readable as soon as a single
    /// frame is in the store buffer, so a reader that polls gets one
    /// `read` per *packet*: M3-04 measured the median batch at exactly one
    /// frame, which at 1080p60 is ~259,000 `read` calls a second and cost
    /// M4-08's RX thread ~60% of a core, 86% of it system time. Off, the
    /// device becomes readable when the buffer fills or
    /// [`TapConfig::read_timeout`] expires, and one `read` hands over
    /// hundreds of frames.
    ///
    /// **On is for a caller that cannot afford the timeout**: a latency
    /// experiment, or a very low-rate flow where a batch would never build
    /// up and the timeout would be paid in full on every packet. Nothing
    /// in the receive path needs it; it is kept because the trade is real
    /// and the measurement that settled it should be repeatable on one
    /// binary.
    pub immediate: bool,
    /// `BIOCSRTIMEOUT`: the longest the kernel may hold a partial buffer
    /// before waking a waiting reader.
    ///
    /// Ignored when [`TapConfig::immediate`] is set — immediate mode wakes
    /// on the first frame, so there is nothing left to time out. Zero
    /// means "no timer", which with immediate mode off would let a slow
    /// flow sit in the buffer until it filled; [`BpfTap::open`] refuses
    /// that combination rather than shipping an unbounded wait.
    pub read_timeout: Duration,
}

/// One flow the tap should deliver: everything else it sees is counted and
/// dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlowFilter {
    /// Destination address on the wire — the multicast group, or the local
    /// address for a unicast bind.
    pub dst_ip: Ipv4Addr,
    pub dst_port: u16,
}

/// A frame the tap delivered, already located within the read chunk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CapturedFrame<'a> {
    /// The captured bytes, link-layer header included.
    pub bytes: &'a [u8],
    /// The frame's length *on the wire*. Greater than `bytes.len()` means
    /// the snaplen clipped it.
    pub wire_len: usize,
    /// `bh_tstamp` as microseconds-since-epoch, **wall-clock, not
    /// monotonic** (see [`BPF_HDR_MIN_LEN`]). Never usable as an absolute
    /// `rx_time`. What it *is* good for: subtracting two of these from the
    /// same read chunk recovers the kernel's own relative spacing between
    /// frames it captured together, which is what M3-04 anchors to a
    /// single monotonic read per batch (`bh_tstamp_delta_ns` in `rx.rs`).
    pub tstamp_us: i64,
}

impl CapturedFrame<'_> {
    /// Whether the snaplen clipped this frame.
    pub fn clipped(&self) -> bool {
        self.wire_len > self.bytes.len()
    }
}

/// An open, bound, filtered BPF capture device.
///
/// One of these per interface. It owns its kernel buffer mirror (allocated
/// once, at open) and never allocates afterwards — the hot-path rule.
#[derive(Debug)]
pub(crate) struct BpfTap {
    fd: OwnedFd,
    device: String,
    interface: String,
    link: LinkType,
    buffer: Box<[u8]>,
    buffer_bytes: usize,
    /// Bytes of the last [`BpfTap::read_chunk`] that hold frames.
    filled: usize,
    /// `bs_drop` at the last [`BpfTap::sample_kernel_drops`], for deltas.
    /// `u_int` in the kernel, so this wraps every few hours at full rate
    /// and the delta is taken with wrapping arithmetic.
    last_drop_count: u32,
    /// What [`BpfTap::open`] was asked for, kept so the receive-path note
    /// can say which trade this run was measured under.
    config: TapConfig,
    /// The flows this tap was filtered to, kept so it can be opened again
    /// against the same interface when that interface comes back (V-03).
    flows: Box<[FlowFilter]>,
}

impl BpfTap {
    /// Open a device, bind it to `interface`, and install a filter that
    /// accepts exactly `flows`.
    ///
    /// Every failure here is a reason to fall back to the socket path, not
    /// a reason to stop: the caller turns it into a note on
    /// [`crate::RxReceiver::receive_path_note`].
    pub fn open(interface: &str, flows: &[FlowFilter], config: &TapConfig) -> io::Result<Self> {
        if interface.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a BPF tap must be bound to a named interface — \
                 InterfaceSelector::Default cannot say which one",
            ));
        }
        // A tap with no flows is legal since RX-01, and it is the whole
        // of what an empty wall opens: the interface is attached and the
        // filter rejects everything, so the kernel copies nothing until a
        // join installs a wider program. It used to be refused here
        // because the filter builder could not express it — an empty
        // program fell through to `Accept` — which `filter::build` now
        // handles as its first arm.
        //
        // The refusal was never about the tap; it was about the filter.
        // Batching with no timer is an unbounded wait: without immediate
        // mode the device only becomes readable when the buffer fills, so
        // a flow that stops mid-frame would strand whatever is in there
        // until the next one arrives. Refuse it here rather than ship a
        // configuration whose failure mode is silent latency.
        if !config.immediate && config.read_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a batched BPF tap needs a read timeout: with BIOCIMMEDIATE off and \
                 BIOCSRTIMEOUT zero the kernel never wakes a reader until the buffer fills",
            ));
        }

        let (fd, device) = open_device()?;

        // BIOCSBLEN must precede BIOCSETIF: the kernel allocates the
        // buffer when the interface is attached, and refuses to resize it
        // afterwards. Darwin clamps rather than fails, and writes back
        // what it gave us.
        let mut want = config.buffer_bytes.min(u32::MAX as usize) as libc::c_uint;
        ioctl(
            fd.as_raw_fd(),
            BIOCSBLEN,
            &mut want as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCSBLEN"))?;
        let granted = want as usize;

        let mut ifr = IfReq::new(interface)?;
        ioctl(
            fd.as_raw_fd(),
            BIOCSETIF,
            &mut ifr as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCSETIF"))?;

        // Immediate mode and the read timeout together decide how many
        // frames one `read` hands over, which is the single biggest cost
        // in this loop (M4-10). See [`TapConfig::immediate`] for the
        // measurement; the short version is that immediate mode makes
        // `poll` fire on the first frame and turns a batched receive path
        // back into one syscall per packet.
        //
        // The timer is set first and unconditionally. Immediate mode
        // overrides it in the kernel, so setting it in both modes costs
        // nothing and means the device is never left with whatever
        // timeout a previous owner of the node had installed.
        let timeout = to_timeval(config.read_timeout);
        let mut rtout = timeout;
        ioctl(
            fd.as_raw_fd(),
            BIOCSRTIMEOUT,
            &mut rtout as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCSRTIMEOUT"))?;

        let mut immediate: libc::c_uint = u32::from(config.immediate);
        ioctl(
            fd.as_raw_fd(),
            BIOCIMMEDIATE,
            &mut immediate as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCIMMEDIATE"))?;

        // `BIOCSSEESENT 0` — "do not show me frames this host sent" — is
        // deliberately NOT set, and that is a measured decision rather
        // than an omission. On Darwin the loopback interface presents its
        // traffic to BPF as *sent*, so turning it off captures precisely
        // nothing on `lo0` (measured, M2-09: 0 of 10 datagrams) and every
        // loopback test would pass by receiving no packets at all — the
        // worst possible failure. Left at the kernel default, `lo0`
        // delivers each datagram exactly once, and on a real interface an
        // inbound stream is unaffected either way. The cost is that a
        // future LunaLux *sender* (M4) transmitting to a group this
        // process also receives would see its own frames on the tap; the
        // flow filter would accept them, so that is a seam to revisit
        // when TX lands, not a problem M2 has.

        let mut dlt: libc::c_uint = 0;
        ioctl(
            fd.as_raw_fd(),
            BIOCGDLT,
            &mut dlt as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCGDLT"))?;
        let link = LinkType::from_dlt(dlt as u32).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "interface '{interface}' has link type {dlt}, which this crate cannot parse"
                ),
            )
        })?;

        // The filter is what keeps this affordable: the kernel copies only
        // frames belonging to a configured flow, so a media network
        // carrying other people's 2110 does not cost us a single byte of
        // buffer.
        let program = filter::build(link, flows, config.snaplen).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} flows do not fit one BPF filter program", flows.len()),
            )
        })?;
        let mut bf = BpfProgram {
            bf_len: program.len() as libc::c_uint,
            bf_insns: program.as_ptr() as *mut BpfInsn,
        };
        ioctl(
            fd.as_raw_fd(),
            BIOCSETF,
            &mut bf as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCSETF"))?;

        // Anything captured between BIOCSETIF and BIOCSETF got through
        // without the filter; start clean.
        let _ = ioctl(fd.as_raw_fd(), BIOCFLUSH, std::ptr::null_mut());

        set_nonblocking(fd.as_raw_fd()).map_err(context("O_NONBLOCK"))?;

        Ok(Self {
            fd,
            device,
            interface: interface.to_string(),
            link,
            // The read buffer must be exactly the kernel's buffer length:
            // BPF refuses a `read` of any other size.
            buffer: vec![0u8; granted].into_boxed_slice(),
            buffer_bytes: granted,
            filled: 0,
            last_drop_count: 0,
            config: *config,
            flows: flows.to_vec().into_boxed_slice(),
        })
    }

    /// Open this tap again, on the same interface, with the same filter
    /// and the same settings.
    ///
    /// What a returned interface needs on Darwin (V-03): unplugging an
    /// adapter detaches every BPF descriptor bound to it, and `read` on a
    /// detached descriptor returns `ENXIO` for good — replugging does not
    /// re-attach it, because the interface that came back is a new
    /// `ifnet`. Rejoining the group without this would restore the
    /// membership and still deliver nothing.
    ///
    /// The old device, its kernel buffer and this tap's mirror of it are
    /// released as the replacement is moved in. That is a heap
    /// allocation, and it is deliberately not on the hot path: it happens
    /// once per cable event, on a thread that has had nothing to receive
    /// for at least a second.
    pub fn reopen(&mut self) -> io::Result<()> {
        let fresh = Self::open(&self.interface, &self.flows, &self.config)?;
        *self = fresh;
        Ok(())
    }

    /// Replace this tap's kernel filter **while it is running**, without
    /// losing a frame of what it has already captured.
    ///
    /// MV-03's live join: a tile is patched, so the tap must start
    /// delivering a group it was not delivering before, and every other
    /// tile must not notice. Three things make that true, and all three
    /// matter:
    ///
    /// 1. **`BIOCSETFNR`, never `BIOCSETF`** — see that constant. The
    ///    reset the latter performs would throw away the buffered frames
    ///    of the flows that were already running.
    /// 2. **No `BIOCFLUSH`.** [`Self::open`] flushes after setting its
    ///    filter, because anything captured between `BIOCSETIF` and
    ///    `BIOCSETF` got through unfiltered and is not ours. Here there is
    ///    no such window: the tap has been filtered since it opened, so
    ///    everything in the buffer belongs to a flow we asked for, and
    ///    flushing would discard exactly the packets this method exists to
    ///    preserve.
    /// 3. **The mirror buffer is untouched.** `read_chunk` may have
    ///    already copied frames out of the kernel and not yet handed them
    ///    on; replacing the filter must not disturb `filled`.
    ///
    /// The new program is built here — an allocation, on the caller's
    /// thread — which is why the RX thread is handed a finished program
    /// rather than a flow list to compile.
    /// Compile and install in one step — the simple form, used by the
    /// measurement that proves the swap is lossless. The live-join path
    /// splits the two so the compile happens on the caller's thread.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_filter(&mut self, flows: &[FlowFilter]) -> io::Result<()> {
        let program = compile_filter(self.link, flows, self.config.snaplen)?;
        self.install_filter(program, flows.to_vec().into_boxed_slice())
    }

    /// Install a program compiled elsewhere.
    ///
    /// The live-join path (MV-03): the compile is an allocation and
    /// happens on the *caller's* thread, so all the RX thread does is the
    /// `ioctl`. `flows` is what the program accepts, recorded so a V-03
    /// `reopen` after a cable event comes back with the filter this tap is
    /// running rather than the one it was born with.
    /// `flows` is taken **already boxed**, because this runs on the RX
    /// thread during a live join and building it here would be a heap
    /// allocation on the thread the no-alloc rule is about. The caller
    /// compiled the program; it may as well have built the record too.
    pub fn install_filter(
        &mut self,
        program: Vec<BpfInsn>,
        flows: Box<[FlowFilter]>,
    ) -> io::Result<()> {
        let mut bf = BpfProgram {
            bf_len: program.len() as libc::c_uint,
            bf_insns: program.as_ptr() as *mut BpfInsn,
        };
        ioctl(
            self.fd.as_raw_fd(),
            BIOCSETFNR,
            &mut bf as *mut _ as *mut libc::c_void,
        )
        .map_err(context("BIOCSETFNR"))?;
        self.flows = flows;
        Ok(())
    }

    /// The flows this tap's kernel filter currently accepts.
    pub fn flows(&self) -> &[FlowFilter] {
        &self.flows
    }

    /// The snaplen a filter program for this tap must be compiled against.
    pub fn snaplen(&self) -> usize {
        self.config.snaplen
    }

    /// The batching trade this tap is running under, for the record in a
    /// bench artifact: a throughput or latency figure whose read mode was
    /// left to chance cannot be compared with any other.
    pub fn config(&self) -> TapConfig {
        self.config
    }

    /// The device node this tap holds, for the record in an artifact.
    pub fn device(&self) -> &str {
        &self.device
    }

    /// The interface it is bound to.
    pub fn interface(&self) -> &str {
        &self.interface
    }

    /// The kernel buffer actually granted, which is not necessarily what
    /// was asked for (Darwin clamps to `debug.bpf_maxbufsize`).
    pub fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }

    /// The link type the interface reported, which decides how frames are
    /// unwrapped.
    pub fn link(&self) -> LinkType {
        self.link
    }

    /// Read one chunk of frames. `Err(WouldBlock)` means nothing is
    /// waiting, exactly as with a non-blocking socket.
    ///
    /// The chunk stays owned by the tap; [`BpfTap::frames`] walks it.
    pub fn read_chunk(&mut self) -> io::Result<usize> {
        self.filled = 0;
        // SAFETY: `buffer` is a live, uniquely-borrowed allocation of
        // exactly `buffer_bytes` bytes — the length BPF requires a read to
        // use — and `read` writes no more than that.
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                self.buffer.as_mut_ptr() as *mut libc::c_void,
                self.buffer.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        self.filled = n as usize;
        Ok(self.filled)
    }

    /// Walk the frames in the chunk the last [`BpfTap::read_chunk`]
    /// returned.
    pub fn frames(&self) -> FrameIter<'_> {
        FrameIter {
            chunk: &self.buffer[..self.filled],
            offset: 0,
        }
    }

    /// Frames the kernel dropped for want of buffer space since the last
    /// call, via `BIOCGSTATS`.
    ///
    /// The honesty rule (packet-model.md rule 3) follows the packets: this
    /// is loss, it is ours to report, and it is the one number that says
    /// whether the reader kept up with the tap. Not called per frame — one
    /// ioctl per read batch would be a syscall we just saved.
    pub fn sample_kernel_drops(&mut self) -> u64 {
        let mut stats = BpfStat {
            bs_recv: 0,
            bs_drop: 0,
        };
        if ioctl(
            self.fd.as_raw_fd(),
            BIOCGSTATS,
            &mut stats as *mut _ as *mut libc::c_void,
        )
        .is_err()
        {
            return 0;
        }
        // `u_int`, so it wraps every few hours at full rate; sampled far
        // more often than that, a wrapping delta is exact.
        let delta = stats.bs_drop.wrapping_sub(self.last_drop_count);
        self.last_drop_count = stats.bs_drop;
        delta as u64
    }
}

impl AsRawFd for BpfTap {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Frames within one read chunk, each prefixed by a `struct bpf_hdr` and
/// padded out to `BPF_ALIGNMENT`.
pub(crate) struct FrameIter<'a> {
    chunk: &'a [u8],
    offset: usize,
}

impl<'a> Iterator for FrameIter<'a> {
    type Item = CapturedFrame<'a>;

    fn next(&mut self) -> Option<CapturedFrame<'a>> {
        loop {
            let remaining = self.chunk.len().checked_sub(self.offset)?;
            if remaining < BPF_HDR_MIN_LEN {
                return None;
            }
            let header = &self.chunk[self.offset..self.offset + BPF_HDR_MIN_LEN];
            // Native-endian: these bytes came from our own kernel, and
            // `bpf_hdr`'s fields are host-order. `bh_hdrlen` is read from
            // the frame rather than assumed, because it is not a constant
            // — see [`BPF_HDR_MIN_LEN`], where assuming it cost a bench
            // run.
            let tv_sec = i32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
            let tv_usec = i32::from_ne_bytes([header[4], header[5], header[6], header[7]]);
            let tstamp_us = tv_sec as i64 * 1_000_000 + tv_usec as i64;
            let caplen =
                u32::from_ne_bytes([header[8], header[9], header[10], header[11]]) as usize;
            let datalen =
                u32::from_ne_bytes([header[12], header[13], header[14], header[15]]) as usize;
            let hdrlen = u16::from_ne_bytes([header[16], header[17]]) as usize;

            // A header that does not describe a frame inside this chunk
            // means the chunk is not what we think it is; stopping is the
            // only safe move.
            if hdrlen < BPF_HDR_MIN_LEN {
                return None;
            }
            let start = self.offset.checked_add(hdrlen)?;
            let end = start.checked_add(caplen)?;
            if end > self.chunk.len() {
                return None;
            }
            self.offset = word_align(end);

            if caplen == 0 {
                continue;
            }
            return Some(CapturedFrame {
                bytes: &self.chunk[start..end],
                wire_len: datalen,
                tstamp_us,
            });
        }
    }
}

/// `BPF_WORDALIGN` — round up to the next multiple of `sizeof(int32_t)`.
fn word_align(x: usize) -> usize {
    (x + 3) & !3
}

/// Devices the boot daemon provisions (`scripts/setup-macos-bpf-capture.sh`,
/// R-40). Only the error text uses it: the scan below still tries all
/// [`MAX_BPF_DEVICES`].
const PROVISIONED_BPF_DEVICES: u32 = 32;

/// Open the first `/dev/bpf*` this process may have.
///
/// Darwin creates device nodes on demand — and root-only — so "all busy",
/// "not permitted" and "missing" are all normal answers, often at once: on
/// the 2026-09-26 bench day four group-accessible devices were busy, the
/// fifth was root-only and the rest did not exist. Reporting the *last*
/// error said "No such file or directory", which hid both real ones, so
/// every answer is tallied and [`no_device_message`] says what it adds up
/// to.
fn open_device() -> io::Result<(OwnedFd, String)> {
    let mut scan = DeviceScan::default();
    for index in 0..MAX_BPF_DEVICES {
        let path = format!("/dev/bpf{index}");
        let c_path = CString::new(path.clone()).expect("no interior NUL in a formatted path");
        // Read/write, then read-only: some ioctls historically want write
        // access, but a read-only grant is enough to receive and is what a
        // careful administrator would hand out.
        let mut failed = None;
        for mode in [libc::O_RDWR, libc::O_RDONLY] {
            // SAFETY: `c_path` is a live NUL-terminated string for the
            // duration of the call; `open` takes no other pointer.
            let fd = unsafe { libc::open(c_path.as_ptr(), mode | libc::O_CLOEXEC) };
            if fd >= 0 {
                // SAFETY: `fd` is a fresh, open descriptor this function
                // owns and hands over exactly once.
                return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, path));
            }
            let err = io::Error::last_os_error();
            let done = matches!(
                err.raw_os_error(),
                Some(libc::EBUSY) | Some(libc::ENXIO) | Some(libc::ENOENT)
            );
            failed = Some(err);
            if done {
                break; // no other mode will do better on this node
            }
        }
        if let Some(err) = failed {
            scan.record(index, &err);
        }
    }
    // The command an operator must never be told to run (R-48; the
    // owner, bench day 2026-09-27: "telling the user to run a terminal
    // command shouldn't happen") still exists for a developer reading
    // this process's own log — one line, never folded into the message
    // below.
    eprintln!("BPF capture setup (developers only): {}", setup_command());
    Err(io::Error::other(no_device_message(&scan)))
}

/// What every `/dev/bpfN` answered, when none could be opened.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DeviceScan {
    /// `EBUSY`: exists, this process may open it, another capture has it.
    busy: u32,
    /// `EACCES`/`EPERM`: exists, root-only (or this process is not in
    /// `access_bpf`).
    denied: u32,
    /// The first denied device — the one a busy host would have used next.
    first_denied: Option<u32>,
    /// Exists and failed some other way: the first such device and error.
    other: Option<(u32, i32)>,
}

impl DeviceScan {
    fn record(&mut self, index: u32, err: &io::Error) {
        match err.raw_os_error() {
            // Absent: never created, or past the kernel's limit.
            Some(libc::ENOENT) | Some(libc::ENXIO) => {}
            Some(libc::EBUSY) => self.busy += 1,
            Some(libc::EACCES) | Some(libc::EPERM) => {
                self.denied += 1;
                self.first_denied.get_or_insert(index);
            }
            code => {
                self.other.get_or_insert((index, code.unwrap_or(0)));
            }
        }
    }
}

/// The one sentence a person can act on, for a scan that found nothing —
/// two short lines: what is wrong, then where to fix it. Never a terminal
/// command (R-48; the owner, bench day 2026-09-27: "telling the user to
/// run a terminal command shouldn't happen"). It reaches the OBS source
/// panel's status line and the wall's overlay, so it points at LunaLux
/// Settings rather than repeating what that page already knows: its PTP
/// page (R-46) polls the live state and shows *Set up capture…* or "log
/// out and back in" as the moment calls for, so this message never has to
/// guess which. [`setup_command`] is for the caller's own debug line, not
/// for this string.
fn no_device_message(scan: &DeviceScan) -> String {
    const OPEN_SETTINGS: &str =
        "Open LunaLux Settings \u{2192} PTP \u{2192} Set up capture\u{2026}";
    // A provisioned machine with every device held still shows a
    // root-only one past the end: opening the last node makes the kernel
    // create the next, root-only. That one is not the problem, so enough
    // busy devices is "in use" whatever else the scan found.
    let mut said = match (scan.busy, scan.denied) {
        (0, 0) if scan.other.is_none() => format!("no BPF devices exist.\n{OPEN_SETTINGS}"),
        (0, 0) => "no BPF device could be opened.".to_string(),
        (busy, _) if busy >= PROVISIONED_BPF_DEVICES => format!(
            "all {busy} BPF devices are in use. Close another capture (tcpdump, Wireshark, \
             another LunaLux receiver)."
        ),
        (busy, 0) => format!("all {busy} BPF devices are in use.\n{OPEN_SETTINGS}"),
        (0, 1) => format!(
            "1 BPF device exists but it is not group-accessible to this process.\n{OPEN_SETTINGS}"
        ),
        (0, denied) => format!(
            "{denied} BPF devices exist but none is group-accessible to this process.\n\
             {OPEN_SETTINGS}"
        ),
        (busy, _) => format!(
            "all {busy} group-accessible BPF devices are in use, and /dev/bpf{} is not \
             group-accessible.\n{OPEN_SETTINGS}",
            scan.first_denied.unwrap_or(busy)
        ),
    };
    if let Some((index, code)) = scan.other {
        said.push_str(&format!(
            " (/dev/bpf{index}: {})",
            io::Error::from_raw_os_error(code)
        ));
    }
    said
}

/// The setup command, with the path of a copy this machine has: the
/// .pkg's (inside the Bench app) or the dev install's. Bare when neither
/// is found, which still names the script.
///
/// Never handed to [`no_device_message`] (R-48): this is what
/// `dev-update.sh` prints and what [`open_device`] logs for a developer,
/// not something an operator-facing surface may show.
fn setup_command() -> String {
    const SCRIPT: &str = "setup-macos-bpf-capture.sh";
    let mut candidates = vec![std::path::PathBuf::from(format!(
        "/Applications/LunaLux Bench.app/Contents/Resources/{SCRIPT}"
    ))];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            std::path::Path::new(&home)
                .join("Applications/LunaLux")
                .join(SCRIPT),
        );
    }
    match candidates.iter().find(|p| p.is_file()) {
        Some(path) => format!("sudo bash '{}'", path.display()),
        None => format!("sudo bash {SCRIPT}"),
    }
}

/// How many `/dev/bpfN` this process is permitted to open, busy or not.
///
/// What Bench warns on (R-40): each open capture — a receiver, the PTP
/// follower, a probe — holds one, so a machine with fewer than eight runs
/// out on a busy bench and the next receiver falls back to the socket
/// path. `access(2)`, not `open(2)`: a count must not take a device from
/// anyone, and a device another capture holds is still one this machine
/// has.
pub(crate) fn usable_devices() -> u32 {
    (0..MAX_BPF_DEVICES)
        .filter(|index| {
            let c_path = CString::new(format!("/dev/bpf{index}"))
                .expect("no interior NUL in a formatted path");
            // SAFETY: `c_path` is a live NUL-terminated string for the
            // duration of the call; `access` takes no other pointer.
            unsafe { libc::access(c_path.as_ptr(), libc::R_OK) == 0 }
        })
        .count() as u32
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is open and owned by the caller for the duration; both
    // calls take no pointers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl(fd: RawFd, request: libc::c_ulong, arg: *mut libc::c_void) -> io::Result<()> {
    // SAFETY: every caller passes a pointer to a live local of exactly the
    // type `request` is declared with in `<net/bpf.h>` (checked by the
    // layout tests below), and the kernel writes no more than that type.
    let rc = unsafe { libc::ioctl(fd, request, arg) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A `Duration` as the `struct timeval` `BIOCSRTIMEOUT` wants.
///
/// Saturating rather than wrapping: a timeout so long it overflows
/// `time_t` is a caller error, and clamping it to "as long as this can
/// express" is at least monotonic in the direction asked for.
fn to_timeval(d: Duration) -> libc::timeval {
    libc::timeval {
        tv_sec: d.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_usec: d.subsec_micros() as libc::suseconds_t,
    }
}

/// Name the ioctl in the error, so a failure is actionable rather than a
/// bare "Invalid argument" — the same rule [`crate::NetError`] follows.
fn context(op: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |source| io::Error::new(source.kind(), format!("{op}: {source}"))
}

// =====================================================================
// The `<net/bpf.h>` ABI
// =====================================================================

/// `_IOC` encoding from `<sys/ioccom.h>`: direction, parameter length,
/// group and number packed into one 32-bit request.
const IOC_VOID: libc::c_ulong = 0x2000_0000;
const IOC_OUT: libc::c_ulong = 0x4000_0000;
const IOC_IN: libc::c_ulong = 0x8000_0000;
const IOCPARM_MASK: libc::c_ulong = 0x1fff;

const fn ioc(dir: libc::c_ulong, group: u8, num: u8, len: usize) -> libc::c_ulong {
    dir | (((len as libc::c_ulong) & IOCPARM_MASK) << 16)
        | ((group as libc::c_ulong) << 8)
        | (num as libc::c_ulong)
}

const fn iow(group: u8, num: u8, len: usize) -> libc::c_ulong {
    ioc(IOC_IN, group, num, len)
}
const fn ior(group: u8, num: u8, len: usize) -> libc::c_ulong {
    ioc(IOC_OUT, group, num, len)
}
const fn iowr(group: u8, num: u8, len: usize) -> libc::c_ulong {
    ioc(IOC_IN | IOC_OUT, group, num, len)
}

/// `BIOCSBLEN` — `_IOWR('B', 102, u_int)`.
const BIOCSBLEN: libc::c_ulong = iowr(b'B', 102, std::mem::size_of::<libc::c_uint>());
/// `BIOCSETFNR` — `_IOW('B', 126, struct bpf_program)`: install a filter
/// **without resetting the descriptor**.
///
/// The whole of MV-03's live join rests on this one number. `BIOCSETF`
/// calls XNU's `reset_d()`, which throws away everything already captured
/// and zeroes the drop counters — so using it to add a flow to a running
/// tap would discard, on every patch, whatever the *other* flows had in
/// the buffer. That is MV-01's "a patch darkens every tile" failure made
/// smaller rather than fixed, which is what MV-03's brief says not to
/// ship.
///
/// `BIOCSETFNR` skips the reset: XNU's `bpf_setf` takes the command and
/// only calls `reset_d` when it is `BIOCSETF`. The buffered frames of
/// existing flows survive the swap, and the measurement in
/// [`tests::a_live_filter_swap_does_not_lose_the_flow_that_was_already_running`]
/// is what turns that reading of the source into a fact about this
/// machine.
const BIOCSETFNR: libc::c_ulong = iow(b'B', 126, std::mem::size_of::<BpfProgram>());

/// `BIOCSETF` — `_IOW('B', 103, struct bpf_program)`.
const BIOCSETF: libc::c_ulong = iow(b'B', 103, std::mem::size_of::<BpfProgram>());
/// `BIOCFLUSH` — `_IO('B', 104)`.
const BIOCFLUSH: libc::c_ulong = ioc(IOC_VOID, b'B', 104, 0);
/// `BIOCGDLT` — `_IOR('B', 106, u_int)`.
const BIOCGDLT: libc::c_ulong = ior(b'B', 106, std::mem::size_of::<libc::c_uint>());
/// `BIOCSETIF` — `_IOW('B', 108, struct ifreq)`.
const BIOCSETIF: libc::c_ulong = iow(b'B', 108, std::mem::size_of::<IfReq>());
/// `BIOCSRTIMEOUT` — `_IOW('B', 109, struct timeval)`.
///
/// Darwin's kernel spells this `BIOCSRTIMEOUT64` for a 64-bit process and
/// its `struct user64_timeval` is `{ int64_t; int32_t }` — 16 bytes with
/// the trailing padding, the same as userland's `struct timeval` here. The
/// layout test pins the encoded number so a mismatch is a failing test
/// rather than an `EINVAL` on a bench.
const BIOCSRTIMEOUT: libc::c_ulong = iow(b'B', 109, std::mem::size_of::<libc::timeval>());
/// `BIOCGSTATS` — `_IOR('B', 111, struct bpf_stat)`.
const BIOCGSTATS: libc::c_ulong = ior(b'B', 111, std::mem::size_of::<BpfStat>());
/// `BIOCIMMEDIATE` — `_IOW('B', 112, u_int)`.
const BIOCIMMEDIATE: libc::c_ulong = iow(b'B', 112, std::mem::size_of::<libc::c_uint>());
/// `BIOCSSEESENT` — `_IOW('B', 119, u_int)`. Not issued; see
/// [`BpfTap::open`] for why, and the layout test for why it is still
/// spelled out here.
#[cfg(test)]
const BIOCSSEESENT: libc::c_ulong = iow(b'B', 119, std::mem::size_of::<libc::c_uint>());

/// The fields of `struct bpf_hdr` — `<net/bpf.h>` — as bytes: on LP64
/// Darwin `bh_tstamp` is a `struct timeval32` (two `int32_t`), then
/// `bh_caplen` (4), `bh_datalen` (4) and `bh_hdrlen` (2). Eighteen.
///
/// **Not** `size_of::<bpf_hdr>()`, and the difference is the whole reason
/// this constant is named "min". Each frame's real header length is
/// `bh_hdrlen`, which BSD computes so that the *network-layer* header
/// ends up word-aligned:
///
/// ```text
/// bif_hdrlen = BPF_WORDALIGN(link_hdr_len + 18) - link_hdr_len
/// ```
///
/// which is **18** for Ethernet (`BPF_WORDALIGN(32) - 14`) and **20** for
/// `DLT_NULL` (`BPF_WORDALIGN(22) - 4`). Measured on this bench, M2-09,
/// after a first cut that treated 20 as a floor and therefore silently
/// discarded every Ethernet frame while working perfectly on loopback —
/// the exact shape of bug the "must never pass by receiving nothing" rule
/// in these tests exists to catch.
///
/// The timestamp (`bh_tstamp`, see [`CapturedFrame::tstamp_us`]) is read
/// but never trusted as an absolute value: it is a wall-clock `timeval`,
/// and packet-model.md's ratified `rx_time` source is the monotonic
/// domain. Darwin's BPF has no `BIOCSTSTAMP` to ask for a monotonic stamp
/// (FreeBSD does), so the BPF path anchors each read chunk to one
/// `timebase.now()` call and uses `bh_tstamp` only for the *deltas*
/// between frames inside that chunk (M3-04) — honest, and never a
/// wall-clock stamp smuggled into a monotonic field on its own.
const BPF_HDR_MIN_LEN: usize = 18;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct BpfStat {
    bs_recv: libc::c_uint,
    bs_drop: libc::c_uint,
}

/// `struct bpf_program` — the filter handed to `BIOCSETF`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct BpfProgram {
    bf_len: libc::c_uint,
    bf_insns: *mut BpfInsn,
}

/// `struct bpf_insn` — one classic-BPF instruction, 8 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BpfInsn {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

/// `struct ifreq` as `BIOCSETIF` reads it: only the name matters.
///
/// Declared locally rather than taken from `libc` because the size is part
/// of the ioctl *number* — `_IOW('B', 108, struct ifreq)` encodes it — so
/// a struct that is the wrong size does not merely misread a field, it
/// sends a request the kernel does not recognise. Darwin's `ifreq` is 32
/// bytes: a 16-byte name plus a union whose largest member is a 16-byte
/// `struct sockaddr`. The layout test below is the guard.
#[repr(C)]
struct IfReq {
    name: [libc::c_char; libc::IF_NAMESIZE],
    payload: [u8; 16],
}

impl IfReq {
    fn new(interface: &str) -> io::Result<Self> {
        let bytes = interface.as_bytes();
        if bytes.len() >= libc::IF_NAMESIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("interface name '{interface}' is too long"),
            ));
        }
        let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
        for (slot, byte) in name.iter_mut().zip(bytes) {
            *slot = *byte as libc::c_char;
        }
        Ok(Self {
            name,
            payload: [0u8; 16],
        })
    }
}

// =====================================================================
// The filter program
// =====================================================================

/// Building the classic-BPF program the kernel runs on every frame.
///
/// This is the difference between a receive path and a packet sniffer:
/// with a filter that names the flows, the kernel copies our stream and
/// nothing else, so a shared media segment costs us no buffer and no CPU.
/// Written out as instructions rather than pulled from `libpcap` because
/// the program is a dozen instructions of fixed shape and a compiler for
/// tcpdump's filter language is not something this project needs.
mod filter {
    use super::{BpfInsn, FlowFilter};
    use crate::link::{LinkType, AF_INET};

    // Instruction classes and modifiers — `<net/bpf.h>`.
    const LD: u16 = 0x00;
    const LDX: u16 = 0x01;
    const JMP: u16 = 0x05;
    const RET: u16 = 0x06;

    const W: u16 = 0x00;
    const H: u16 = 0x08;
    const B: u16 = 0x10;

    const ABS: u16 = 0x20;
    const IND: u16 = 0x40;
    const MSH: u16 = 0xa0;

    const JEQ: u16 = 0x10;
    const JSET: u16 = 0x40;
    const K: u16 = 0x00;

    const ETHERTYPE_IPV4: u32 = 0x0800;
    const ETHERTYPE_VLAN: u32 = 0x8100;
    const IP_PROTO_UDP: u32 = 17;
    /// Fragment-offset bits of the IPv4 flags/offset word. A frame with
    /// any of them set is a later fragment: no UDP header to read.
    const FRAG_OFFSET_MASK: u32 = 0x1fff;

    /// Symbolic jump targets, resolved once the program's layout is
    /// known. Classic BPF encodes jumps as unsigned offsets from the
    /// following instruction, so every target must lie *forward* of the
    /// jump — which is why accept and reject are appended last and the
    /// blocks below are ordered the way they are.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Target {
        /// Fall through to the next instruction.
        Next,
        /// The instruction at this index in the program being built.
        At(usize),
        Accept,
        Reject,
    }

    /// One instruction with unresolved jump targets.
    #[derive(Debug, Clone, Copy)]
    struct Pending {
        code: u16,
        jt: Target,
        jf: Target,
        k: u32,
    }

    fn stmt(code: u16, k: u32) -> Pending {
        Pending {
            code,
            jt: Target::Next,
            jf: Target::Next,
            k,
        }
    }

    fn jump(code: u16, k: u32, jt: Target, jf: Target) -> Pending {
        Pending { code, jt, jf, k }
    }

    /// Build the program for `link` accepting `flows`, capturing at most
    /// `snaplen` bytes of each frame.
    ///
    /// `None` when the program would not fit classic BPF's limits — more
    /// flows than an 8-bit jump offset can reach past. The caller falls
    /// back to the socket path rather than installing a filter that is
    /// subtly wrong.
    pub(super) fn build(
        link: LinkType,
        flows: &[FlowFilter],
        snaplen: usize,
    ) -> Option<Vec<BpfInsn>> {
        // **No flows: reject everything, explicitly.** A tap with no flows
        // is RX-01's flow-less tap — a wall waiting to be routed to — and
        // it must copy nothing until a join widens the filter.
        //
        // This arm is not an optimisation, it is a correctness fix. The
        // per-flow chain below is what ends in a jump to `Reject`; with no
        // flows the block's last instruction falls *through*, and what it
        // falls through to is the `Accept` return `resolve` appends. An
        // empty filter built by the general path would therefore accept
        // every IPv4/UDP frame on the interface — the opposite of what
        // "no flows" means, and the reason `BpfTap::open` used to refuse
        // the case outright rather than emit it.
        if flows.is_empty() {
            return resolve(vec![stmt(RET | K, 0)], snaplen);
        }

        let mut program: Vec<Pending> = Vec::new();

        match link {
            LinkType::Ethernet => {
                // An untagged frame and a single-tagged one put the IPv4
                // header at different offsets, and classic BPF cannot
                // carry a computed base into an absolute load — so the IP
                // block is emitted twice, once per offset.
                let untagged_start = 5 + ip_block_len(flows.len());

                program.push(stmt(LD | H | ABS, 12)); // 0: ethertype
                program.push(jump(
                    JMP | JEQ | K,
                    ETHERTYPE_IPV4,
                    Target::At(untagged_start),
                    Target::Next,
                )); // 1
                program.push(jump(
                    JMP | JEQ | K,
                    ETHERTYPE_VLAN,
                    Target::Next,
                    Target::Reject,
                )); // 2
                program.push(stmt(LD | H | ABS, 16)); // 3: inner ethertype
                program.push(jump(
                    JMP | JEQ | K,
                    ETHERTYPE_IPV4,
                    Target::Next,
                    Target::Reject,
                )); // 4
                program.extend(ip_block(18, 5, flows));
                debug_assert_eq!(program.len(), untagged_start);
                program.extend(ip_block(14, untagged_start, flows));
            }
            LinkType::Null => {
                // 4 bytes of address family in the capturing host's byte
                // order, so both orders are accepted (`ld` is big-endian).
                program.push(stmt(LD | W | ABS, 0)); // 0
                program.push(jump(JMP | JEQ | K, AF_INET, Target::At(3), Target::Next)); // 1
                program.push(jump(
                    JMP | JEQ | K,
                    AF_INET.swap_bytes(),
                    Target::Next,
                    Target::Reject,
                )); // 2
                program.extend(ip_block(4, 3, flows)); // 3
            }
        }

        resolve(program, snaplen)
    }

    /// Instructions [`ip_block`] emits for `flows`: four to qualify the
    /// IP header, then five per flow.
    ///
    /// Spelled out separately because the Ethernet program needs to know
    /// where the second copy of the block starts before it has built the
    /// first one.
    fn ip_block_len(flows: usize) -> usize {
        4 + flows * 5
    }

    /// The per-flow test chain, for an IPv4 header starting at `base`,
    /// emitted at program index `start`.
    ///
    /// Each flow is five instructions: reload the destination address,
    /// compare, read the destination port through the IHL, compare. A
    /// mismatch jumps to the *next flow's* first instruction rather than
    /// rejecting, so two flows may share an address or a port without
    /// shadowing each other — and, crucially, an address mismatch must
    /// skip this flow's own port test rather than falling into it.
    fn ip_block(base: u32, start: usize, flows: &[FlowFilter]) -> Vec<Pending> {
        let mut block = Vec::with_capacity(4 + flows.len() * 5);
        // protocol == UDP
        block.push(stmt(LD | B | ABS, base + 9));
        block.push(jump(
            JMP | JEQ | K,
            IP_PROTO_UDP,
            Target::Next,
            Target::Reject,
        ));
        // not a later fragment — there is no UDP header in one
        block.push(stmt(LD | H | ABS, base + 6));
        block.push(jump(
            JMP | JSET | K,
            FRAG_OFFSET_MASK,
            Target::Reject,
            Target::Next,
        ));

        for (index, flow) in flows.iter().enumerate() {
            let last = index + 1 == flows.len();
            // Five instructions per flow, the first four of the block
            // already emitted: this is where the next flow's chain begins.
            let next_flow = start + 4 + (index + 1) * 5;
            let on_miss = if last {
                Target::Reject
            } else {
                Target::At(next_flow)
            };
            // The port load clobbers A, so the address is reloaded per
            // flow. Four extra instructions per flow is nothing against
            // the copies the filter avoids.
            block.push(stmt(LD | W | ABS, base + 16));
            block.push(jump(
                JMP | JEQ | K,
                u32::from(flow.dst_ip),
                Target::Next,
                on_miss,
            ));
            // X = IPv4 header length, so options are skipped.
            block.push(stmt(LDX | B | MSH, base));
            block.push(stmt(LD | H | IND, base + 2));
            block.push(jump(
                JMP | JEQ | K,
                u32::from(flow.dst_port),
                Target::Accept,
                on_miss,
            ));
        }
        block
    }

    /// Resolve symbolic targets into the relative offsets classic BPF
    /// encodes, appending the two return instructions.
    fn resolve(program: Vec<Pending>, snaplen: usize) -> Option<Vec<BpfInsn>> {
        let accept = program.len();
        let reject = program.len() + 1;
        let mut out = Vec::with_capacity(program.len() + 2);

        for (index, pending) in program.iter().enumerate() {
            let offset = |target: Target| -> Option<u8> {
                let at = match target {
                    Target::Next => return Some(0),
                    Target::At(at) => at,
                    Target::Accept => accept,
                    Target::Reject => reject,
                };
                // Forward-only, and within an 8-bit offset.
                u8::try_from(at.checked_sub(index + 1)?).ok()
            };
            let (jt, jf) = if pending.code & 0x07 == JMP {
                (offset(pending.jt)?, offset(pending.jf)?)
            } else {
                (0, 0)
            };
            out.push(BpfInsn {
                code: pending.code,
                jt,
                jf,
                k: pending.k,
            });
        }

        // Accept: capture `snaplen` bytes. Reject: capture nothing, which
        // is how a BPF filter says "not interested".
        out.push(BpfInsn {
            code: RET | K,
            jt: 0,
            jf: 0,
            k: u32::try_from(snaplen).ok()?,
        });
        out.push(BpfInsn {
            code: RET | K,
            jt: 0,
            jf: 0,
            k: 0,
        });
        Some(out)
    }

    /// Run a program against a frame the way the kernel would, for the
    /// tests below: enough of a classic-BPF interpreter to prove the
    /// generated program means what the comments claim.
    #[cfg(test)]
    pub(super) fn simulate(program: &[BpfInsn], frame: &[u8]) -> u32 {
        let mut pc = 0usize;
        let mut a: u32 = 0;
        let mut x: u32 = 0;
        loop {
            let insn = *program.get(pc).expect("ran off the end of the program");
            pc += 1;
            let class = insn.code & 0x07;
            let size = insn.code & 0x18;
            let mode = insn.code & 0xe0;
            match class {
                LD => {
                    let at = match mode {
                        ABS => insn.k as usize,
                        IND => insn.k as usize + x as usize,
                        _ => panic!("unsupported ld mode {mode:#x}"),
                    };
                    a = match size {
                        W => match frame.get(at..at + 4) {
                            Some(b) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                            None => return 0,
                        },
                        H => match frame.get(at..at + 2) {
                            Some(b) => u16::from_be_bytes([b[0], b[1]]) as u32,
                            None => return 0,
                        },
                        B => match frame.get(at) {
                            Some(b) => *b as u32,
                            None => return 0,
                        },
                        _ => panic!("unsupported ld size {size:#x}"),
                    };
                }
                LDX => {
                    assert_eq!(mode, MSH, "only ldxb 4*([k]&0xf) is generated");
                    x = match frame.get(insn.k as usize) {
                        Some(b) => (*b as u32 & 0x0f) * 4,
                        None => return 0,
                    };
                }
                JMP => {
                    let taken = match insn.code & 0xf0 {
                        JEQ => a == insn.k,
                        JSET => a & insn.k != 0,
                        other => panic!("unsupported jmp op {other:#x}"),
                    };
                    pc += if taken {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                RET => return insn.k,
                other => panic!("unsupported class {other:#x}"),
            }
        }
    }
}

/// Compile a filter program for `flows`, without installing it.
///
/// Separated from [`BpfTap::install_filter`] so MV-03's live join can do
/// the expensive half on the caller's thread and hand the RX thread a
/// finished program — the brief's rule that joining is control-plane work
/// while the RX thread's steady state stays no-alloc.
pub(crate) fn compile_filter(
    link: LinkType,
    flows: &[FlowFilter],
    snaplen: usize,
) -> io::Result<Vec<BpfInsn>> {
    filter::build(link, flows, snaplen).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} flows do not fit one BPF filter program", flows.len()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{unwrap_frame, AF_INET};

    const OPEN_SETTINGS: &str =
        "Open LunaLux Settings \u{2192} PTP \u{2192} Set up capture\u{2026}";

    /// R-40's landmine: the bench-day scan — four busy, the fifth
    /// root-only, the rest missing — used to come out as "No such file or
    /// directory", the last error seen. It must name both real problems
    /// and where to fix them.
    #[test]
    fn a_busy_host_with_a_root_only_device_says_both_and_where_to_fix_it() {
        let mut scan = DeviceScan::default();
        let busy = io::Error::from_raw_os_error(libc::EBUSY);
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let missing = io::Error::from_raw_os_error(libc::ENOENT);
        for index in 0..4 {
            scan.record(index, &busy);
        }
        scan.record(4, &denied);
        for index in 5..MAX_BPF_DEVICES {
            scan.record(index, &missing);
        }
        let said = no_device_message(&scan);
        assert_eq!(
            said,
            format!(
                "all 4 group-accessible BPF devices are in use, and /dev/bpf4 is not \
                 group-accessible.\n{OPEN_SETTINGS}"
            )
        );
        assert!(!said.contains("No such file"), "{said}");
    }

    #[test]
    fn every_device_busy_says_how_many() {
        let busy = io::Error::from_raw_os_error(libc::EBUSY);
        let mut scan = DeviceScan::default();
        for index in 0..32 {
            scan.record(index, &busy);
        }
        assert_eq!(
            no_device_message(&scan),
            "all 32 BPF devices are in use. Close another capture (tcpdump, Wireshark, another \
             LunaLux receiver)."
        );
        let mut few = DeviceScan::default();
        for index in 0..4 {
            few.record(index, &busy);
        }
        assert_eq!(
            no_device_message(&few),
            format!("all 4 BPF devices are in use.\n{OPEN_SETTINGS}")
        );
    }

    /// Measured on a provisioned Mac: holding all 33 devices made the
    /// kernel create a root-only /dev/bpf33. That is not a setup problem.
    #[test]
    fn a_provisioned_machine_with_every_device_held_says_in_use() {
        let mut scan = DeviceScan::default();
        for index in 0..33 {
            scan.record(index, &io::Error::from_raw_os_error(libc::EBUSY));
        }
        scan.record(33, &io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(
            no_device_message(&scan),
            "all 33 BPF devices are in use. Close another capture (tcpdump, Wireshark, another \
             LunaLux receiver)."
        );
    }

    #[test]
    fn root_only_devices_say_not_group_accessible() {
        let mut scan = DeviceScan::default();
        for index in 0..4 {
            scan.record(index, &io::Error::from_raw_os_error(libc::EACCES));
        }
        assert_eq!(
            no_device_message(&scan),
            format!(
                "4 BPF devices exist but none is group-accessible to this process.\n\
                 {OPEN_SETTINGS}"
            )
        );
    }

    #[test]
    fn nothing_there_says_no_bpf_devices_exist() {
        let mut scan = DeviceScan::default();
        for index in 0..MAX_BPF_DEVICES {
            scan.record(index, &io::Error::from_raw_os_error(libc::ENOENT));
        }
        assert_eq!(
            no_device_message(&scan),
            format!("no BPF devices exist.\n{OPEN_SETTINGS}")
        );
    }

    /// R-48's landmine: an operator-facing capture message must never name
    /// a terminal command, in any scan shape this module can produce — the
    /// owner's words were "telling the user to run a terminal command
    /// shouldn't happen," and a future edit that quietly puts `setup_command`
    /// back into [`no_device_message`] must fail here, not at a bench day.
    #[test]
    fn no_device_message_never_says_sudo() {
        let eacces = io::Error::from_raw_os_error(libc::EACCES);
        let ebusy = io::Error::from_raw_os_error(libc::EBUSY);
        let enoent = io::Error::from_raw_os_error(libc::ENOENT);
        let eio = io::Error::from_raw_os_error(libc::EIO);

        let mut scans = Vec::new();

        let mut empty = DeviceScan::default();
        for index in 0..MAX_BPF_DEVICES {
            empty.record(index, &enoent);
        }
        scans.push(empty);

        let mut few_busy = DeviceScan::default();
        for index in 0..4 {
            few_busy.record(index, &ebusy);
        }
        scans.push(few_busy);

        let mut all_busy = DeviceScan::default();
        for index in 0..PROVISIONED_BPF_DEVICES {
            all_busy.record(index, &ebusy);
        }
        scans.push(all_busy);

        let mut one_denied = DeviceScan::default();
        one_denied.record(0, &eacces);
        scans.push(one_denied);

        let mut many_denied = DeviceScan::default();
        for index in 0..4 {
            many_denied.record(index, &eacces);
        }
        scans.push(many_denied);

        let mut mixed = DeviceScan::default();
        for index in 0..4 {
            mixed.record(index, &ebusy);
        }
        mixed.record(4, &eacces);
        scans.push(mixed);

        let mut other = DeviceScan::default();
        other.record(0, &eio);
        scans.push(other);

        for scan in &scans {
            let said = no_device_message(scan);
            assert!(
                !said.to_ascii_lowercase().contains("sudo"),
                "an operator-facing capture message must never name a terminal command: {said}"
            );
            assert!(
                !said.to_ascii_lowercase().contains("bash"),
                "an operator-facing capture message must never name a script to run: {said}"
            );
        }
    }

    /// The one number in this module that cannot be derived at runtime:
    /// the iterator needs a minimum header size before it can read
    /// `bh_hdrlen`, which is the real, per-link-type answer.
    #[test]
    fn the_bpf_header_minimum_matches_the_darwin_layout() {
        // timeval32 (8) + caplen (4) + datalen (4) + hdrlen (2).
        assert_eq!(BPF_HDR_MIN_LEN, 18);
        // And the minimum really is a minimum: BSD word-aligns the
        // *payload*, so Ethernet's `bh_hdrlen` is 18 and DLT_NULL's is 20.
        // Treating 20 as the floor discards every Ethernet frame.
        let bif_hdrlen = |link: usize| word_align(link + BPF_HDR_MIN_LEN) - link;
        assert_eq!(bif_hdrlen(14), 18, "Ethernet");
        assert_eq!(bif_hdrlen(4), 20, "DLT_NULL");
        assert!(bif_hdrlen(14) >= BPF_HDR_MIN_LEN);
        assert!(bif_hdrlen(4) >= BPF_HDR_MIN_LEN);

        assert_eq!(word_align(18), 20);
        assert_eq!(word_align(20), 20);
        assert_eq!(word_align(21), 24);
    }

    /// A chunk of two frames with an Ethernet-shaped `bh_hdrlen` of 18
    /// walks correctly. This is the regression guard for the bug above:
    /// it is expressible without a NIC, and without it only the bench
    /// would have noticed.
    #[test]
    fn the_frame_walk_handles_both_header_lengths() {
        for hdrlen in [18usize, 20] {
            let payload: Vec<u8> = (0..60u8).collect();
            let mut chunk = Vec::new();
            for _ in 0..2 {
                let start = chunk.len();
                chunk.resize(start + hdrlen, 0);
                chunk[start + 8..start + 12].copy_from_slice(&(payload.len() as u32).to_ne_bytes());
                chunk[start + 12..start + 16]
                    .copy_from_slice(&(payload.len() as u32).to_ne_bytes());
                chunk[start + 16..start + 18].copy_from_slice(&(hdrlen as u16).to_ne_bytes());
                chunk.extend_from_slice(&payload);
                chunk.resize(word_align(chunk.len()), 0);
            }

            let frames: Vec<_> = FrameIter {
                chunk: &chunk,
                offset: 0,
            }
            .collect();
            assert_eq!(frames.len(), 2, "bh_hdrlen {hdrlen}");
            for frame in frames {
                assert_eq!(frame.bytes, &payload[..], "bh_hdrlen {hdrlen}");
                assert!(!frame.clipped());
            }
        }
    }

    /// `bh_tstamp` (`tv_sec`, `tv_usec`) is combined into one
    /// microsecond count per frame, in chunk order — the raw material
    /// M3-04's batch anchoring subtracts to recover intra-batch spacing.
    /// Not an absolute clock (see [`BPF_HDR_MIN_LEN`]'s doc), so this only
    /// checks that the bytes are read as the fields they are.
    #[test]
    fn the_frame_walk_reads_bh_tstamp_as_microseconds() {
        let hdrlen = 18usize;
        let stamps = [(1_700_000_000i32, 250_000i32), (1_700_000_000, 250_003)];
        let payload = [0xCDu8; 16];
        let mut chunk = Vec::new();
        for (tv_sec, tv_usec) in stamps {
            let start = chunk.len();
            chunk.resize(start + hdrlen, 0);
            chunk[start..start + 4].copy_from_slice(&tv_sec.to_ne_bytes());
            chunk[start + 4..start + 8].copy_from_slice(&tv_usec.to_ne_bytes());
            chunk[start + 8..start + 12].copy_from_slice(&(payload.len() as u32).to_ne_bytes());
            chunk[start + 12..start + 16].copy_from_slice(&(payload.len() as u32).to_ne_bytes());
            chunk[start + 16..start + 18].copy_from_slice(&(hdrlen as u16).to_ne_bytes());
            chunk.extend_from_slice(&payload);
            chunk.resize(word_align(chunk.len()), 0);
        }

        let frames: Vec<_> = FrameIter {
            chunk: &chunk,
            offset: 0,
        }
        .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].tstamp_us, 1_700_000_000_250_000);
        assert_eq!(frames[1].tstamp_us, 1_700_000_000_250_003);
        assert_eq!(
            frames[1].tstamp_us - frames[0].tstamp_us,
            3,
            "the 3 µs gap the two frames were given must survive the read"
        );
    }

    /// A frame the snaplen clipped reports its true wire length, which is
    /// what makes truncation exact rather than a guess.
    #[test]
    fn a_clipped_frame_reports_its_wire_length() {
        let hdrlen = 18usize;
        let mut chunk = vec![0u8; hdrlen];
        chunk[8..12].copy_from_slice(&40u32.to_ne_bytes()); // caplen
        chunk[12..16].copy_from_slice(&1500u32.to_ne_bytes()); // datalen
        chunk[16..18].copy_from_slice(&(hdrlen as u16).to_ne_bytes());
        chunk.extend_from_slice(&[0xAB; 40]);

        let frame = FrameIter {
            chunk: &chunk,
            offset: 0,
        }
        .next()
        .expect("one frame");
        assert_eq!(frame.bytes.len(), 40);
        assert_eq!(frame.wire_len, 1500);
        assert!(frame.clipped());
    }

    /// Batching with no timer is an unbounded wait, and the check for it
    /// happens before any device is opened — so this test needs no BPF
    /// permission and runs everywhere.
    #[test]
    fn a_batched_tap_with_no_read_timeout_is_refused() {
        let flows = [FlowFilter {
            dst_ip: Ipv4Addr::new(239, 0, 0, 1),
            dst_port: 20000,
        }];
        let err = BpfTap::open(
            "lo0",
            &flows,
            &TapConfig {
                buffer_bytes: DEFAULT_BPF_BUFFER_BYTES,
                snaplen: 2048,
                immediate: false,
                read_timeout: Duration::ZERO,
            },
        )
        .expect_err("a batched tap with no timeout must not open");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("read timeout"),
            "the error should say what to fix: {err}"
        );
    }

    /// Immediate mode wakes on every frame, so it has nothing to time out
    /// and a zero timeout is a legitimate way to say so.
    #[test]
    fn an_immediate_tap_needs_no_read_timeout() {
        let flows = [FlowFilter {
            dst_ip: Ipv4Addr::new(239, 0, 0, 1),
            dst_port: 20000,
        }];
        let config = TapConfig {
            buffer_bytes: DEFAULT_BPF_BUFFER_BYTES,
            snaplen: 2048,
            immediate: true,
            read_timeout: Duration::ZERO,
        };
        // Opening may still fail on a host without the `access_bpf` grant;
        // what must not happen is a rejection for the missing timeout.
        if let Err(err) = BpfTap::open("lo0", &flows, &config) {
            assert!(
                !err.to_string().contains("read timeout"),
                "immediate mode was refused for a timeout it does not use: {err}"
            );
        }
    }

    /// A `Duration` has to reach the kernel as seconds and microseconds,
    /// not as one or the other.
    #[test]
    fn a_read_timeout_splits_into_seconds_and_microseconds() {
        let tv = to_timeval(Duration::from_micros(1_500_000));
        assert_eq!(tv.tv_sec, 1);
        assert_eq!(tv.tv_usec, 500_000);
        let tv = to_timeval(DEFAULT_BPF_READ_TIMEOUT);
        assert_eq!((tv.tv_sec, tv.tv_usec), (0, 1_000));
    }

    /// The ceiling is readable without root (Bench reads it for every
    /// operator), and it is at least the kernel's own out-of-the-box
    /// 512 KiB — anything less would mean the wrong sysctl or a truncated
    /// read.
    #[test]
    fn the_buffer_ceiling_reads_without_root() {
        let max = max_buffer_bytes().expect("debug.bpf_maxbufsize is readable");
        assert!(max >= 512 * 1024, "debug.bpf_maxbufsize read as {max}");
    }

    /// The `_IOC` arithmetic, checked against the numbers `<net/bpf.h>`
    /// encodes. Getting one of these wrong is a silently wrong ioctl on a
    /// device we do have permission for, which is far worse than a clean
    /// failure.
    #[test]
    fn ioctl_request_numbers_match_the_header() {
        assert_eq!(BIOCSBLEN, 0xc004_4266);
        assert_eq!(BIOCFLUSH, 0x2000_4268);
        assert_eq!(BIOCGDLT, 0x4004_426a);
        assert_eq!(BIOCIMMEDIATE, 0x8004_4270);
        assert_eq!(BIOCSSEESENT, 0x8004_4277);
        assert_eq!(BIOCGSTATS, 0x4008_426f);
        assert_eq!(BIOCSRTIMEOUT, 0x8010_426d);
        assert_eq!(
            std::mem::size_of::<libc::timeval>(),
            16,
            "Darwin's LP64 timeval, which is what BIOCSRTIMEOUT64 expects"
        );
        // Pointer-sized members, so these two are checked structurally.
        assert_eq!(BIOCSETF, iow(b'B', 103, std::mem::size_of::<BpfProgram>()));
        assert_eq!(BIOCSETIF, iow(b'B', 108, std::mem::size_of::<IfReq>()));
        assert_eq!(std::mem::size_of::<IfReq>(), 32, "Darwin's ifreq");
        assert_eq!(std::mem::size_of::<BpfInsn>(), 8);
    }

    fn ethernet_frame(vlan: bool, dst: Ipv4Addr, port: u16, payload_len: usize) -> Vec<u8> {
        let mut f = vec![0xAA; 6];
        f.extend_from_slice(&[0xBB; 6]);
        if vlan {
            f.extend_from_slice(&0x8100u16.to_be_bytes());
            f.extend_from_slice(&0x0064u16.to_be_bytes());
        }
        f.extend_from_slice(&0x0800u16.to_be_bytes());
        f.extend_from_slice(&ipv4_udp(dst, port, payload_len));
        f
    }

    fn ipv4_udp(dst: Ipv4Addr, port: u16, payload_len: usize) -> Vec<u8> {
        let udp_len = 8 + payload_len;
        let mut ip = vec![0x45, 0x00];
        ip.extend_from_slice(&((20 + udp_len) as u16).to_be_bytes());
        ip.extend_from_slice(&[0, 0, 0, 0]); // id, flags/frag
        ip.push(64);
        ip.push(17);
        ip.extend_from_slice(&[0, 0]);
        ip.extend_from_slice(&[10, 0, 0, 5]);
        ip.extend_from_slice(&dst.octets());
        ip.extend_from_slice(&5000u16.to_be_bytes());
        ip.extend_from_slice(&port.to_be_bytes());
        ip.extend_from_slice(&(udp_len as u16).to_be_bytes());
        ip.extend_from_slice(&[0, 0]);
        ip.resize(ip.len() + payload_len, 0x5a);
        ip
    }

    const SNAP: usize = 2048;

    /// **A tap with no flows copies nothing** — RX-01's flow-less tap,
    /// which is what an all-empty wall opens while it waits to be routed
    /// to.
    ///
    /// The assertion that matters is that the answer is *reject*, on both
    /// link types, for traffic that any configured flow would have
    /// accepted. Before RX-01 the general path could not express this: an
    /// empty flow list emitted the four qualifying instructions and then
    /// fell through to the `Accept` return, so the program accepted every
    /// IPv4/UDP frame on the interface. A tap opened on that filter would
    /// have copied the whole network into a buffer nobody reads — which
    /// is why the empty case was refused at the tap rather than built.
    #[test]
    fn a_filter_with_no_flows_rejects_everything() {
        let program = filter::build(LinkType::Ethernet, &[], SNAP).unwrap();
        for tagged in [false, true] {
            assert_eq!(
                filter::simulate(
                    &program,
                    &ethernet_frame(tagged, Ipv4Addr::new(239, 10, 10, 1), 20000, 100)
                ),
                0,
                "a flow-less tap captured an IPv4/UDP frame (tagged: {tagged})"
            );
        }

        // And on `lo0`'s DLT_NULL encapsulation, which is what every
        // loopback wall in this repo runs over.
        let program = filter::build(LinkType::Null, &[], SNAP).unwrap();
        for family in [AF_INET.to_ne_bytes(), AF_INET.swap_bytes().to_ne_bytes()] {
            let mut frame = family.to_vec();
            frame.extend_from_slice(&ipv4_udp(Ipv4Addr::new(127, 0, 0, 1), 20000, 32));
            assert_eq!(
                filter::simulate(&program, &frame),
                0,
                "a flow-less loopback tap captured a frame"
            );
        }
    }

    /// And the filter a join installs afterwards accepts exactly that
    /// flow — the flow-less program is a starting state, not a dead end.
    #[test]
    fn a_flow_joined_onto_a_flow_less_tap_is_accepted() {
        let wanted = Ipv4Addr::new(239, 10, 10, 1);
        let other = Ipv4Addr::new(239, 10, 10, 2);
        let widened = filter::build(
            LinkType::Ethernet,
            &[FlowFilter {
                dst_ip: wanted,
                dst_port: 20000,
            }],
            SNAP,
        )
        .unwrap();
        assert_eq!(
            filter::simulate(&widened, &ethernet_frame(false, wanted, 20000, 100)),
            SNAP as u32
        );
        assert_eq!(
            filter::simulate(&widened, &ethernet_frame(false, other, 20000, 100)),
            0
        );
    }

    #[test]
    fn the_ethernet_filter_accepts_only_the_configured_flows() {
        let wanted = Ipv4Addr::new(239, 10, 10, 1);
        let other = Ipv4Addr::new(239, 10, 10, 2);
        let flows = [FlowFilter {
            dst_ip: wanted,
            dst_port: 20000,
        }];
        let program = filter::build(LinkType::Ethernet, &flows, SNAP).unwrap();

        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, wanted, 20000, 100)),
            SNAP as u32,
            "our own flow was rejected"
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(true, wanted, 20000, 100)),
            SNAP as u32,
            "a VLAN-tagged copy of our flow was rejected"
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, other, 20000, 100)),
            0,
            "another group's traffic was accepted"
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, wanted, 20001, 100)),
            0,
            "another port on our group was accepted"
        );
    }

    #[test]
    fn the_ethernet_filter_rejects_non_udp_non_ipv4_and_fragments() {
        let wanted = Ipv4Addr::new(239, 10, 10, 1);
        let flows = [FlowFilter {
            dst_ip: wanted,
            dst_port: 20000,
        }];
        let program = filter::build(LinkType::Ethernet, &flows, SNAP).unwrap();

        let mut arp = ethernet_frame(false, wanted, 20000, 100);
        arp[12] = 0x08;
        arp[13] = 0x06;
        assert_eq!(filter::simulate(&program, &arp), 0, "ARP accepted");

        let mut tcp = ethernet_frame(false, wanted, 20000, 100);
        tcp[14 + 9] = 6;
        assert_eq!(filter::simulate(&program, &tcp), 0, "TCP accepted");

        let mut fragment = ethernet_frame(false, wanted, 20000, 100);
        fragment[14 + 6] = 0x00;
        fragment[14 + 7] = 0x20; // fragment offset 0x20
        assert_eq!(
            filter::simulate(&program, &fragment),
            0,
            "a later fragment was accepted"
        );
    }

    /// Two flows on one tap: each is accepted, and neither the crossed
    /// address/port pair nor a third group is.
    #[test]
    fn a_two_flow_filter_keeps_the_pairs_straight() {
        let a = Ipv4Addr::new(239, 10, 10, 1);
        let b = Ipv4Addr::new(239, 10, 10, 2);
        let flows = [
            FlowFilter {
                dst_ip: a,
                dst_port: 20000,
            },
            FlowFilter {
                dst_ip: b,
                dst_port: 20002,
            },
        ];
        let program = filter::build(LinkType::Ethernet, &flows, SNAP).unwrap();

        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, a, 20000, 8)),
            SNAP as u32
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, b, 20002, 8)),
            SNAP as u32
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, a, 20002, 8)),
            0,
            "crossed pair accepted"
        );
        assert_eq!(
            filter::simulate(&program, &ethernet_frame(false, b, 20000, 8)),
            0,
            "crossed pair accepted"
        );
    }

    /// `lo0`'s DLT_NULL encapsulation, which is what the loopback tests
    /// run over — in both byte orders, since the family word is written in
    /// host order.
    #[test]
    fn the_null_filter_accepts_our_flow_in_either_byte_order() {
        let wanted = Ipv4Addr::new(127, 0, 0, 1);
        let flows = [FlowFilter {
            dst_ip: wanted,
            dst_port: 20000,
        }];
        let program = filter::build(LinkType::Null, &flows, SNAP).unwrap();

        for family in [AF_INET.to_ne_bytes(), AF_INET.swap_bytes().to_ne_bytes()] {
            let mut frame = family.to_vec();
            frame.extend_from_slice(&ipv4_udp(wanted, 20000, 32));
            assert_eq!(filter::simulate(&program, &frame), SNAP as u32);

            let mut wrong = family.to_vec();
            wrong.extend_from_slice(&ipv4_udp(wanted, 20001, 32));
            assert_eq!(filter::simulate(&program, &wrong), 0);
        }
    }

    /// The filter and the userspace parser must agree about what belongs
    /// to a flow: a frame the kernel accepts must be one the parser can
    /// unwrap, or the tap would deliver packets nobody can place.
    #[test]
    fn everything_the_filter_accepts_the_parser_can_unwrap() {
        let wanted = Ipv4Addr::new(239, 10, 10, 1);
        let flows = [FlowFilter {
            dst_ip: wanted,
            dst_port: 20000,
        }];
        let program = filter::build(LinkType::Ethernet, &flows, SNAP).unwrap();
        for vlan in [false, true] {
            let frame = ethernet_frame(vlan, wanted, 20000, 1200);
            assert_eq!(filter::simulate(&program, &frame), SNAP as u32);
            let packet = unwrap_frame(LinkType::Ethernet, &frame).expect("parser disagreed");
            assert_eq!(packet.dst_ip, wanted);
            assert_eq!(packet.dst_port, 20000);
            assert_eq!(packet.payload.len(), 1200);
        }
    }

    /// A program has to fit classic BPF's 8-bit jump offsets. Rather than
    /// emit one that silently mis-jumps, `build` declines and the caller
    /// falls back to the socket path.
    #[test]
    fn an_unencodable_program_is_declined_rather_than_mis_encoded() {
        let flows: Vec<FlowFilter> = (0..64)
            .map(|i| FlowFilter {
                dst_ip: Ipv4Addr::new(239, 10, 10, i as u8),
                dst_port: 20000 + i,
            })
            .collect();
        assert!(filter::build(LinkType::Ethernet, &flows, SNAP).is_none());
    }

    /// The largest flow count that *does* encode still behaves.
    #[test]
    fn a_realistic_flow_count_encodes_and_works() {
        let flows: Vec<FlowFilter> = (0..8)
            .map(|i| FlowFilter {
                dst_ip: Ipv4Addr::new(239, 10, 10, i as u8),
                dst_port: 20000 + i,
            })
            .collect();
        let program = filter::build(LinkType::Ethernet, &flows, SNAP).unwrap();
        for flow in &flows {
            let frame = ethernet_frame(false, flow.dst_ip, flow.dst_port, 16);
            assert_eq!(
                filter::simulate(&program, &frame),
                SNAP as u32,
                "flow {flow:?} rejected by its own filter"
            );
        }
        let stranger = ethernet_frame(false, Ipv4Addr::new(239, 99, 99, 99), 20000, 16);
        assert_eq!(filter::simulate(&program, &stranger), 0);
    }
}

/// **MV-03's gate: does a live filter swap cost the flows already
/// running?**
///
/// Everything in MV-03 depends on the answer being no. If adding a group
/// to a running tap discards what the other groups had in the kernel
/// buffer, then "a patch touches only its own tile" is unachievable on
/// this platform by this route, and the brief says to stop and bring the
/// measurement rather than ship a smaller version of the same failure.
///
/// Reading XNU's `bpf_setf` says `BIOCSETFNR` skips the `reset_d()` that
/// `BIOCSETF` performs. Reading source is not measuring a machine, so this
/// does the thing itself: real traffic on `lo0`, a real tap, a real swap
/// in the middle of it, and every datagram accounted for by a sequence
/// number carried in its payload.
///
/// Needs a BPF device, so it skips loudly where there is none (CI, or a
/// developer who has not run `scripts/setup-macos-bpf-capture.sh`). A skip
/// that reads like a pass is how a platform assumption rots.
#[cfg(all(test, target_os = "macos"))]
mod live_filter_swap {
    use super::*;
    use crate::link::unwrap_frame;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const SNAP: usize = 2048;
    /// Loopback carries DLT_NULL, and the filter and parser both handle
    /// it — which is the point of testing here rather than on a NIC: no
    /// hardware, no cabling, and the same code path.
    const HOST: &str = "127.0.0.1";

    fn tap_config() -> TapConfig {
        TapConfig {
            snaplen: SNAP,
            buffer_bytes: 1 << 20,
            immediate: true,
            read_timeout: Duration::from_millis(10),
        }
    }

    /// A thread blasting sequence-numbered datagrams at `port` until told
    /// to stop. The sequence number is the first four bytes, which is what
    /// makes a gap detectable rather than merely a count being short.
    fn blast(port: u16, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<u32> {
        std::thread::spawn(move || {
            let socket = UdpSocket::bind((HOST, 0)).expect("a sender socket");
            let target = format!("{HOST}:{port}");
            let mut seq: u32 = 0;
            let mut payload = [0u8; 200];
            while !stop.load(Ordering::Relaxed) {
                payload[..4].copy_from_slice(&seq.to_be_bytes());
                if socket.send_to(&payload, &target).is_ok() {
                    seq = seq.wrapping_add(1);
                }
                // Gently: this test is about a filter swap, not about how
                // fast loopback goes, and a full-rate blast would measure
                // the kernel buffer instead.
                std::thread::sleep(Duration::from_micros(200));
            }
            seq
        })
    }

    /// Drain whatever the tap has, recording the sequence numbers seen on
    /// `port`.
    fn drain(tap: &mut BpfTap, port: u16, seen: &mut Vec<u32>) {
        let Ok(filled) = tap.read_chunk() else {
            return;
        };
        if filled == 0 {
            return;
        }
        let link = tap.link();
        for frame in tap.frames() {
            let Ok(packet) = unwrap_frame(link, frame.bytes) else {
                continue;
            };
            if packet.dst_port != port || packet.payload.len() < 4 {
                continue;
            }
            seen.push(u32::from_be_bytes([
                packet.payload[0],
                packet.payload[1],
                packet.payload[2],
                packet.payload[3],
            ]));
        }
    }

    #[test]
    fn a_live_filter_swap_does_not_lose_the_flow_that_was_already_running() {
        let established = 45_001u16;
        let joining = 45_002u16;
        let local: std::net::Ipv4Addr = HOST.parse().expect("a literal address");

        let mut tap = match BpfTap::open(
            "lo0",
            &[FlowFilter {
                dst_ip: local,
                dst_port: established,
            }],
            &tap_config(),
        ) {
            Ok(tap) => tap,
            Err(e) => {
                eprintln!(
                    "SKIPPING the live filter swap measurement: no usable BPF device ({e}). \
                     MV-03's central platform assumption was NOT checked in this run — see \
                     scripts/setup-macos-bpf-capture.sh."
                );
                return;
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let sender = blast(established, Arc::clone(&stop));

        let mut seen = Vec::new();
        // Settle: let the flow actually be arriving before anything is
        // changed, or the swap would land on an idle tap and prove
        // nothing.
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            drain(&mut tap, established, &mut seen);
        }
        let before = seen.len();
        assert!(
            before > 0,
            "no traffic reached the tap before the swap, so this measures nothing"
        );

        // **The swap, mid-flight.** A second flow joins; the first must
        // not notice.
        let swapped_at = seen.last().copied().unwrap_or(0);
        tap.set_filter(&[
            FlowFilter {
                dst_ip: local,
                dst_port: established,
            },
            FlowFilter {
                dst_ip: local,
                dst_port: joining,
            },
        ])
        .expect("a live filter swap");

        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            drain(&mut tap, established, &mut seen);
        }
        stop.store(true, Ordering::Relaxed);
        let sent = sender.join().expect("the sender thread ends");

        let after = seen.len() - before;
        assert!(
            after > 0,
            "the established flow stopped arriving after the swap: {before} datagrams before \
             it and none after, out of {sent} sent"
        );

        // The claim, stated as a gap check rather than a count: a missing
        // sequence number anywhere across the swap boundary is the
        // failure this whole brief turns on.
        let mut gaps = Vec::new();
        for pair in seen.windows(2) {
            if pair[1] != pair[0].wrapping_add(1) {
                gaps.push((pair[0], pair[1]));
            }
        }
        let across: Vec<_> = gaps
            .iter()
            .filter(|(from, _)| *from >= swapped_at.saturating_sub(2))
            .collect();

        eprintln!(
            "  live filter swap: {before} datagrams before, {after} after, {} sent; \
             {} gap(s) total, {} at the swap (seq {swapped_at})",
            sent,
            gaps.len(),
            across.len()
        );

        assert!(
            across.is_empty(),
            "the established flow lost datagrams at the moment a second flow joined its tap: \
             {across:?}. BIOCSETFNR was supposed to install the filter without resetting the \
             descriptor; if this fires, MV-03's live join cannot preserve delivery by this \
             route and the brief says to stop and bring the measurement."
        );
        assert!(
            gaps.is_empty(),
            "the established flow lost datagrams away from the swap too ({gaps:?}), so this \
             run cannot say anything about the swap itself — loopback was dropping."
        );
    }
}
