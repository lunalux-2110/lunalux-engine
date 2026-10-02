//! The session → consumer frame handoff: bounded, newest-wins, blocking on
//! the consumer's side only.
//!
//! frame-model.md leaves "callback vs channel" open and leans channel; this
//! is the channel, and the M2-02 SESSION-NOTES propose it as the resolution.
//! The rules it implements are the ones the goal doc fixes: **a slow consumer
//! causes counted frame drops, never an RX stall**. When the queue is full
//! the *oldest* frame is evicted so the newest is always available — a
//! display that falls behind should show the current picture, not crawl
//! through a backlog.
//!
//! # Why a mutex is allowed here
//!
//! conventions.md forbids locks on the hot path: net RX/TX, packetize,
//! reassembly — the per-packet code. This queue is not that. It is touched
//! once per *frame* (60 times a second, not 270 000), never by the RX
//! thread, and the critical section is a `VecDeque` push plus a `notify`.
//! What that buys is a consumer that can *block* until the next frame
//! arrives, which is what a display thread actually wants and what no
//! lock-free ring gives us for free. The queue's capacity is allocated once,
//! in [`channel`], so sending a frame allocates nothing.
//!
//! # Why it is generic (M5-01a)
//!
//! The delivery contract frame-model.md ratified is about *newest-wins
//! bounded handoff*, not about pixels, and an audio session wants every
//! word of it — bounded, never stalling the session thread, evicting the
//! oldest, waking a consumer that chose to block. So the queue is generic
//! over what it carries and `FrameSender`/`FrameReceiver` keep their names
//! by defaulting the parameter to [`VideoFrame`]; the audio session uses
//! `FrameSender<AudioFrame>`. One implementation, one set of eviction
//! semantics, no second queue to keep in step with this one.
//!
//! # How long a frame waited (LAT-02)
//!
//! Every frame is stamped with the monotonic clock as it is queued, and
//! [`FrameReceiver::recv_timeout_waited`] hands back how long the frame it
//! takes sat here and how many were queued behind it — read under the one
//! lock, so the two agree with each other and with the frame. A sender's
//! queue sits between a host's clock and the media clock; a backlog there
//! does not drain on its own, and this is where it shows. One clock read a
//! frame; the receive side's consumers never ask.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::error::StreamError;
use crate::frame::VideoFrame;

/// What happened to a frame handed to [`FrameSender::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Queued for the consumer.
    Queued,
    /// Queued, and the oldest queued frame was evicted to make room: the
    /// consumer is not keeping up.
    EvictedOldest,
    /// Nobody is listening any more (the [`FrameReceiver`] was dropped), so
    /// the frame was discarded.
    NoConsumer,
}

impl Delivery {
    /// Whether a frame was lost to make this delivery happen.
    pub fn dropped_a_frame(self) -> bool {
        matches!(self, Delivery::EvictedOldest | Delivery::NoConsumer)
    }
}

/// A frame waiting, and when it was queued.
struct Queued<T> {
    frame: T,
    at: Instant,
}

/// A frame taken by [`FrameReceiver::recv_timeout_waited`], with what the
/// queue knew about it.
#[derive(Debug)]
pub struct Taken<T> {
    pub frame: T,
    /// How long it was queued.
    pub waited: Duration,
    /// Frames still queued behind it.
    pub behind: usize,
}

struct Shared<T> {
    /// Frames waiting, oldest first. Capacity is reserved up front and never
    /// exceeded, so this never reallocates.
    queue: Mutex<VecDeque<Queued<T>>>,
    /// Signalled when a frame is queued or an endpoint disconnects.
    ready: Condvar,
    capacity: usize,
    sender_alive: AtomicBool,
    receiver_alive: AtomicBool,
}

impl<T> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameQueue")
            .field("capacity", &self.capacity)
            .field("queued", &self.lock().len())
            .field("sender_alive", &self.sender_alive.load(Ordering::Relaxed))
            .field(
                "receiver_alive",
                &self.receiver_alive.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl<T> Shared<T> {
    /// Take the lock, ignoring poisoning: a consumer thread that panicked
    /// while holding a frame must not take the session down with it. The
    /// data behind the lock is a queue of frames — there is no invariant a
    /// panic can have left half-applied.
    fn lock(&self) -> MutexGuard<'_, VecDeque<Queued<T>>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Create a frame channel holding at most `capacity` frames.
pub fn channel<T>(capacity: usize) -> Result<(FrameSender<T>, FrameReceiver<T>), StreamError> {
    if capacity == 0 {
        return Err(StreamError::InvalidFrameQueue {
            reason: "a frame queue must hold at least one frame",
        });
    }
    let shared = Arc::new(Shared {
        queue: Mutex::new(VecDeque::with_capacity(capacity)),
        ready: Condvar::new(),
        capacity,
        sender_alive: AtomicBool::new(true),
        receiver_alive: AtomicBool::new(true),
    });
    Ok((
        FrameSender {
            shared: Arc::clone(&shared),
        },
        FrameReceiver { shared },
    ))
}

/// The session's end of the frame channel.
///
/// `T` defaults to [`VideoFrame`], so `FrameSender` on its own still means
/// exactly what it meant before M5-01a made the queue generic.
#[derive(Debug)]
pub struct FrameSender<T = VideoFrame> {
    shared: Arc<Shared<T>>,
}

impl<T> FrameSender<T> {
    /// Hand a frame to the consumer. Never blocks, never fails: if there is
    /// no room the oldest frame is evicted, and if there is no consumer the
    /// frame is dropped. Both are reported so the caller can count them.
    pub fn send(&self, frame: T) -> Delivery {
        if !self.shared.receiver_alive.load(Ordering::Acquire) {
            return Delivery::NoConsumer;
        }
        let mut queue = self.shared.lock();
        let evicted = if queue.len() >= self.shared.capacity {
            // Dropping the evicted frame here returns its buffer to the
            // frame pool, which is what lets the session keep going.
            queue.pop_front().is_some()
        } else {
            false
        };
        queue.push_back(Queued {
            frame,
            at: Instant::now(),
        });
        drop(queue);
        self.shared.ready.notify_one();
        if evicted {
            Delivery::EvictedOldest
        } else {
            Delivery::Queued
        }
    }

    /// Whether a consumer is still listening.
    pub fn has_consumer(&self) -> bool {
        self.shared.receiver_alive.load(Ordering::Acquire)
    }

    /// Frames waiting to be taken. A snapshot; the consumer is draining
    /// it.
    ///
    /// The receive path never needs this — a session that cannot deliver
    /// counts the eviction and carries on. A *sender's* producer does:
    /// it is the one number that says whether submitting another frame
    /// will cost an older one.
    pub fn queued(&self) -> usize {
        self.shared.lock().len()
    }
}

impl<T> Drop for FrameSender<T> {
    fn drop(&mut self) {
        self.shared.sender_alive.store(false, Ordering::Release);
        // Wake a consumer blocked in `recv` so it sees the disconnect.
        let _guard = self.shared.lock();
        self.shared.ready.notify_all();
    }
}

/// The consumer's end of the frame channel.
///
/// Dropping it tells the session nobody is listening; the session keeps
/// running (and keeps counting) rather than dying, because a session's
/// lifetime belongs to whoever started it.
#[derive(Debug)]
pub struct FrameReceiver<T = VideoFrame> {
    shared: Arc<Shared<T>>,
}

impl<T> FrameReceiver<T> {
    /// Take the oldest queued frame, or `None` if none is waiting. Never
    /// blocks.
    pub fn try_recv(&self) -> Option<T> {
        self.shared.lock().pop_front().map(|queued| queued.frame)
    }

    /// Take the newest queued frame, discarding any older ones — what a
    /// display wants after a stall, when the backlog is stale by definition.
    /// Returns the frame and how many older frames it dropped.
    pub fn try_recv_latest(&self) -> Option<(T, usize)> {
        let mut queue = self.shared.lock();
        let newest = queue.pop_back()?;
        let discarded = queue.len();
        queue.clear();
        Some((newest.frame, discarded))
    }

    /// Wait up to `timeout` for a frame. `None` means the timeout expired or
    /// the session ended.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        self.recv_timeout_waited(timeout).map(|taken| taken.frame)
    }

    /// [`Self::recv_timeout`], and how long the frame was queued and how
    /// many are queued behind it (LAT-02; see the module docs).
    pub fn recv_timeout_waited(&self, timeout: Duration) -> Option<Taken<T>> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.shared.lock();
        loop {
            if let Some(queued) = queue.pop_front() {
                return Some(Taken {
                    frame: queued.frame,
                    waited: queued.at.elapsed(),
                    behind: queue.len(),
                });
            }
            if !self.shared.sender_alive.load(Ordering::Acquire) {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, result) = self
                .shared
                .ready
                .wait_timeout(queue, remaining)
                .unwrap_or_else(|e| e.into_inner());
            queue = guard;
            if result.timed_out() && queue.is_empty() {
                return None;
            }
        }
    }

    /// [`Self::recv_timeout_waited`], taking the **newest** frame queued
    /// and discarding the older ones, with how many it discarded (LAT-03:
    /// a sender's live take). The same one lock either way.
    pub(crate) fn recv_latest_timeout_waited(
        &self,
        timeout: Duration,
    ) -> Option<(Taken<T>, usize)> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.shared.lock();
        loop {
            if let Some(queued) = queue.pop_back() {
                let superseded = queue.len();
                // Dropped here, under the lock: each returns its buffer to
                // the frame pool, which allocates nothing.
                queue.clear();
                return Some((
                    Taken {
                        frame: queued.frame,
                        waited: queued.at.elapsed(),
                        behind: 0,
                    },
                    superseded,
                ));
            }
            if !self.shared.sender_alive.load(Ordering::Acquire) {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, result) = self
                .shared
                .ready
                .wait_timeout(queue, remaining)
                .unwrap_or_else(|e| e.into_inner());
            queue = guard;
            if result.timed_out() && queue.is_empty() {
                return None;
            }
        }
    }

    /// Block until a frame arrives, or the session ends (`None`).
    pub fn recv(&self) -> Option<T> {
        let mut queue = self.shared.lock();
        loop {
            if let Some(queued) = queue.pop_front() {
                return Some(queued.frame);
            }
            if !self.shared.sender_alive.load(Ordering::Acquire) {
                return None;
            }
            queue = self
                .shared
                .ready
                .wait(queue)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Frames waiting right now. A snapshot.
    pub fn queued(&self) -> usize {
        self.shared.lock().len()
    }

    /// Frames this queue holds before it starts evicting.
    pub fn capacity(&self) -> usize {
        self.shared.capacity
    }

    /// Whether the session feeding this queue is still alive.
    pub fn is_connected(&self) -> bool {
        self.shared.sender_alive.load(Ordering::Acquire)
    }
}

impl<T> Drop for FrameReceiver<T> {
    fn drop(&mut self) {
        self.shared.receiver_alive.store(false, Ordering::Release);
        // Release the frames still queued (returning their buffers to the
        // pool) rather than holding them until the session goes away.
        self.shared.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameIntegrity, FramePool, VideoFrame};
    use lunalux_timebase::MediaTime;
    use st2110_core::format::{Colorimetry, VideoFormat};

    fn pool() -> FramePool {
        // 4x2 pixels: 20 bytes a frame, so these tests allocate nothing
        // worth noticing.
        FramePool::for_geometry(&VideoFormat::ycbcr422_10(Colorimetry::Bt709), 4, 2, 8).unwrap()
    }

    fn frame(pool: &FramePool, index: u64) -> VideoFrame {
        VideoFrame {
            format: VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            width: 4,
            height: 2,
            data: pool.acquire().expect("pool has room"),
            rtp_time: index as u32 * 1500,
            arrival: MediaTime(index as i64),
            integrity: FrameIntegrity::Complete,
            index,
        }
    }

    /// LAT-02: a frame taken says how long it was queued and how many are
    /// queued behind it, both as the queue knew them when it was taken.
    #[test]
    fn a_taken_frame_says_how_long_it_waited_and_what_is_behind_it() {
        let pool = pool();
        let (tx, rx) = channel(4).unwrap();
        tx.send(frame(&pool, 0));
        std::thread::sleep(Duration::from_millis(5));
        tx.send(frame(&pool, 1));
        tx.send(frame(&pool, 2));
        let first = rx.recv_timeout_waited(Duration::ZERO).unwrap();
        assert_eq!(first.frame.index, 0);
        assert_eq!(first.behind, 2);
        assert!(
            first.waited >= Duration::from_millis(5),
            "{:?}",
            first.waited
        );
        let second = rx.recv_timeout_waited(Duration::ZERO).unwrap();
        assert_eq!((second.frame.index, second.behind), (1, 1));
        assert!(second.waited < first.waited);
    }

    /// A live take takes the newest frame, says how many older ones it
    /// passed over, and returns their buffers to the pool.
    #[test]
    fn a_live_take_takes_the_newest_and_counts_the_rest() {
        let pool = pool();
        let free = pool.available();
        let (tx, rx) = channel(4).unwrap();
        for index in 0..3 {
            tx.send(frame(&pool, index));
        }
        let (taken, superseded) = rx.recv_latest_timeout_waited(Duration::ZERO).unwrap();
        assert_eq!((taken.frame.index, taken.behind, superseded), (2, 0, 2));
        assert_eq!(rx.queued(), 0);
        drop(taken);
        assert_eq!(pool.available(), free, "every buffer went back");
        assert!(rx
            .recv_latest_timeout_waited(Duration::from_millis(1))
            .is_none());
    }

    #[test]
    fn zero_capacity_is_rejected() {
        assert!(channel::<VideoFrame>(0).is_err());
    }

    #[test]
    fn frames_arrive_in_order() {
        let pool = pool();
        let (tx, rx) = channel(4).unwrap();
        for i in 0..3 {
            assert_eq!(tx.send(frame(&pool, i)), Delivery::Queued);
        }
        assert_eq!(rx.queued(), 3);
        for i in 0..3 {
            assert_eq!(rx.try_recv().unwrap().index, i);
        }
        assert!(rx.try_recv().is_none());
    }

    #[test]
    fn a_full_queue_evicts_the_oldest_and_recycles_its_buffer() {
        let pool = pool();
        let (tx, rx) = channel(2).unwrap();
        tx.send(frame(&pool, 0));
        tx.send(frame(&pool, 1));
        assert_eq!(pool.in_use(), 2);

        assert_eq!(tx.send(frame(&pool, 2)), Delivery::EvictedOldest);
        assert_eq!(pool.in_use(), 2, "the evicted frame's buffer went back");
        assert_eq!(rx.queued(), 2);
        assert_eq!(rx.try_recv().unwrap().index, 1, "frame 0 was the eviction");
        assert_eq!(rx.try_recv().unwrap().index, 2);
    }

    #[test]
    fn try_recv_latest_skips_the_backlog() {
        let pool = pool();
        let (tx, rx) = channel(4).unwrap();
        for i in 0..3 {
            tx.send(frame(&pool, i));
        }
        let (newest, discarded) = rx.try_recv_latest().unwrap();
        assert_eq!(newest.index, 2);
        assert_eq!(discarded, 2);
        assert_eq!(rx.queued(), 0);
        drop(newest);
        assert_eq!(pool.in_use(), 0, "the skipped frames were recycled too");
    }

    #[test]
    fn a_dropped_consumer_is_reported_not_fatal() {
        let pool = pool();
        let (tx, rx) = channel(2).unwrap();
        tx.send(frame(&pool, 0));
        drop(rx);
        assert!(!tx.has_consumer());
        assert_eq!(tx.send(frame(&pool, 1)), Delivery::NoConsumer);
        assert_eq!(pool.in_use(), 0, "queued frames released with the consumer");
    }

    #[test]
    fn recv_blocks_until_a_frame_arrives() {
        let pool = pool();
        let (tx, rx) = channel(2).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            tx.send(frame(&pool, 42));
            tx // keep the sender alive until the receiver has its frame
        });
        let frame = rx.recv().expect("a frame arrives");
        assert_eq!(frame.index, 42);
        drop(sender.join().unwrap());
    }

    #[test]
    fn recv_returns_none_when_the_session_ends() {
        let (tx, rx) = channel::<VideoFrame>(2).unwrap();
        let joiner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(tx);
        });
        assert!(rx.recv().is_none(), "a dead session unblocks the consumer");
        assert!(!rx.is_connected());
        joiner.join().unwrap();
    }

    #[test]
    fn recv_timeout_expires_without_a_frame() {
        let (tx, rx) = channel::<VideoFrame>(2).unwrap();
        let start = Instant::now();
        assert!(rx.recv_timeout(Duration::from_millis(15)).is_none());
        assert!(start.elapsed() >= Duration::from_millis(10));
        drop(tx);
    }
}
