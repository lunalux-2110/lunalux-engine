//! One GPU-API start-up or tear-down at a time, process-wide (LX-12).
//!
//! A codec plugin is free to create a GPU instance of its own — PyroWave's
//! `describe` creates and destroys a throwaway Vulkan instance to probe for
//! dma-buf import, and every decoder it makes builds a device. The window
//! the plugin's frames land in creates one too (wgpu's). Two of those at
//! once in one process is not safe on the machines we ship to, whatever
//! the Vulkan spec says about external synchronization: on the-brain
//! (Ubuntu 26.04, loader 1.4.341, NVIDIA 595.91) a viewer whose slot route
//! arrived while its window was opening died with SIGSEGV — one thread in
//! `vkCreateInstance` negotiating with the NVIDIA ICD for the plugin's
//! probe, the main thread in `vkEnumerateInstanceExtensionProperties` for
//! wgpu, and the loader calling through a null pointer (bench day,
//! 2026-09-27).
//!
//! Tear-down is as unsafe as start-up. Measured on the same box: with only
//! the start-ups serialized, a wgpu context dropped while the plugin was
//! starting still crashed or hung 22 runs in 100 ("double free or
//! corruption"); with tear-down serialized as well, none did.
//!
//! So every place this process creates or destroys a GPU instance, a
//! device or a codec library holds this lock while it does. The host takes
//! it around a plugin's load and `describe`, its `*_create` and
//! `*_destroy`, and the library's `dlclose`; the window takes it around its
//! wgpu start-up and around letting its GPU state go. Either costs a few
//! hundred milliseconds at worst, once per window or per stream, so
//! serializing them costs nothing an operator could see. The hot calls —
//! `packet`, `finish`, `begin`, `take`, and every frame the window draws —
//! never take it.
//!
//! **Reentrant on one thread**, because tear-downs nest: a window letting
//! its GPU state go also drops the wall re-send's encoder, whose own drop
//! takes the lock again.

use std::marker::PhantomData;
use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};

struct Holder {
    thread: Option<ThreadId>,
    depth: usize,
}

static HOLDER: Mutex<Holder> = Mutex::new(Holder {
    thread: None,
    depth: 0,
});
static RELEASED: Condvar = Condvar::new();

/// Held while this thread starts up or tears down GPU state; see the
/// module docs. Released on drop, on the thread that took it (it is not
/// `Send`).
#[must_use = "the lock is released as soon as this is dropped"]
pub struct GpuStartUp {
    _this_thread: PhantomData<*const ()>,
}

/// Wait until no other thread is starting up or tearing down GPU state,
/// and hold that until the returned guard drops.
///
/// Reentrant: a thread that already holds it gets it again at once. A
/// panic while holding it poisons nothing that matters — the lock guards
/// no data — so a poisoned lock is simply taken.
pub fn gpu_start_up() -> GpuStartUp {
    let me = thread::current().id();
    let mut holder = HOLDER.lock().unwrap_or_else(|p| p.into_inner());
    while holder.thread.is_some_and(|t| t != me) {
        holder = RELEASED.wait(holder).unwrap_or_else(|p| p.into_inner());
    }
    holder.thread = Some(me);
    holder.depth += 1;
    GpuStartUp {
        _this_thread: PhantomData,
    }
}

impl Drop for GpuStartUp {
    fn drop(&mut self) {
        let mut holder = HOLDER.lock().unwrap_or_else(|p| p.into_inner());
        holder.depth -= 1;
        if holder.depth == 0 {
            holder.thread = None;
            RELEASED.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn a_second_thread_waits_for_the_first_and_the_holder_may_nest() {
        let first = gpu_start_up();
        // Nesting on the same thread does not wait on itself.
        let nested = gpu_start_up();
        let entered = Arc::new(AtomicBool::new(false));
        let second = {
            let entered = Arc::clone(&entered);
            std::thread::spawn(move || {
                let _held = gpu_start_up();
                entered.store(true, Ordering::SeqCst);
            })
        };
        // Long enough for an unserialized second thread to have got in.
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(nested);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !entered.load(Ordering::SeqCst),
            "the second thread got in while the first still held it"
        );
        drop(first);
        second.join().unwrap();
        assert!(entered.load(Ordering::SeqCst));
    }
}
