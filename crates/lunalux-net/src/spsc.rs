//! A bounded single-producer/single-consumer ring, for the RX thread →
//! consumer handoff.
//!
//! packet-model.md rule 2: "Queues between threads are bounded SPSC/MPSC;
//! overflow = counted drop, never a block of the RX thread." That rules out
//! `std::sync::mpsc` (unbounded, allocates per send) and
//! `SyncSender::send` (blocks). This is ~80 lines of the standard
//! two-cursor ring instead of a dependency.
//!
//! Capacity is rounded up to a power of two so the index wrap is a mask.
//! Cursors are `usize` and only ever incremented — they wrap at
//! `usize::MAX`, which at 270k packets/s is ~2 million years away.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// Keeps the producer's and consumer's cursors off each other's cache line.
#[repr(align(64))]
struct CachePadded<T>(T);

struct Ring<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    mask: usize,
    /// Next index to pop; written by the consumer only.
    head: CachePadded<AtomicUsize>,
    /// Next index to push; written by the producer only.
    tail: CachePadded<AtomicUsize>,
    consumer_alive: AtomicBool,
    producer_alive: AtomicBool,
}

// SAFETY: a slot is written only by the producer (before publishing `tail`)
// and read only by the consumer (after observing that `tail`), so no slot is
// ever touched by both at once. The `Release`/`Acquire` pair on the cursors
// is what carries the slot's contents between the threads.
unsafe impl<T: Send> Send for Ring<T> {}
unsafe impl<T: Send> Sync for Ring<T> {}

impl<T> Ring<T> {
    fn capacity(&self) -> usize {
        self.slots.len()
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        // Both endpoints are gone, so this is single-threaded: drop
        // whatever the consumer never took (returning pooled buffers).
        let head = *self.head.0.get_mut();
        let tail = *self.tail.0.get_mut();
        for i in 0..tail.wrapping_sub(head) {
            let slot = head.wrapping_add(i) & self.mask;
            // SAFETY: indices in `head..tail` are exactly the initialized
            // slots, and each is dropped once because the loop is unique.
            unsafe { (*self.slots[slot].get()).assume_init_drop() };
        }
    }
}

/// The RX thread's end of the queue.
pub(crate) struct Producer<T> {
    ring: Arc<Ring<T>>,
}

/// The consumer's end of the queue.
pub(crate) struct Consumer<T> {
    ring: Arc<Ring<T>>,
}

impl<T> std::fmt::Debug for Producer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.ring.capacity())
            .finish()
    }
}

impl<T> std::fmt::Debug for Consumer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consumer")
            .field("capacity", &self.ring.capacity())
            .field("queued", &self.len())
            .finish()
    }
}

/// Build a queue holding at least `capacity` items (rounded up to a power
/// of two). `capacity` must be non-zero.
pub(crate) fn channel<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    let capacity = capacity.next_power_of_two();
    let ring = Arc::new(Ring {
        slots: (0..capacity)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect(),
        mask: capacity - 1,
        head: CachePadded(AtomicUsize::new(0)),
        tail: CachePadded(AtomicUsize::new(0)),
        consumer_alive: AtomicBool::new(true),
        producer_alive: AtomicBool::new(true),
    });
    (
        Producer {
            ring: Arc::clone(&ring),
        },
        Consumer { ring },
    )
}

impl<T> Producer<T> {
    /// Push an item, or hand it back if the ring is full. Never blocks.
    pub(crate) fn try_push(&self, value: T) -> Result<(), T> {
        let tail = self.ring.tail.0.load(Ordering::Relaxed);
        let head = self.ring.head.0.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.ring.capacity() {
            return Err(value);
        }
        // SAFETY: the slot is free (the consumer has passed it) and this is
        // the only producer, so nothing else writes here.
        unsafe { (*self.ring.slots[tail & self.ring.mask].get()).write(value) };
        self.ring
            .tail
            .0
            .store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Items currently queued. A snapshot; the consumer may take more.
    ///
    /// The producer's view of the same number [`Consumer::len`] reports,
    /// for a producer that has to decide whether to offer more work (the
    /// TX path's `queued()`).
    pub(crate) fn len(&self) -> usize {
        let tail = self.ring.tail.0.load(Ordering::Relaxed);
        let head = self.ring.head.0.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// How many items the ring holds — the rounded-up capacity.
    pub(crate) fn capacity(&self) -> usize {
        self.ring.capacity()
    }

    /// Whether the consumer has been dropped — the RX thread's cue to stop.
    pub(crate) fn is_disconnected(&self) -> bool {
        !self.ring.consumer_alive.load(Ordering::Acquire)
    }
}

impl<T> Drop for Producer<T> {
    fn drop(&mut self) {
        self.ring.producer_alive.store(false, Ordering::Release);
    }
}

impl<T> Consumer<T> {
    /// Pop the oldest item, or `None` if the ring is empty.
    pub(crate) fn try_pop(&self) -> Option<T> {
        let head = self.ring.head.0.load(Ordering::Relaxed);
        let tail = self.ring.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: `head < tail` means this slot was written and published
        // by the producer and has not been read yet; this is the only
        // consumer, so it is read exactly once.
        let value = unsafe { (*self.ring.slots[head & self.ring.mask].get()).assume_init_read() };
        self.ring
            .head
            .0
            .store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Items currently queued. A snapshot; the producer may add more.
    pub(crate) fn len(&self) -> usize {
        let tail = self.ring.tail.0.load(Ordering::Acquire);
        let head = self.ring.head.0.load(Ordering::Relaxed);
        tail.wrapping_sub(head)
    }

    /// Whether the producer has been dropped (RX thread finished).
    pub(crate) fn is_disconnected(&self) -> bool {
        !self.ring.producer_alive.load(Ordering::Acquire)
    }
}

impl<T> Drop for Consumer<T> {
    fn drop(&mut self) {
        self.ring.consumer_alive.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as Counter;

    #[test]
    fn capacity_rounds_up_to_a_power_of_two() {
        let (tx, rx) = channel::<u8>(3);
        for i in 0..4u8 {
            tx.try_push(i).unwrap();
        }
        assert_eq!(tx.try_push(9), Err(9), "should be full at 4");
        assert_eq!(rx.len(), 4);
    }

    #[test]
    fn preserves_order_and_reports_full() {
        let (tx, rx) = channel::<u32>(4);
        assert_eq!(rx.try_pop(), None);
        for i in 0..4 {
            tx.try_push(i).unwrap();
        }
        assert_eq!(tx.try_push(99), Err(99));
        for i in 0..4 {
            assert_eq!(rx.try_pop(), Some(i));
        }
        assert_eq!(rx.try_pop(), None);
        // Space freed by popping is reusable — the ring really wraps.
        for i in 100..104 {
            tx.try_push(i).unwrap();
        }
        assert_eq!(rx.try_pop(), Some(100));
    }

    #[test]
    fn endpoints_see_each_others_disconnect() {
        let (tx, rx) = channel::<u8>(2);
        assert!(!tx.is_disconnected());
        assert!(!rx.is_disconnected());
        drop(rx);
        assert!(tx.is_disconnected());

        let (tx, rx) = channel::<u8>(2);
        drop(tx);
        assert!(rx.is_disconnected());
    }

    /// Unpopped items must still be dropped — they hold pool buffers.
    #[test]
    fn dropping_the_ring_drops_queued_items() {
        #[derive(Debug)]
        struct Tracked(Arc<Counter>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(Counter::new(0));
        let (tx, rx) = channel::<Tracked>(4);
        for _ in 0..3 {
            tx.try_push(Tracked(Arc::clone(&dropped))).unwrap();
        }
        rx.try_pop();
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "popped item dropped");

        drop(tx);
        drop(rx);
        assert_eq!(dropped.load(Ordering::SeqCst), 3, "queued items dropped");
    }

    #[test]
    fn survives_a_real_producer_and_consumer() {
        const N: u32 = 100_000;
        let (tx, rx) = channel::<u32>(64);
        let producer = std::thread::spawn(move || {
            let mut sent = 0;
            while sent < N {
                if tx.try_push(sent).is_ok() {
                    sent += 1;
                }
            }
        });

        let mut expected = 0;
        while expected < N {
            if let Some(got) = rx.try_pop() {
                assert_eq!(got, expected, "items arrived out of order");
                expected += 1;
            }
        }
        producer.join().unwrap();
        assert_eq!(rx.try_pop(), None);
    }
}
