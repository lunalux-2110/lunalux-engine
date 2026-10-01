# MV-26 scratch instrumentation (never committed): each coded decode thread
# and session thread prints its own CPU time against wall time at its end.
import sys
root = sys.argv[1]
def edit(path, old, new):
    p = f"{root}/{path}"; s = open(p).read()
    assert s.count(old) == 1, (path, old[:60], s.count(old))
    open(p, "w").write(s.replace(old, new))
cpu = ("{ let mut ts: libc::timespec = unsafe { std::mem::zeroed() }; "
       "unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) }; "
       "ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6 }")
edit("crates/lunalux-stream/src/coded_decode.rs",
     "pub(crate) fn run(mut decode: Decode, queue: DecodeQueue) -> Decode {\n    while let Some(frame) = queue.take() {",
     "pub(crate) fn run(mut decode: Decode, queue: DecodeQueue) -> Decode {\n    let mv26_cpu0 = " + cpu + ";\n    let mv26_wall0 = std::time::Instant::now();\n    let mut mv26_frames = 0u64;\n    while let Some(frame) = queue.take() {\n        mv26_frames += 1;")
edit("crates/lunalux-stream/src/coded_decode.rs",
     "        queue.give_back(frame);\n    }\n    decode\n}",
     "        queue.give_back(frame);\n    }\n    let mv26_cpu = " + cpu + " - mv26_cpu0;\n    let mv26_wall = mv26_wall0.elapsed().as_secs_f64();\n"
     "    eprintln!(\"MV26CPU decode thread: {} frames, cpu {:.0} ms over {:.1} s = {:.2} ms/frame, {:.1} % of a core\", mv26_frames, mv26_cpu, mv26_wall, mv26_cpu / mv26_frames.max(1) as f64, mv26_cpu / 10.0 / mv26_wall);\n    decode\n}")
edit("crates/lunalux-stream/src/coded_session.rs",
     "fn run<S: PacketSource>(mut core: Core<S>, stop: Arc<AtomicBool>) {\n    while !stop.load(Ordering::Acquire) {",
     "fn run<S: PacketSource>(mut core: Core<S>, stop: Arc<AtomicBool>) {\n    let mv26_cpu0 = " + cpu + ";\n    let mv26_wall0 = std::time::Instant::now();\n    let _mv26 = MvCpu(mv26_cpu0, mv26_wall0);\n    while !stop.load(Ordering::Acquire) {")
p = f"{root}/crates/lunalux-stream/src/coded_session.rs"
s = open(p).read()
s += ("\nstruct MvCpu(f64, std::time::Instant);\nimpl Drop for MvCpu {\n    fn drop(&mut self) {\n        let cpu = " + cpu + " - self.0;\n"
      "        let wall = self.1.elapsed().as_secs_f64();\n"
      "        eprintln!(\"MV26CPU session thread: cpu {:.0} ms over {:.1} s = {:.1} % of a core\", cpu, wall, cpu / 10.0 / wall);\n    }\n}\n")
open(p, "w").write(s)
print("patched", root)
p = f"{root}/crates/lunalux-stream/Cargo.toml"
s = open(p).read()
assert s.count("[dependencies]\n") == 1
open(p, "w").write(s.replace("[dependencies]\n", "[dependencies]\nlibc.workspace = true\n", 1))
print("libc added")
edit("crates/lunalux-stream/src/coded_session.rs",
     "                let _ =\n                    decode_policy_tx.send(reserve_decode_thread(decode_period, decode_computation));",
     "                let mv26_policy = reserve_decode_thread(decode_period, decode_computation);\n"
     "                eprintln!(\"MV26CPU decode thread reservation: asked {} of {} ns, granted {}\", decode_computation, decode_period, mv26_policy.map(|p| p.to_string()).unwrap_or_else(|| \"none\".into()));\n"
     "                let _ = decode_policy_tx.send(mv26_policy);")
edit("crates/lunalux-stream/src/coded_session.rs",
     "                let _ = policy_tx.send(reserve_receive_thread(\n                    RESERVATION_PERIOD.as_nanos() as u64,\n                    RESERVATION_COMPUTATION.as_nanos() as u64,\n                ));",
     "                let mv26_policy = reserve_receive_thread(\n                    RESERVATION_PERIOD.as_nanos() as u64,\n                    RESERVATION_COMPUTATION.as_nanos() as u64,\n                );\n"
     "                eprintln!(\"MV26CPU session thread reservation: granted {}\", mv26_policy.map(|p| p.to_string()).unwrap_or_else(|| \"none\".into()));\n"
     "                let _ = policy_tx.send(mv26_policy);")
print("reservations printed")
