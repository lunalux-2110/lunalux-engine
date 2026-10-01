# MV-26 scratch instrumentation (never committed): wall-clock stamps on
# every decode over 20 ms, on "rendering on", and on teardown's start.
import sys, re
root = sys.argv[1]
def edit(path, old, new):
    p = f"{root}/{path}"; s = open(p).read()
    assert s.count(old) == 1, (path, old[:60], s.count(old))
    open(p, "w").write(s.replace(old, new))
stamp = "std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()"
edit("crates/lunalux-stream/src/coded_stats.rs",
     "    pub(crate) fn decoded(&self, ns: u64) {",
     "    pub(crate) fn decoded(&self, ns: u64) {\n        if ns > 20_000_000 { eprintln!(\"MV26DBG {:.3} slow decode {:.1} ms\", " + stamp + ", ns as f64 / 1e6); }")
edit("crates/lunalux-view/src/app.rs",
     '        lunalux_log::say!("viewer-dev: rendering on {}", gpu.describe());',
     '        lunalux_log::say!("viewer-dev: rendering on {}", gpu.describe());\n        eprintln!("MV26DBG {:.3} rendering on", ' + stamp + ');')
edit("crates/lunalux-view/src/source.rs",
     "    pub fn shutdown(&self) -> Vec<SessionStatsSnapshot> {",
     "    pub fn shutdown(&self) -> Vec<SessionStatsSnapshot> {\n        eprintln!(\"MV26DBG {:.3} shutdown begins\", " + stamp + ");")
edit("crates/lunalux-view/src/app.rs",
     "        render.request_stop();",
     "        eprintln!(\"MV26DBG {:.3} close asked\", " + stamp + ");\n        render.request_stop();")
print("patched", root)
