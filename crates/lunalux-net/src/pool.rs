//! The packet buffer pool: fixed capacity, allocated once, never again.
//!
//! packet-model.md rule 1 — "RX drops (counted!) rather than allocates
//! unboundedly" — needs a pool whose failure mode is `None`, not a
//! `malloc`. This is that pool.
//!
//! # Design (proposed for ratification, see the M2-01 SESSION-NOTES)
//!
//! - `capacity` buffers of `buffer_bytes` each are boxed at construction.
//!   Nothing in this module allocates after `new` returns.
//! - Free buffers live on a **Treiber stack of indices**: an array of
//!   `AtomicU32` "next" links plus one `AtomicU64` head that packs a 32-bit
//!   index with a 32-bit ABA tag. Acquire and release are a CAS loop each —
//!   lock-free, so the hot path never blocks and never inherits a priority
//!   inversion from the consumer thread.
//! - [`PoolBuf`] owns its index; dropping it pushes the index back. Because
//!   an index is on the stack or in exactly one `PoolBuf`, never both, each
//!   buffer has exactly one writer at a time — that is what makes the
//!   `UnsafeCell` access below sound.
//! - LIFO, not FIFO: the most recently freed buffer is the one most likely
//!   still in cache.
//!
//! The alternative considered was recycling `bytes::BytesMut`; rejected
//! because its capacity is advisory (a `split_off` can silently allocate)
//! and because it drags in a dependency to get less control.

use std::cell::UnsafeCell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::error::NetError;

/// End-of-list marker for the free stack. Also caps pool capacity.
const SENTINEL: u32 = u32::MAX;

/// The page size a GPU can wrap host memory at: 16 KiB on Apple Silicon,
/// and a multiple of the 4 KiB pages elsewhere (MV-19).
pub(crate) const PAGE_BYTES: usize = 16 * 1024;

/// Buffers at least this large — frames, not datagrams — start on a page
/// boundary and are followed by the rest of their last page (MV-19): a
/// frame's bytes can then be handed to the GPU where they are
/// (`newBufferWithBytesNoCopy` wants whole pages) instead of copied. Two
/// extra pages each, which is nothing beside a frame and would be most of
/// a datagram's buffer.
const PAGE_ALIGNED_FROM: usize = 64 * 1024;

struct PoolInner {
    /// The buffers themselves. Exactly one [`PoolBuf`] may reference any
    /// given element at a time; see the module docs.
    buffers: Box<[UnsafeCell<Box<[u8]>>]>,
    /// Where each buffer's bytes start inside its allocation: 0, or the
    /// first page boundary for a page-aligned pool.
    offsets: Box<[usize]>,
    /// Whether `buffers` start on pages and span whole ones.
    page_aligned: bool,
    /// Free-stack links: `next[i]` is the index below `i`, or [`SENTINEL`].
    next: Box<[AtomicU32]>,
    /// `tag << 32 | index`. The tag defeats ABA on the CAS.
    head: AtomicU64,
    /// Buffers currently checked out. Accounting only — the free stack is
    /// the authority — but it is what tests assert "no leak" against.
    in_use: AtomicUsize,
    buffer_bytes: usize,
}

// SAFETY: `PoolInner`'s only non-`Sync` field is the `UnsafeCell` buffer
// array, and access to element `i` requires holding index `i`, which the
// free stack hands to exactly one thread at a time (and takes back only on
// `PoolBuf::drop`). The CAS orderings publish a buffer's contents to
// whoever acquires it next.
unsafe impl Send for PoolInner {}
unsafe impl Sync for PoolInner {}

impl PoolInner {
    /// Pop a free index, or `None` if the pool is exhausted.
    fn acquire_index(&self) -> Option<u32> {
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            let index = head as u32;
            if index == SENTINEL {
                return None;
            }
            let next = self.next[index as usize].load(Ordering::Relaxed);
            let new = Self::tagged(head, next);
            match self
                .head
                .compare_exchange_weak(head, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.in_use.fetch_add(1, Ordering::Relaxed);
                    return Some(index);
                }
                Err(observed) => head = observed,
            }
        }
    }

    /// Push an index back. Called from [`PoolBuf::drop`], on whatever
    /// thread finished with the packet.
    fn release_index(&self, index: u32) {
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            self.next[index as usize].store(head as u32, Ordering::Relaxed);
            let new = Self::tagged(head, index);
            match self
                .head
                .compare_exchange_weak(head, new, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => {
                    self.in_use.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
                Err(observed) => head = observed,
            }
        }
    }

    /// Build the next head word: bump the tag, point at `index`.
    fn tagged(head: u64, index: u32) -> u64 {
        let tag = (head >> 32).wrapping_add(1) & 0xffff_ffff;
        (tag << 32) | index as u64
    }
}

/// A fixed-capacity pool of reusable packet buffers.
///
/// Cheap to clone (one `Arc`); every clone is the same pool. Handing a
/// clone to the RX thread and keeping one for counters is the intended use.
#[derive(Clone)]
pub struct BufferPool {
    inner: Arc<PoolInner>,
}

impl BufferPool {
    /// Allocate `capacity` buffers of `buffer_bytes` each, up front.
    ///
    /// Size `capacity` from the latency window you are willing to buffer
    /// (packet-model.md rule 1): at 1080p59.94 the RX rate is ~270k
    /// packets/s, so 8192 buffers is roughly 30 ms of packets in flight.
    pub fn new(capacity: usize, buffer_bytes: usize) -> Result<Self, NetError> {
        if capacity == 0 {
            return Err(NetError::InvalidPool {
                reason: "capacity must be at least 1",
            });
        }
        if capacity >= SENTINEL as usize {
            return Err(NetError::InvalidPool {
                reason: "capacity must be less than u32::MAX buffers",
            });
        }
        if buffer_bytes == 0 {
            return Err(NetError::InvalidPool {
                reason: "buffer_bytes must be at least 1",
            });
        }

        let page_aligned = buffer_bytes >= PAGE_ALIGNED_FROM;
        let allocation = if page_aligned {
            buffer_bytes + 2 * PAGE_BYTES
        } else {
            buffer_bytes
        };
        let buffers: Box<[UnsafeCell<Box<[u8]>>]> = (0..capacity)
            .map(|_| UnsafeCell::new(vec![0u8; allocation].into_boxed_slice()))
            .collect();
        // Up to a page of lead-in puts the start on a boundary, and a page
        // of tail covers the rest of the last page.
        let offsets: Box<[usize]> = buffers
            .iter()
            .map(|buf| {
                if page_aligned {
                    // SAFETY: nothing else can reach the buffers yet.
                    unsafe { &*buf.get() }.as_ptr().align_offset(PAGE_BYTES)
                } else {
                    0
                }
            })
            .collect();
        // Link every buffer into the free stack, 0 on top.
        let next: Box<[AtomicU32]> = (0..capacity)
            .map(|i| {
                AtomicU32::new(if i + 1 == capacity {
                    SENTINEL
                } else {
                    i as u32 + 1
                })
            })
            .collect();

        Ok(Self {
            inner: Arc::new(PoolInner {
                buffers,
                offsets,
                page_aligned,
                next,
                head: AtomicU64::new(0),
                in_use: AtomicUsize::new(0),
                buffer_bytes,
            }),
        })
    }

    /// Total buffers in the pool.
    pub fn capacity(&self) -> usize {
        self.inner.buffers.len()
    }

    /// Size of each buffer in bytes — the largest datagram receivable
    /// without truncation.
    pub fn buffer_bytes(&self) -> usize {
        self.inner.buffer_bytes
    }

    /// Buffers currently checked out.
    ///
    /// A snapshot, and while an RX thread is running it can read one high
    /// per socket: the thread takes a buffer, calls `recv`, and gives it
    /// straight back when the socket turns out to be drained. The number is
    /// exact once the RX thread has been joined.
    pub fn in_use(&self) -> usize {
        self.inner.in_use.load(Ordering::Relaxed)
    }

    /// Buffers currently available. A snapshot: another thread may take one
    /// before you act on it.
    pub fn available(&self) -> usize {
        self.capacity() - self.in_use()
    }

    /// Take a buffer, or `None` if all of them are checked out.
    ///
    /// Never allocates and never blocks. `None` is the pool-exhausted drop
    /// signal the RX thread counts.
    pub fn acquire(&self) -> Option<PoolBuf> {
        let index = self.inner.acquire_index()?;
        Some(PoolBuf {
            inner: Arc::clone(&self.inner),
            index,
            len: 0,
        })
    }
}

impl fmt::Debug for BufferPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferPool")
            .field("capacity", &self.capacity())
            .field("buffer_bytes", &self.buffer_bytes())
            .field("in_use", &self.in_use())
            .finish()
    }
}

/// An owned packet buffer from a [`BufferPool`]. Dropping it returns the
/// buffer to the pool — that is the whole ownership story of the RX path.
///
/// Derefs to the *valid* bytes (`[..len]`), not the whole allocation.
pub struct PoolBuf {
    inner: Arc<PoolInner>,
    index: u32,
    len: usize,
}

impl PoolBuf {
    /// The full size of the underlying buffer, valid bytes or not.
    pub fn capacity(&self) -> usize {
        self.inner.buffer_bytes
    }

    /// Shorten the valid region. Growing is not possible — only the code
    /// that filled the buffer knows how far it wrote.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }

    /// The whole buffer (`capacity()` bytes), for a writer to fill.
    ///
    /// The RX thread hands this to `recv`. It is also how any other filler
    /// of pooled buffers works — `lunalux-stream` reuses this pool for
    /// frame buffers, and its reassembly path writes scan-line fragments
    /// here — which is why this and [`PoolBuf::set_len`] are public rather
    /// than private to the receive path. Bytes outside the region a writer
    /// touches are whatever the buffer's previous user left behind (the
    /// pool recycles, it does not clear), so declare the valid length with
    /// [`PoolBuf::set_len`] and never read past it.
    pub fn fill_mut(&mut self) -> &mut [u8] {
        let (start, bytes) = (self.offset(), self.inner.buffer_bytes);
        // SAFETY: this `PoolBuf` holds `index`, and the free stack cannot
        // hand it out again until `drop` returns it, so no other reference
        // to this element exists. `&mut self` rules out aliasing here.
        let buf = unsafe { &mut *self.inner.buffers[self.index as usize].get() };
        &mut buf[start..start + bytes]
    }

    fn offset(&self) -> usize {
        self.inner.offsets[self.index as usize]
    }

    /// Where this buffer's bytes start, and how many whole pages hold them
    /// (MV-19) — for a pool of frame-sized buffers only; `None` for a
    /// pool of datagrams.
    ///
    /// The span starts on a 16 KiB page boundary and is a whole number
    /// of such pages, all inside this buffer's own allocation: what a GPU can
    /// map as a buffer of its own and read the frame from where it was
    /// written. The bytes past [`PoolBuf::capacity`] are slack, never
    /// written. The pointer is valid while this `PoolBuf` is held.
    pub fn page_span(&self) -> Option<(NonNull<u8>, usize)> {
        if !self.inner.page_aligned {
            return None;
        }
        // SAFETY: as `Deref`: shared access to the element this `PoolBuf`
        // holds.
        let buf = unsafe { &*self.inner.buffers[self.index as usize].get() };
        let start = NonNull::new(buf[self.offset()..].as_ptr().cast_mut())?;
        Some((start, self.inner.buffer_bytes.next_multiple_of(PAGE_BYTES)))
    }

    /// Declare how many bytes the writer wrote — the region [`Deref`] then
    /// exposes. Clamped to the capacity.
    ///
    /// Only the code that filled the buffer knows this, which is why it is
    /// separate from [`PoolBuf::fill_mut`] rather than inferred.
    pub fn set_len(&mut self, len: usize) {
        self.len = len.min(self.capacity());
    }
}

impl Deref for PoolBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: as `fill_mut`, but shared — `&self` rules out a
        // concurrent `&mut` through this same `PoolBuf`, and no other
        // `PoolBuf` can reference this index.
        let buf = unsafe { &*self.inner.buffers[self.index as usize].get() };
        let start = self.offset();
        &buf[start..start + self.len]
    }
}

impl DerefMut for PoolBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        let len = self.len;
        &mut self.fill_mut()[..len]
    }
}

impl Drop for PoolBuf {
    fn drop(&mut self) {
        self.inner.release_index(self.index);
    }
}

impl fmt::Debug for PoolBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolBuf")
            .field("index", &self.index)
            .field("len", &self.len)
            .field("capacity", &self.capacity())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_sized_pool_hands_out_whole_pages_and_a_datagram_pool_does_not() {
        let bytes = 1920 / 2 * 5 * 1080;
        let pool = BufferPool::new(3, bytes).unwrap();
        let mut held = Vec::new();
        for _ in 0..3 {
            let mut buf = pool.acquire().unwrap();
            buf.set_len(bytes);
            let (start, span) = buf.page_span().expect("a frame-sized buffer has a span");
            assert_eq!(start.as_ptr() as usize % PAGE_BYTES, 0, "starts on a page");
            assert_eq!(span % PAGE_BYTES, 0, "whole pages");
            assert!(span >= bytes && span < bytes + PAGE_BYTES);
            assert_eq!(
                start.as_ptr().cast_const(),
                buf.as_ptr(),
                "the span is the bytes"
            );
            assert_eq!(buf.fill_mut().len(), bytes, "capacity is unchanged");
            buf.fill_mut()[bytes - 1] = 7;
            assert_eq!(buf[bytes - 1], 7);
            held.push(buf);
        }
        let datagrams = BufferPool::new(4, 1500).unwrap();
        assert!(datagrams.acquire().unwrap().page_span().is_none());
    }

    #[test]
    fn rejects_degenerate_configs() {
        assert!(BufferPool::new(0, 1500).is_err());
        assert!(BufferPool::new(4, 0).is_err());
        assert!(BufferPool::new(4, 1500).is_ok());
    }

    #[test]
    fn acquire_and_drop_account_exactly() {
        let pool = BufferPool::new(3, 64).unwrap();
        assert_eq!(pool.available(), 3);

        let a = pool.acquire().unwrap();
        let b = pool.acquire().unwrap();
        assert_eq!(pool.in_use(), 2);
        assert_eq!(pool.available(), 1);

        drop(a);
        assert_eq!(pool.in_use(), 1);
        drop(b);
        assert_eq!(pool.in_use(), 0);
        assert_eq!(pool.available(), 3);
    }

    #[test]
    fn exhaustion_returns_none_not_an_allocation() {
        let pool = BufferPool::new(2, 64).unwrap();
        let held: Vec<PoolBuf> = (0..2).map(|_| pool.acquire().unwrap()).collect();
        assert!(pool.acquire().is_none());
        assert_eq!(pool.in_use(), 2);

        drop(held);
        assert_eq!(pool.in_use(), 0);
        assert!(pool.acquire().is_some());
    }

    #[test]
    fn buffers_are_writable_and_length_tracked() {
        let pool = BufferPool::new(1, 8).unwrap();
        let mut buf = pool.acquire().unwrap();
        assert_eq!(buf.capacity(), 8);
        assert_eq!(buf.len(), 0);

        buf.fill_mut()[..4].copy_from_slice(&[1, 2, 3, 4]);
        buf.set_len(4);
        assert_eq!(&buf[..], &[1, 2, 3, 4]);

        buf[0] = 9;
        assert_eq!(&buf[..], &[9, 2, 3, 4]);

        buf.truncate(2);
        assert_eq!(&buf[..], &[9, 2]);
        // truncate never grows the valid region back.
        buf.truncate(4);
        assert_eq!(buf.len(), 2);
    }

    #[test]
    fn set_len_clamps_to_capacity() {
        let pool = BufferPool::new(1, 4).unwrap();
        let mut buf = pool.acquire().unwrap();
        buf.set_len(999);
        assert_eq!(buf.len(), 4);
    }

    #[test]
    fn recycled_buffers_are_reused_not_reallocated() {
        let pool = BufferPool::new(1, 16).unwrap();
        let mut first = pool.acquire().unwrap();
        first.fill_mut()[0] = 0xab;
        let addr = first.fill_mut().as_ptr() as usize;
        drop(first);

        let mut second = pool.acquire().unwrap();
        assert_eq!(second.fill_mut().as_ptr() as usize, addr);
        assert_eq!(second.fill_mut()[0], 0xab, "buffer was not recycled");
    }

    /// The consumer thread is the one that drops packets, so release must
    /// work from a thread that never called `acquire`.
    #[test]
    fn buffers_return_from_another_thread() {
        let pool = BufferPool::new(8, 32).unwrap();
        let taken: Vec<PoolBuf> = (0..8).map(|_| pool.acquire().unwrap()).collect();
        assert_eq!(pool.available(), 0);

        std::thread::spawn(move || drop(taken)).join().unwrap();
        assert_eq!(pool.available(), 8);
    }

    /// Hammer the CAS loops from several threads at once: whatever the
    /// interleaving, no index may be handed out twice and none may be lost.
    #[test]
    fn concurrent_churn_never_loses_or_duplicates_a_buffer() {
        use std::sync::atomic::AtomicBool;

        const CAPACITY: usize = 16;
        let pool = BufferPool::new(CAPACITY, 8).unwrap();
        // One flag per buffer index, set while that index is checked out.
        let owned: Arc<Vec<AtomicBool>> =
            Arc::new((0..CAPACITY).map(|_| AtomicBool::new(false)).collect());

        let threads: Vec<_> = (0..4)
            .map(|_| {
                let pool = pool.clone();
                let owned = Arc::clone(&owned);
                std::thread::spawn(move || {
                    for _ in 0..5_000 {
                        if let Some(mut buf) = pool.acquire() {
                            let i = buf.index as usize;
                            assert!(
                                !owned[i].swap(true, Ordering::SeqCst),
                                "index {i} handed out twice"
                            );
                            buf.fill_mut()[0] = i as u8;
                            owned[i].store(false, Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        assert_eq!(pool.in_use(), 0);
        // Every buffer is still reachable: draining must yield all of them.
        let drained: Vec<PoolBuf> = std::iter::from_fn(|| pool.acquire()).collect();
        assert_eq!(drained.len(), CAPACITY);
    }
}
