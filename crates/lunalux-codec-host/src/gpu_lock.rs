//! One GPU-API start-up at a time, process-wide (LX-12).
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
//! The fix is the plainest one: every place this process can create or
//! destroy a GPU instance holds this lock while it does. The host takes it
//! around a plugin's load and `describe`, its `*_create` and its
//! `*_destroy`; the window takes it around its wgpu start-up. Start-up is
//! a few hundred milliseconds at worst and happens once per window or
//! per stream, so serializing it costs nothing an operator could see. The
//! hot calls — `packet`, `finish`, `begin`, `take` — never take it.

use std::sync::{Mutex, MutexGuard};

static GPU_START_UP: Mutex<()> = Mutex::new(());

/// Hold this while creating or destroying a GPU instance or device.
///
/// Not reentrant: a caller holding it must not call into the host's
/// load, create or destroy paths, which take it themselves. A panic while
/// holding it poisons nothing that matters — the lock guards no data — so
/// a poisoned lock is simply taken.
pub fn gpu_start_up() -> MutexGuard<'static, ()> {
    GPU_START_UP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn a_second_start_up_waits_for_the_first() {
        let first = gpu_start_up();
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
        assert!(
            !entered.load(Ordering::SeqCst),
            "the second start-up ran alongside the first"
        );
        drop(first);
        second.join().unwrap();
        assert!(entered.load(Ordering::SeqCst));
    }
}
