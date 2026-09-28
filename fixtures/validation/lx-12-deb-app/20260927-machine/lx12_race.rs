//! LX-12 scratch (not committed): the codec plugin's describe and a wgpu
//! instance, started at the same instant on two threads — the bench-day
//! crash's shape without a window. Exit 0 = survived; a crash is the race.
//! Usage: lx12_race <codec dir> [race|codec-first|gpu-first]
use std::sync::{Arc, Barrier};

fn codec(dir: Option<std::path::PathBuf>) -> usize {
    lunalux_codec_host::CodecRegistry::load(dir.as_deref())
        .map(|r| r.plugins().len())
        .unwrap_or(0)
}

fn gpu() -> bool {
    let g = lunalux_view::gpu::GpuContext::headless();
    let ok = g.is_ok();
    // Let go under the lock, as the window's render thread does.
    let _l = lunalux_codec_host::gpu_start_up();
    drop(g);
    ok
}

fn main() {
    let dir = std::env::args().nth(1).map(std::path::PathBuf::from);
    let mode = std::env::args().nth(2).unwrap_or_else(|| "race".into());
    let (plugins, gpu_ok) = match mode.as_str() {
        "codec-first" => (codec(dir), gpu()),
        "gpu-first" => {
            let g = gpu();
            (codec(dir), g)
        }
        "hold" => {
            // Both objects outlive both threads' work: only creation overlaps.
            let go = Arc::new(Barrier::new(2));
            let t = {
                let go = Arc::clone(&go);
                std::thread::spawn(move || {
                    go.wait();
                    lunalux_codec_host::CodecRegistry::load(dir.as_deref()).ok()
                })
            };
            go.wait();
            let g = lunalux_view::gpu::GpuContext::headless();
            let registry = t.join().unwrap();
            let out = (registry.as_ref().map_or(0, |r| r.plugins().len()), g.is_ok());
            drop(g);
            drop(registry);
            out
        }
        _ => {
            let go = Arc::new(Barrier::new(2));
            let t = {
                let go = Arc::clone(&go);
                std::thread::spawn(move || {
                    go.wait();
                    codec(dir)
                })
            };
            go.wait();
            let g = gpu();
            (t.join().unwrap(), g)
        }
    };
    println!("mode={mode} plugins={plugins} gpu={gpu_ok}");
}
