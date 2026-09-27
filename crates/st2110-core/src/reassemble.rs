//! Frame reassembly *logic*: which packets make up a frame, when that frame
//! is done, and what is missing from it.
//!
//! Pure and caller-driven, per this crate's charter: no buffers, no
//! geometry, no clock, no allocation. [`FrameAssembler`] is fed one
//! [`PacketMeta`] per arriving packet and answers with a [`Step`] telling
//! the caller what to do with its frame buffer. Pixel placement stays with
//! [`crate::scanline::Depacketizer`]; buffers, delivery and policy stay with
//! `lunalux-stream`.
//!
//! ```text
//!   packet meta ─▶ FrameAssembler::push ─▶ Step {
//!                                            finished_before: Option<FrameReport>,
//!                                            packet: Place | Discard,
//!                                            finished_with:   Option<FrameReport>,
//!                                          }
//! ```
//!
//! A caller loop is therefore always these three moves, in this order:
//!
//! ```
//! # use st2110_core::reassemble::{FrameAssembler, PacketMeta, PacketOutcome};
//! # fn place(_: &PacketMeta) {}
//! # fn deliver(_: st2110_core::reassemble::FrameReport) {}
//! # fn count_discard(_: st2110_core::reassemble::DiscardReason) {}
//! # let mut assembler = FrameAssembler::new();
//! # let meta = PacketMeta { ext_seq: 0, rtp_timestamp: 0, marker: true };
//! let step = assembler.push(meta);
//! if let Some(report) = step.finished_before {
//!     deliver(report);            // hand off the buffer, take a fresh one
//! }
//! match step.packet {
//!     PacketOutcome::Place { .. } => place(&meta),
//!     PacketOutcome::Discard(reason) => count_discard(reason),
//! }
//! if let Some(report) = step.finished_with {
//!     deliver(report);            // this packet was the frame's last
//! }
//! ```
//!
//! # Policies this module fixes (and why)
//!
//! **Frame boundaries.** A new frame starts when the RTP timestamp changes,
//! and the marker bit (`M`) marks a frame's last packet — both, because
//! either alone is unreliable on a lossy network: a lost marker packet is
//! caught by the timestamp change, and a frame whose successor never arrives
//! is still closed by its marker.
//!
//! **Delivery timing vs reordering.** A marked frame with no outstanding
//! holes is finished immediately — the lossless case pays no latency. A
//! marked frame that *is* missing packets stays open until the next frame's
//! first packet arrives, so packets reordered behind the marker still land
//! in their own frame instead of being counted as loss and then discarded as
//! too late. The cost is at most one frame period of extra latency, and only
//! on a frame that was already damaged.
//!
//! **Where a gap across a frame boundary is charged.** Loss is detected as
//! extended-sequence-number gaps, which say how many packets vanished but
//! not which frame they belonged to. When a gap straddles a boundary the
//! charge goes to the frame that is missing its marker (its tail is gone —
//! at minimum the marker packet itself), and otherwise to the new frame (a
//! frame whose leading rows never arrived). Either way the total is
//! conserved: every gap is charged exactly once, to exactly one frame.
//! Charging it to the previous frame does not exonerate the new one:
//! sequence numbers cannot say where the gap divides, so the new frame opens
//! with [`FrameReport::head_unproven`] set and cannot be reported `Complete`
//! until something else proves its head, which nothing here ever does.
//!
//! **Late packets are trusted only where a hole was measured.** A packet
//! behind the highest sequence number seen is placed (and un-counts one
//! missing packet) when it falls inside the open frame's most recent
//! detected gap and that slot has not already been filled; anything else
//! behind us is [`DiscardReason::Duplicate`]. Exact duplicate rejection
//! would need a per-frame receive bitmap; until something needs one, this
//! module errs toward *keeping a frame flagged damaged* rather than risking
//! a frame reported complete with a hole in it. The gap-fill bookkeeping
//! covers gaps up to [`GAP_FILL_TRACKING`] packets wide, which is every
//! reordering a 2110 network plausibly produces.

/// Packets accepted as "late" (behind the highest sequence number seen)
/// rather than treated as a stream restart. Generous: 4096 packets is
/// roughly a whole 1080p frame, far more reordering than a 2110 network
/// should ever produce.
pub const DEFAULT_REORDER_WINDOW: u32 = 4096;

/// A forward sequence jump larger than this is not loss, it is a different
/// sequence: sender restart, SSRC reuse, or a capture stitched together.
/// Charging ~4 million missing packets to a frame would be a lie, so the
/// assembler resynchronises instead (see [`FrameAssembler::resyncs`]).
pub const MAX_FORWARD_GAP: u32 = 1 << 22;

/// How many packets of a detected gap are tracked individually, so a
/// reordered packet filling one of them cannot be double-counted. Gaps wider
/// than this still count as loss; only their fill-once bookkeeping stops
/// after the first 64 slots.
pub const GAP_FILL_TRACKING: u32 = 64;

/// Combines the RTP sequence number with the 2110-20 payload header's
/// Extended Sequence Number into the 32-bit counter RFC 4175 defines: high
/// 16 bits from the payload header, low 16 from the RTP header.
pub fn ext_seq(ext_seq_num: u16, rtp_sequence_number: u16) -> u32 {
    ((ext_seq_num as u32) << 16) | rtp_sequence_number as u32
}

/// Everything [`FrameAssembler`] needs to know about an arriving packet.
/// Deliberately not the packet itself: no bytes, no borrow, no lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketMeta {
    /// 32-bit extended sequence number (see [`ext_seq`]).
    pub ext_seq: u32,
    /// RTP timestamp (90 kHz for video): constant across one frame.
    pub rtp_timestamp: u32,
    /// RTP marker bit: set on a frame's last packet.
    pub marker: bool,
}

impl PacketMeta {
    /// Build from the two wire fields the sequence number is split across.
    pub fn new(
        ext_seq_num: u16,
        rtp_sequence_number: u16,
        rtp_timestamp: u32,
        marker: bool,
    ) -> Self {
        Self {
            ext_seq: ext_seq(ext_seq_num, rtp_sequence_number),
            rtp_timestamp,
            marker,
        }
    }
}

/// Where a detected gap starts and how big it is, in extended sequence
/// numbers — the "position" half of loss reporting, so a human sees *where*
/// a stream broke rather than only how often.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LossPosition {
    /// Extended sequence number of the first packet that never arrived.
    pub at_ext_seq: u32,
    /// How many consecutive packets were missing from that point.
    pub missing: u32,
}

/// What became of one frame, reported when the frame is finished.
///
/// This is reassembly's honesty budget: how many packets went in, how many
/// are provably missing, and whether the frame ended the way a conformant
/// sender ends one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameReport {
    /// Index of this frame within this assembler's life, from 0.
    pub index: u64,
    /// The RTP timestamp every packet of the frame carried.
    pub rtp_timestamp: u32,
    /// Packets the caller was told to place into this frame.
    pub packets: u32,
    /// Packets provably missing from this frame (its charged gaps, less the
    /// slots reordered packets came back and filled).
    pub missing_packets: u32,
    /// Gaps charged to this frame that are still unfilled. Two lost packets
    /// side by side are one event; two lost packets a row apart are two.
    pub loss_events: u32,
    /// The last (highest-sequence) gap charged to this frame, if any still
    /// stands.
    pub last_loss: Option<LossPosition>,
    /// Packets that arrived out of order but still in time to be placed
    /// here. Not loss — a network-health signal.
    pub reordered_packets: u32,
    /// Whether a packet of this frame carried the RTP marker bit. False
    /// means the frame was closed by the next frame starting (or by
    /// [`FrameAssembler::flush`]), which is itself evidence of loss.
    pub marker_seen: bool,
    /// Extended sequence number of the first packet placed into the frame.
    pub first_ext_seq: u32,
    /// Extended sequence number of the last packet placed into the frame.
    pub last_ext_seq: u32,
    /// True when this frame opened right after a gap that was charged
    /// entirely to the *previous* frame (its tail was missing, so the
    /// evidence pointed there) rather than split at the boundary — which
    /// sequence numbers alone cannot do. This frame's own head is exactly
    /// the packets that vanished, so `missing_packets == 0` here does not
    /// mean the head was observed; it means nothing else was lost after it.
    pub head_unproven: bool,
}

impl FrameReport {
    /// A frame is complete when nothing is missing, the sender said it was
    /// done, and its own head was not the far side of a gap charged
    /// elsewhere. Anything else is damaged, and callers deliver it flagged
    /// (frame-model.md v1 policy) rather than silently.
    pub fn is_complete(&self) -> bool {
        self.marker_seen && self.missing_packets == 0 && !self.head_unproven
    }
}

/// Why a packet was not placed. Every variant is a counter in the session
/// above (packet-model.md rule 3: no silent discards).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardReason {
    /// A sequence number at or behind the highest seen that does not fill a
    /// measured hole in the open frame: a duplicate, a retransmission, or a
    /// straggler for a gap this module stopped tracking (see the module
    /// docs).
    Duplicate,
    /// The packet belongs to a frame that has already been handed off:
    /// reordered further than the frame's lifetime, or a stray straggler
    /// after a marker closed its frame.
    TooLate,
}

/// What to do with the packet just pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketOutcome {
    /// Place its SRD segments into the frame buffer being filled.
    Place {
        /// True when this packet is the first of a new frame, so the caller
        /// needs a fresh (or recycled) frame buffer before placing.
        starts_frame: bool,
    },
    /// Don't place it; count the reason.
    Discard(DiscardReason),
}

/// [`FrameAssembler::push`]'s answer: up to two frame completions around one
/// packet.
///
/// Both completions can occur in the same step — a frame whose only packet
/// carries the marker bit closes the previous frame *and* itself — so the
/// caller must honour them in field order: `finished_before`, then the
/// packet, then `finished_with`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a Step carries frames that are finished; dropping it loses them"]
pub struct Step {
    /// A frame that ended *before* this packet: hand its buffer off, then
    /// place this packet into a fresh one.
    pub finished_before: Option<FrameReport>,
    /// Whether to place this packet, and whether it opens a frame.
    pub packet: PacketOutcome,
    /// A frame that ended *with* this packet: place the packet first, then
    /// hand the buffer off.
    pub finished_with: Option<FrameReport>,
}

impl Step {
    fn discard(reason: DiscardReason) -> Self {
        Self {
            finished_before: None,
            packet: PacketOutcome::Discard(reason),
            finished_with: None,
        }
    }

    /// The frames this step finished, in the order the caller must deliver
    /// them.
    pub fn finished(&self) -> impl Iterator<Item = FrameReport> + '_ {
        self.finished_before.into_iter().chain(self.finished_with)
    }
}

/// The frame currently being filled.
#[derive(Debug, Clone, Copy)]
struct OpenFrame {
    rtp_timestamp: u32,
    packets: u32,
    missing: u32,
    loss_events: u32,
    last_loss: Option<LossPosition>,
    /// Which slots of `last_loss`'s gap have been filled by a reordered
    /// packet, bit 0 being `last_loss.at_ext_seq`. Only the first
    /// [`GAP_FILL_TRACKING`] slots of a gap are tracked.
    gap_filled: u64,
    reordered: u32,
    marker_seen: bool,
    first_ext_seq: u32,
    last_ext_seq: u32,
    /// See [`FrameReport::head_unproven`].
    head_unproven: bool,
}

impl OpenFrame {
    fn new(meta: &PacketMeta) -> Self {
        Self {
            rtp_timestamp: meta.rtp_timestamp,
            packets: 0,
            missing: 0,
            loss_events: 0,
            last_loss: None,
            gap_filled: 0,
            reordered: 0,
            marker_seen: false,
            first_ext_seq: meta.ext_seq,
            last_ext_seq: meta.ext_seq,
            head_unproven: false,
        }
    }

    fn charge_gap(&mut self, at_ext_seq: u32, missing: u32) {
        if missing == 0 {
            return;
        }
        self.missing = self.missing.saturating_add(missing);
        self.loss_events += 1;
        self.last_loss = Some(LossPosition {
            at_ext_seq,
            missing,
        });
        self.gap_filled = 0;
    }

    /// Offset of `ext_seq` within the most recent unfilled gap, if it lands
    /// in a slot that is still empty.
    fn unfilled_gap_slot(&self, ext_seq: u32) -> Option<u32> {
        let gap = self.last_loss?;
        let offset = ext_seq.wrapping_sub(gap.at_ext_seq);
        if offset >= gap.missing {
            return None;
        }
        if offset < GAP_FILL_TRACKING && self.gap_filled & (1 << offset) != 0 {
            return None; // already filled: this is a duplicate
        }
        Some(offset)
    }

    /// Record that `offset` of the current gap arrived after all.
    fn fill_gap_slot(&mut self, offset: u32) {
        if offset < GAP_FILL_TRACKING {
            self.gap_filled |= 1 << offset;
        }
        self.missing = self.missing.saturating_sub(1);
        self.reordered += 1;
        if self.missing == 0 {
            // Every hole came back: there was reordering, not loss, and the
            // report should say so.
            self.loss_events = 0;
            self.last_loss = None;
            self.gap_filled = 0;
        }
    }

    fn report(&self, index: u64) -> FrameReport {
        FrameReport {
            index,
            rtp_timestamp: self.rtp_timestamp,
            packets: self.packets,
            missing_packets: self.missing,
            loss_events: self.loss_events,
            last_loss: self.last_loss,
            reordered_packets: self.reordered,
            marker_seen: self.marker_seen,
            first_ext_seq: self.first_ext_seq,
            last_ext_seq: self.last_ext_seq,
            head_unproven: self.head_unproven,
        }
    }
}

/// Packets in, frame lifecycle out.
///
/// One assembler per essence (per SSRC, in practice): it tracks a single
/// sequence-number space and a single frame in flight. Cheap to hold, no
/// allocation ever, `Send` — it lives on the session thread that drives it.
#[derive(Debug)]
pub struct FrameAssembler {
    /// Highest extended sequence number seen so far, in RFC 1982 serial
    /// order. `None` until the first packet.
    highest: Option<u32>,
    open: Option<OpenFrame>,
    frames_finished: u64,
    reorder_window: u32,
    resyncs: u64,
}

impl FrameAssembler {
    /// An assembler with [`DEFAULT_REORDER_WINDOW`].
    pub fn new() -> Self {
        Self::with_reorder_window(DEFAULT_REORDER_WINDOW)
    }

    /// An assembler that accepts packets up to `reorder_window` behind the
    /// highest sequence number seen as late-but-placeable. Clamped to
    /// [`MAX_FORWARD_GAP`], beyond which "late" and "restarted" become
    /// indistinguishable.
    pub fn with_reorder_window(reorder_window: u32) -> Self {
        Self {
            highest: None,
            open: None,
            frames_finished: 0,
            reorder_window: reorder_window.min(MAX_FORWARD_GAP),
            resyncs: 0,
        }
    }

    /// Frames finished so far (delivered or dropped by the caller).
    pub fn frames_finished(&self) -> u64 {
        self.frames_finished
    }

    /// Times the sequence number jumped so far that gap accounting was
    /// abandoned rather than charge an invented loss count — a sender
    /// restart, an SSRC reuse, or a stitched capture.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Forget the sequence space, as if the next packet pushed were the
    /// first this assembler had ever seen (see [`push`](Self::push)'s
    /// `self.highest` check): closes whatever frame is open — reported as
    /// it stands, exactly like [`flush`](Self::flush) — and counts as a
    /// resync ([`resyncs`](Self::resyncs)).
    ///
    /// For a caller with evidence this module cannot see on its own. A run
    /// of packets landing inside the reorder window forever (MV-08: a
    /// second sender briefly sharing the multicast group left `highest`
    /// pinned to a sequence number close enough to the real stream's own
    /// that every packet after it reads as reordering rather than a
    /// restart) looks identical, from sequence numbers alone, to ordinary
    /// reordering that is about to resolve — that is the whole reason
    /// [`DEFAULT_REORDER_WINDOW`] exists rather than resyncing on every
    /// late packet. A caller that also watches a wall clock and sees no
    /// packet placed for far longer than any real reordering takes has
    /// proof this module doesn't have, and this is how it acts on it.
    pub fn force_resync(&mut self) -> Option<FrameReport> {
        self.resyncs += 1;
        self.highest = None;
        self.close_open_frame()
    }

    /// Whether a frame is currently being filled.
    pub fn is_frame_open(&self) -> bool {
        self.open.is_some()
    }

    /// The RTP timestamp of the frame being filled, if any.
    pub fn open_rtp_timestamp(&self) -> Option<u32> {
        self.open.as_ref().map(|f| f.rtp_timestamp)
    }

    /// The reorder window in effect.
    pub fn reorder_window(&self) -> u32 {
        self.reorder_window
    }

    /// Feed one packet. See the module docs for the caller loop.
    pub fn push(&mut self, meta: PacketMeta) -> Step {
        let Some(highest) = self.highest else {
            // First packet of this assembler's life. Nothing proves where
            // the frame it belongs to began, so no gap is charged; a caller
            // that cares whether it joined mid-frame checks the first
            // packet's SRD position, which this module deliberately cannot
            // see.
            return self.restart_at(meta);
        };

        // RFC 1982 serial comparison: the signed distance is the honest
        // reading of a wrapping counter.
        let distance = meta.ext_seq.wrapping_sub(highest) as i32;
        match distance {
            0 => Step::discard(DiscardReason::Duplicate),
            d if d > 0 => {
                let gap = (d - 1) as u32;
                if gap >= MAX_FORWARD_GAP {
                    self.resyncs += 1;
                    self.restart_at(meta)
                } else {
                    self.push_forward(meta, gap)
                }
            }
            d => {
                if d.unsigned_abs() <= self.reorder_window {
                    self.push_late(meta)
                } else {
                    // Too far back to be reordering: the sequence space
                    // itself must have restarted.
                    self.resyncs += 1;
                    self.restart_at(meta)
                }
            }
        }
    }

    /// Begin tracking a (new or restarted) sequence space at `meta`,
    /// closing whatever frame was open. No gap is charged: whatever
    /// happened before this packet is not knowable from sequence numbers.
    fn restart_at(&mut self, meta: PacketMeta) -> Step {
        let finished_before = self.close_open_frame();
        self.highest = Some(meta.ext_seq);
        self.open = Some(OpenFrame::new(&meta));
        self.place_into_open(meta, true, finished_before)
    }

    /// A packet beyond the highest sequence seen, `gap` packets having been
    /// skipped to reach it.
    fn push_forward(&mut self, meta: PacketMeta, gap: u32) -> Step {
        self.highest = Some(meta.ext_seq);
        let gap_at = meta.ext_seq.wrapping_sub(gap);

        let starts_new = match &self.open {
            None => true,
            Some(open) => open.rtp_timestamp != meta.rtp_timestamp,
        };

        if !starts_new {
            // Same frame: charge the gap here, then place.
            let open = self.open.as_mut().expect("checked Some above");
            open.charge_gap(gap_at, gap);
            return self.place_into_open(meta, false, None);
        }

        // A frame boundary. Charge a straddling gap to whichever frame the
        // evidence points at (see the module docs), then close. Charging it
        // to the previous frame does not clear the new frame: sequence
        // numbers cannot say where the gap divides, so the new frame's own
        // head is exactly as unproven as the packets that vanished, and it
        // must not be reported `Complete` on that account alone (see
        // [`FrameReport::head_unproven`]).
        let mut charged_to_previous = false;
        if let Some(open) = self.open.as_mut() {
            if !open.marker_seen && gap > 0 {
                open.charge_gap(gap_at, gap);
                charged_to_previous = true;
            }
        }
        let finished_before = self.close_open_frame();
        let mut open = OpenFrame::new(&meta);
        if charged_to_previous {
            open.head_unproven = true;
        } else {
            open.charge_gap(gap_at, gap);
        }
        self.open = Some(open);
        self.place_into_open(meta, true, finished_before)
    }

    /// A packet behind the highest sequence seen but inside the reorder
    /// window: placeable only if it fills a measured hole in the frame still
    /// being filled.
    fn push_late(&mut self, meta: PacketMeta) -> Step {
        let Some(open) = self.open.as_mut() else {
            return Step::discard(DiscardReason::TooLate);
        };
        if open.rtp_timestamp != meta.rtp_timestamp {
            return Step::discard(DiscardReason::TooLate);
        }
        let Some(slot) = open.unfilled_gap_slot(meta.ext_seq) else {
            return Step::discard(DiscardReason::Duplicate);
        };
        open.fill_gap_slot(slot);
        if open.first_ext_seq.wrapping_sub(meta.ext_seq) as i32 > 0 {
            open.first_ext_seq = meta.ext_seq;
        }
        self.place_into_open(meta, false, None)
    }

    /// Account for the packet in the open frame and decide whether that
    /// finishes it.
    fn place_into_open(
        &mut self,
        meta: PacketMeta,
        starts_frame: bool,
        finished_before: Option<FrameReport>,
    ) -> Step {
        let open = self.open.as_mut().expect("a frame is open here");
        open.packets += 1;
        open.marker_seen |= meta.marker;
        if meta.ext_seq.wrapping_sub(open.last_ext_seq) as i32 > 0 {
            open.last_ext_seq = meta.ext_seq;
        }

        // Finish now only if the sender said the frame was done *and*
        // nothing is outstanding; otherwise hold it open for stragglers
        // until the next frame arrives.
        let finished_with = if open.marker_seen && open.missing == 0 {
            self.close_open_frame()
        } else {
            None
        };

        Step {
            finished_before,
            packet: PacketOutcome::Place { starts_frame },
            finished_with,
        }
    }

    fn close_open_frame(&mut self) -> Option<FrameReport> {
        let open = self.open.take()?;
        let report = open.report(self.frames_finished);
        self.frames_finished += 1;
        Some(report)
    }

    /// Close the frame in flight, if any: teardown, the end of a replayed
    /// capture, or a stream that has gone quiet. The frame is reported as it
    /// stands — usually `marker_seen == false`, i.e. damaged.
    pub fn flush(&mut self) -> Option<FrameReport> {
        self.close_open_frame()
    }
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// Helpers shared by the unit tests and the property tests below.
#[cfg(test)]
mod fixture {
    use super::*;

    /// 90 kHz ticks per frame at 60 fps.
    pub const TICKS_PER_FRAME: u32 = 1500;

    /// A synthetic conformant stream: `frames` frames of `packets_per_frame`
    /// packets, contiguous sequence numbers, marker on each frame's last
    /// packet.
    pub fn stream(frames: u32, packets_per_frame: u32, first_seq: u32) -> Vec<PacketMeta> {
        let mut out = Vec::new();
        for f in 0..frames {
            for p in 0..packets_per_frame {
                out.push(PacketMeta {
                    ext_seq: first_seq.wrapping_add(f * packets_per_frame + p),
                    rtp_timestamp: 90_000 + f * TICKS_PER_FRAME,
                    marker: p + 1 == packets_per_frame,
                });
            }
        }
        out
    }

    /// Delete packets from a stream: packet `i` survives unless
    /// `drop_bits[i % drop_bits.len()]` says otherwise. A cheap, shrinkable
    /// way to express "any loss pattern" to proptest.
    pub fn keep(clean: &[PacketMeta], drop_bits: &[bool]) -> Vec<PacketMeta> {
        clean
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop_bits[i % drop_bits.len()])
            .map(|(_, meta)| *meta)
            .collect()
    }

    #[derive(Debug, Default)]
    pub struct Outcome {
        /// Reports in delivery order.
        pub reports: Vec<FrameReport>,
        pub placed: u32,
        pub discarded: u32,
        /// The frame still open at the end, if any.
        pub flushed: Option<FrameReport>,
    }

    impl Outcome {
        /// Every frame the assembler accounted for, flushed one included.
        pub fn all_frames(&self) -> Vec<FrameReport> {
            let mut all = self.reports.clone();
            all.extend(self.flushed);
            all
        }
    }

    /// Push every packet through a fresh assembler, then flush.
    pub fn drive(packets: &[PacketMeta]) -> Outcome {
        let mut asm = FrameAssembler::new();
        let mut outcome = Outcome::default();
        for meta in packets {
            let step = asm.push(*meta);
            outcome.reports.extend(step.finished_before);
            match step.packet {
                PacketOutcome::Place { .. } => outcome.placed += 1,
                PacketOutcome::Discard(_) => outcome.discarded += 1,
            }
            outcome.reports.extend(step.finished_with);
        }
        outcome.flushed = asm.flush();
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{stream, TICKS_PER_FRAME};
    use super::*;

    /// Push a packet that is expected to finish nothing.
    fn feed(assembler: &mut FrameAssembler, meta: PacketMeta) {
        let step = assembler.push(meta);
        assert_eq!(
            step.finished().count(),
            0,
            "unexpected frame completion: {step:?}"
        );
    }

    /// Drive an existing assembler, returning reports in delivery order.
    fn run(assembler: &mut FrameAssembler, packets: &[PacketMeta]) -> Vec<FrameReport> {
        let mut reports = Vec::new();
        for meta in packets {
            let step = assembler.push(*meta);
            reports.extend(step.finished());
        }
        reports
    }

    #[test]
    fn ext_seq_splices_the_two_wire_fields() {
        assert_eq!(ext_seq(0x0001, 0x2345), 0x0001_2345);
        assert_eq!(ext_seq(0xFFFF, 0xFFFF), u32::MAX);
        assert_eq!(
            PacketMeta::new(0x0002, 0x0003, 900, true).ext_seq,
            0x0002_0003
        );
    }

    #[test]
    fn clean_stream_yields_one_complete_frame_each() {
        let packets = stream(5, 4, 1000);
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        assert_eq!(reports.len(), 5);
        for (i, r) in reports.iter().enumerate() {
            assert!(r.is_complete(), "frame {i} not complete: {r:?}");
            assert_eq!(r.index, i as u64);
            assert_eq!(r.packets, 4);
            assert_eq!(r.missing_packets, 0);
            assert_eq!(r.loss_events, 0);
            assert_eq!(r.reordered_packets, 0);
            assert_eq!(r.rtp_timestamp, 90_000 + i as u32 * TICKS_PER_FRAME);
            assert_eq!(r.first_ext_seq, 1000 + i as u32 * 4);
            assert_eq!(r.last_ext_seq, 1003 + i as u32 * 4);
        }
        assert!(!asm.is_frame_open(), "every frame was closed by its marker");
        assert_eq!(asm.frames_finished(), 5);
        assert_eq!(asm.resyncs(), 0);
    }

    #[test]
    fn first_packet_of_a_frame_asks_for_a_fresh_buffer() {
        let packets = stream(2, 3, 0);
        let mut asm = FrameAssembler::new();
        let starts: Vec<bool> = packets
            .iter()
            .map(|m| match asm.push(*m).packet {
                PacketOutcome::Place { starts_frame } => starts_frame,
                other => panic!("expected Place, got {other:?}"),
            })
            .collect();
        assert_eq!(starts, vec![true, false, false, true, false, false]);
    }

    #[test]
    fn marker_bit_closes_a_lossless_frame_immediately() {
        let mut asm = FrameAssembler::new();
        let packets = stream(1, 2, 7);
        let first = asm.push(packets[0]);
        assert_eq!(first.finished_with, None, "the frame is not done yet");
        assert!(asm.is_frame_open());

        let second = asm.push(packets[1]);
        let report = second.finished_with.expect("marker finishes the frame");
        assert!(report.is_complete());
        assert!(
            !asm.is_frame_open(),
            "closed without waiting for the next frame"
        );
    }

    #[test]
    fn lost_packet_inside_a_frame_is_charged_to_that_frame_with_a_position() {
        let mut packets = stream(2, 4, 100);
        let dropped = packets.remove(1); // second packet of frame 0
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        assert_eq!(reports.len(), 2);
        let damaged = reports[0];
        assert!(!damaged.is_complete());
        assert!(damaged.marker_seen, "its marker still arrived");
        assert_eq!(damaged.missing_packets, 1);
        assert_eq!(damaged.loss_events, 1);
        assert_eq!(
            damaged.last_loss,
            Some(LossPosition {
                at_ext_seq: dropped.ext_seq,
                missing: 1
            })
        );
        assert_eq!(damaged.packets, 3);
        assert!(reports[1].is_complete(), "the next frame is unaffected");
    }

    #[test]
    fn a_frame_missing_its_marker_is_charged_the_boundary_gap() {
        // Drop the last (marker) packet of frame 0: nothing closes it until
        // frame 1 starts, and the gap belongs to frame 0's tail.
        let mut packets = stream(2, 4, 0);
        let dropped = packets.remove(3);
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        assert_eq!(reports.len(), 2);
        let damaged = reports[0];
        assert!(!damaged.marker_seen, "the marker packet is what was lost");
        assert!(!damaged.is_complete());
        assert_eq!(damaged.missing_packets, 1);
        assert_eq!(
            damaged.last_loss,
            Some(LossPosition {
                at_ext_seq: dropped.ext_seq,
                missing: 1
            })
        );
        // Sequence numbers cannot say whether the one lost packet was
        // frame 0's marker or frame 1's true first packet (M4-09): the gap
        // was charged to frame 0, so frame 1 opens with an unproven head
        // and cannot be called complete even though nothing else of it is
        // missing.
        let frame1 = reports[1];
        assert!(frame1.marker_seen);
        assert_eq!(frame1.missing_packets, 0);
        assert!(frame1.head_unproven);
        assert!(!frame1.is_complete(), "{frame1:?}");
    }

    #[test]
    fn leading_loss_is_charged_to_the_frame_that_lost_its_head() {
        // Frame 0 completes with its marker; frame 1's first two packets are
        // lost, so the gap belongs to frame 1.
        let mut packets = stream(2, 4, 0);
        packets.remove(4);
        packets.remove(4);
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        assert_eq!(reports.len(), 1, "frame 1 is damaged, so it waits");
        assert!(reports[0].is_complete(), "frame 0 was whole");
        // Frame 1 arrived marked but with a hole, so it stays open for
        // stragglers; nothing follows it here, so teardown reports it.
        let damaged = asm.flush().expect("frame 1 was still open");
        assert!(damaged.marker_seen);
        assert_eq!(damaged.missing_packets, 2);
        assert_eq!(damaged.loss_events, 1);
        assert_eq!(
            damaged.last_loss,
            Some(LossPosition {
                at_ext_seq: 4,
                missing: 2
            })
        );
        assert_eq!(damaged.packets, 2);
    }

    #[test]
    fn boundary_gap_leaves_the_new_frame_unproven_not_complete() {
        // M4-08's reproduction: frame 0's marker and frame 1's first two
        // packets are all lost in one run, so the boundary-straddling gap
        // (seq 9, 10, 11) is charged entirely to frame 0 — its tail is what
        // the evidence points at. Frame 1 must not be reported complete
        // just because nothing *else* went missing from it: its own head
        // is exactly what vanished.
        let mut packets = stream(2, 10, 0);
        packets.retain(|m| !(9..=11).contains(&m.ext_seq));
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        // Frame 1's marker arrives with nothing else outstanding, so (per
        // this module's own delivery-timing policy) it closes immediately
        // rather than waiting for stragglers — both frames close within
        // this run.
        assert_eq!(reports.len(), 2);
        let frame0 = reports[0];
        assert!(!frame0.marker_seen, "frame 0's marker was lost");
        assert!(!frame0.is_complete());
        assert_eq!(frame0.packets, 9);
        assert_eq!(frame0.missing_packets, 3);

        let frame1 = reports[1];
        assert!(frame1.marker_seen, "frame 1's marker did arrive");
        assert_eq!(frame1.packets, 8);
        assert_eq!(frame1.missing_packets, 0, "no further loss inside frame 1");
        assert!(
            frame1.head_unproven,
            "frame 1 opened right after a gap charged to frame 0"
        );
        assert!(
            !frame1.is_complete(),
            "frame 1's own head is exactly what the gap took: {frame1:?}"
        );
        assert!(asm.flush().is_none(), "nothing left open");
    }

    #[test]
    fn reordered_packets_are_placed_and_do_not_look_like_loss() {
        // Frame 0's packets arrive 0, 2, 1, 3(marker).
        let clean = stream(1, 4, 0);
        let packets = [clean[0], clean[2], clean[1], clean[3]];
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);

        assert_eq!(reports.len(), 1);
        let report = reports[0];
        assert!(
            report.is_complete(),
            "reordering within a frame is not loss: {report:?}"
        );
        assert_eq!(report.packets, 4);
        assert_eq!(report.reordered_packets, 1);
        assert_eq!(
            report.loss_events, 0,
            "the hole was filled, so no event stands"
        );
        assert_eq!(report.last_loss, None);
        assert_eq!(report.first_ext_seq, 0);
        assert_eq!(report.last_ext_seq, 3);
    }

    #[test]
    fn a_marker_that_arrives_early_still_waits_for_the_stragglers() {
        // Marker first, then the packets it was supposed to follow.
        let clean = stream(1, 3, 0);
        let packets = [clean[0], clean[2], clean[1]];
        let mut asm = FrameAssembler::new();

        let step = asm.push(packets[0]);
        assert!(step.finished_with.is_none());
        let step = asm.push(packets[1]);
        assert!(
            step.finished_with.is_none(),
            "a marked frame with a hole stays open for reordered packets"
        );
        let step = asm.push(packets[2]);
        let report = step
            .finished_with
            .expect("the hole is filled, so the marked frame closes");
        assert!(report.is_complete(), "{report:?}");
        assert_eq!(report.reordered_packets, 1);
    }

    #[test]
    fn a_straggler_for_a_delivered_frame_is_discarded_and_counted() {
        let clean = stream(2, 2, 0);
        let mut asm = FrameAssembler::new();
        run(&mut asm, &clean);
        // Frame 0 completed on its marker; a late packet for it now arrives.
        let step = asm.push(clean[1]);
        assert_eq!(step.packet, PacketOutcome::Discard(DiscardReason::TooLate));
        assert_eq!(step.finished_before, None);
        assert_eq!(step.finished_with, None);
    }

    #[test]
    fn repeated_sequence_number_is_a_counted_duplicate() {
        let clean = stream(1, 3, 50);
        let mut asm = FrameAssembler::new();
        feed(&mut asm, clean[0]);
        let step = asm.push(clean[0]);
        assert_eq!(
            step.packet,
            PacketOutcome::Discard(DiscardReason::Duplicate)
        );
    }

    #[test]
    fn a_duplicate_cannot_fill_a_hole_twice() {
        // Frame 0: 0, 2 (hole at 1), then 1 fills it, then 1 again.
        let clean = stream(1, 4, 0);
        let mut asm = FrameAssembler::new();
        feed(&mut asm, clean[0]);
        feed(&mut asm, clean[2]);
        assert_eq!(
            asm.push(clean[1]).packet,
            PacketOutcome::Place {
                starts_frame: false
            }
        );
        assert_eq!(
            asm.push(clean[1]).packet,
            PacketOutcome::Discard(DiscardReason::Duplicate),
            "the slot was already filled"
        );
        let report = asm.push(clean[3]).finished_with.expect("marker closes it");
        assert_eq!(
            report.packets, 4,
            "four distinct packets placed out of five pushes"
        );
        assert_eq!(report.reordered_packets, 1);
        assert!(report.is_complete());
    }

    #[test]
    fn one_packet_frames_can_finish_two_frames_in_one_step() {
        // Every packet is a whole frame, and frame 0's marker is lost, so
        // frame 1's single packet closes frame 0 *and* itself.
        let packets = [
            PacketMeta {
                ext_seq: 0,
                rtp_timestamp: 900,
                marker: false,
            },
            PacketMeta {
                ext_seq: 1,
                rtp_timestamp: 900 + TICKS_PER_FRAME,
                marker: true,
            },
        ];
        let mut asm = FrameAssembler::new();
        feed(&mut asm, packets[0]);
        let step = asm.push(packets[1]);
        let before = step.finished_before.expect("frame 0 closes first");
        let with = step.finished_with.expect("frame 1 closes with this packet");
        assert!(!before.marker_seen);
        assert!(with.is_complete());
        assert_eq!(step.finished().count(), 2);
        assert_eq!(before.index, 0);
        assert_eq!(with.index, 1);
    }

    #[test]
    fn flush_reports_the_frame_still_in_flight() {
        let packets = stream(1, 4, 0);
        let mut asm = FrameAssembler::new();
        run(&mut asm, &packets[..2]);
        let report = asm.flush().expect("a frame was open");
        assert!(!report.marker_seen);
        assert!(!report.is_complete());
        assert_eq!(report.packets, 2);
        assert!(!asm.is_frame_open());
        assert!(asm.flush().is_none(), "nothing left to flush");
    }

    #[test]
    fn sequence_numbers_wrap_without_inventing_loss() {
        let packets = stream(3, 4, u32::MAX - 5);
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);
        assert_eq!(reports.len(), 3);
        for r in &reports {
            assert!(r.is_complete(), "{r:?}");
            assert_eq!(r.missing_packets, 0);
        }
        assert_eq!(asm.resyncs(), 0);
    }

    #[test]
    fn a_wild_sequence_jump_resyncs_instead_of_charging_millions() {
        let mut asm = FrameAssembler::new();
        run(&mut asm, &stream(1, 2, 0));
        let step = asm.push(PacketMeta {
            ext_seq: 50_000_000,
            rtp_timestamp: 12_345,
            marker: false,
        });
        assert_eq!(step.packet, PacketOutcome::Place { starts_frame: true });
        assert_eq!(asm.resyncs(), 1);
        let report = asm.flush().unwrap();
        assert_eq!(
            report.missing_packets, 0,
            "a resync charges nothing: the count would be fiction"
        );
    }

    #[test]
    fn a_packet_far_behind_resyncs_rather_than_pretending_to_be_late() {
        let mut asm = FrameAssembler::with_reorder_window(8);
        run(&mut asm, &stream(1, 4, 1_000_000));
        let step = asm.push(PacketMeta {
            ext_seq: 10,
            rtp_timestamp: 7,
            marker: false,
        });
        assert_eq!(step.packet, PacketOutcome::Place { starts_frame: true });
        assert_eq!(asm.resyncs(), 1);
        assert_eq!(asm.open_rtp_timestamp(), Some(7));
        // And the restarted space is tracked from here, not resynced again.
        let step = asm.push(PacketMeta {
            ext_seq: 11,
            rtp_timestamp: 7,
            marker: true,
        });
        assert!(step.finished_with.is_some());
        assert_eq!(asm.resyncs(), 1);
    }

    #[test]
    fn reorder_window_is_clamped_to_the_forward_gap_limit() {
        let asm = FrameAssembler::with_reorder_window(u32::MAX);
        assert_eq!(asm.reorder_window(), MAX_FORWARD_GAP);
    }

    #[test]
    fn force_resync_closes_the_open_frame_and_counts_itself() {
        let mut asm = FrameAssembler::new();
        // Two packets into an otherwise-unfinished frame: still open when
        // the watchdog fires.
        feed(&mut asm, PacketMeta::new(0, 0, 900, false));
        feed(&mut asm, PacketMeta::new(0, 1, 900, false));
        assert!(asm.is_frame_open());

        let report = asm.force_resync().expect("the open frame is reported");
        assert_eq!(report.packets, 2);
        assert!(!report.marker_seen, "closed by the watchdog, not a marker");
        assert!(!asm.is_frame_open());
        assert_eq!(asm.resyncs(), 1);

        // A packet whose sequence number is well within the old reorder
        // window — exactly the class of packet this exists for — starts a
        // fresh frame instead of being read as a duplicate or a straggler.
        let step = asm.push(PacketMeta::new(0, 1, 90_900, false));
        assert_eq!(step.packet, PacketOutcome::Place { starts_frame: true });
        assert_eq!(asm.resyncs(), 1, "one call, one resync, not two");
    }

    #[test]
    fn force_resync_with_nothing_open_reports_nothing() {
        let mut asm = FrameAssembler::new();
        assert_eq!(asm.force_resync(), None);
        assert_eq!(
            asm.resyncs(),
            1,
            "still counted, even with no frame to close"
        );

        let step = asm.push(PacketMeta::new(0, 0, 900, true));
        assert!(
            step.finished_with.is_some(),
            "the marker closed it on its own"
        );
        assert!(!asm.is_frame_open());
    }

    #[test]
    fn a_stall_inside_the_reorder_window_never_recovers_without_force_resync() {
        // The MV-08 shape: an interloper's packet ran the sequence number
        // far ahead and closed its own frame clean, so nothing is left
        // open and `highest` simply sits pinned there — inside the
        // reorder window, so the real stream's own, much lower numbers
        // are read as stragglers for a frame that is already gone, and
        // nothing about pushing more of them ever changes that.
        let mut asm = FrameAssembler::with_reorder_window(8_000);
        let step = asm.push(PacketMeta::new(0, 5_001, 900, true));
        assert!(
            step.finished_with.is_some(),
            "a whole one-packet frame closes on its own marker"
        );
        assert!(!asm.is_frame_open());

        for _ in 0..5 {
            let step = asm.push(PacketMeta::new(0, 1, 900, true));
            assert_eq!(step.packet, PacketOutcome::Discard(DiscardReason::TooLate));
        }

        // The watchdog is the only way out.
        asm.force_resync();
        let step = asm.push(PacketMeta::new(0, 1, 900, true));
        assert_eq!(step.packet, PacketOutcome::Place { starts_frame: true });
    }

    #[test]
    fn timestamp_change_without_a_marker_still_starts_a_new_frame() {
        // A sender that never sets M (non-conformant, but seen in the wild)
        // must still produce frames.
        let packets: Vec<PacketMeta> = stream(3, 2, 0)
            .into_iter()
            .map(|mut m| {
                m.marker = false;
                m
            })
            .collect();
        let mut asm = FrameAssembler::new();
        let reports = run(&mut asm, &packets);
        assert_eq!(reports.len(), 2, "the last frame is open until flush");
        for r in &reports {
            assert!(!r.marker_seen);
            assert!(!r.is_complete(), "no marker means we cannot claim complete");
            assert_eq!(r.missing_packets, 0, "nothing was actually lost");
            assert_eq!(r.packets, 2);
        }
        assert!(asm.flush().is_some());
    }
}

#[cfg(test)]
mod proptests {
    use super::fixture::{drive, keep, stream};
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Whatever is deleted from a conformant stream, the books balance:
        /// every packet that arrived is placed exactly once, every packet
        /// that vanished between the first and last arrival is charged to
        /// exactly one frame, and no frame is ever called complete while
        /// something is missing from it.
        #[test]
        fn loss_accounting_conserves_every_packet(
            frames in 2u32..6,
            packets_per_frame in 2u32..8,
            drop_bits in prop::collection::vec(any::<bool>(), 4..48),
        ) {
            let clean = stream(frames, packets_per_frame, 0);
            let kept = keep(&clean, &drop_bits);
            prop_assume!(kept.len() >= 2);

            let outcome = drive(&kept);
            let all = outcome.all_frames();
            let placed: u32 = all.iter().map(|r| r.packets).sum();
            let missing: u32 = all.iter().map(|r| r.missing_packets).sum();

            prop_assert_eq!(placed, kept.len() as u32, "every kept packet is placed once");
            prop_assert_eq!(outcome.discarded, 0, "in-order delivery discards nothing");
            // Only loss *between* the first and last packet we saw is
            // knowable; nothing proves what was lost outside that span.
            let span = kept[kept.len() - 1].ext_seq - kept[0].ext_seq + 1;
            prop_assert_eq!(missing, span - kept.len() as u32, "loss charged exactly once");
            for r in &all {
                if r.is_complete() {
                    prop_assert_eq!(r.missing_packets, 0);
                    prop_assert!(r.marker_seen);
                }
            }
        }

        /// The invariant this module exists to protect (M4-09): a frame
        /// reported `Complete` had every packet between its first and its
        /// marker observed. Checked directly against the clean stream's
        /// ground truth — not `missing_packets == 0`, the symptom a
        /// boundary-straddling gap charged to the previous frame can zero
        /// out without proving the new frame's head arrived.
        ///
        /// Sequence numbers before the very first packet this run ever
        /// observed are excluded: nothing proves what preceded a mid-stream
        /// join either (ratified policy 6), and that is a different, already
        /// -handled policy, not this fix's concern.
        #[test]
        fn complete_frames_have_every_packet_between_first_and_marker(
            frames in 2u32..8,
            packets_per_frame in 2u32..8,
            drop_bits in prop::collection::vec(any::<bool>(), 4..48),
        ) {
            let clean = stream(frames, packets_per_frame, 0);
            let kept = keep(&clean, &drop_bits);
            prop_assume!(kept.len() >= 2);

            let first_observed = kept[0].ext_seq;
            let kept_seqs: BTreeSet<u32> = kept.iter().map(|m| m.ext_seq).collect();
            let outcome = drive(&kept);

            for r in outcome.all_frames() {
                if !r.is_complete() {
                    continue;
                }
                let true_range = clean
                    .iter()
                    .filter(|m| m.rtp_timestamp == r.rtp_timestamp && m.ext_seq >= first_observed)
                    .map(|m| m.ext_seq);
                for seq in true_range {
                    prop_assert!(
                        kept_seqs.contains(&seq),
                        "frame at rtp {} reported complete but seq {} was never observed",
                        r.rtp_timestamp,
                        seq
                    );
                }
            }
        }

        /// Reordering inside a window is not loss: rotating each frame's
        /// packets (so the marker arrives early) must still produce complete
        /// frames with every packet placed. Frame 0 is left in order — at
        /// stream start there is no evidence of what came before the first
        /// packet, so a frame that begins with its own marker legitimately
        /// looks finished.
        #[test]
        fn reordering_within_a_window_never_looks_like_loss(
            frames in 2u32..6,
            packets_per_frame in 2u32..8,
            rotation in 1usize..6,
        ) {
            let clean = stream(frames, packets_per_frame, 0);
            let per = packets_per_frame as usize;
            let mut reordered = Vec::with_capacity(clean.len());
            for (frame_index, chunk) in clean.chunks(per).enumerate() {
                if frame_index == 0 {
                    reordered.extend_from_slice(chunk);
                    continue;
                }
                let k = rotation % chunk.len();
                reordered.extend_from_slice(&chunk[chunk.len() - k..]);
                reordered.extend_from_slice(&chunk[..chunk.len() - k]);
            }

            let outcome = drive(&reordered);
            prop_assert_eq!(outcome.reports.len(), frames as usize);
            prop_assert_eq!(outcome.discarded, 0);
            prop_assert!(outcome.flushed.is_none());
            for (i, r) in outcome.reports.iter().enumerate() {
                prop_assert!(r.is_complete(), "frame {} damaged by reordering: {:?}", i, r);
                prop_assert_eq!(r.packets, packets_per_frame);
                prop_assert_eq!(r.index, i as u64);
            }
        }

        /// Frames come out once each, in order, whatever the input does —
        /// the invariant a consumer's frame counter depends on.
        #[test]
        fn frames_are_reported_once_each_in_order(
            frames in 2u32..8,
            packets_per_frame in 1u32..5,
            drop_bits in prop::collection::vec(any::<bool>(), 3..24),
        ) {
            let clean = stream(frames, packets_per_frame, 12_345);
            let kept = keep(&clean, &drop_bits);
            prop_assume!(!kept.is_empty());

            let all = drive(&kept).all_frames();
            let timestamps: Vec<u32> = all.iter().map(|r| r.rtp_timestamp).collect();
            let unique: BTreeSet<u32> = timestamps.iter().copied().collect();
            prop_assert_eq!(unique.len(), timestamps.len(), "a frame was reported twice");
            let mut sorted = timestamps.clone();
            sorted.sort_unstable();
            prop_assert_eq!(sorted, timestamps, "frames came out of order");
            for (i, r) in all.iter().enumerate() {
                prop_assert_eq!(r.index, i as u64);
                prop_assert!(r.packets >= 1, "an empty frame was reported");
            }
        }
    }
}
