//! Bakes the exact build this workspace came from into
//! `LUNALUX_GIT_VERSION`, read back by `lib.rs` as `BUILD`.
//!
//! The same script `lunalux-bench` has had since M4-10, moved here so
//! every tool gets a real build string in its log header for free rather
//! than each growing its own copy. The reason is L-01's: a log file read
//! on another machine has to say which build produced it, and
//! `CARGO_PKG_VERSION` is the same for every commit between releases —
//! exactly the ambiguity that bit M4-10, when a bench four days stale was
//! still answering for a binary nobody was running.

fn main() {
    let version = std::process::Command::new("git")
        .args(["describe", "--tags", "--always", "--dirty"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=LUNALUX_GIT_VERSION={version}");
    // `.git/HEAD` alone is not enough — it only names the branch and does
    // not change on commit. `.git/logs/HEAD` is appended on every commit,
    // checkout and pull, which is the set of events that change what
    // describe would say.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");
}
