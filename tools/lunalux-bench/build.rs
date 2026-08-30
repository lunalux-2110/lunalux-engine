//! Bakes the exact build this binary came from into `LUNALUX_GIT_VERSION`,
//! read back by `lib.rs` as `VERSION`.
//!
//! Why not just `CARGO_PKG_VERSION`: every commit between releases shares
//! the same `Cargo.toml` version, which is exactly the ambiguity that bit
//! M4-10 — a stale bench four days old, still holding its port, silently
//! answering for a binary nobody was running any more. `git describe`
//! changes on every commit, so two builds that differ at all say so.
//! Falls back to the crate version when there is no `git` (a source
//! tarball with no `.git`), which is still better than nothing.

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
    // Best-effort: re-run when the repo moves. `.git/HEAD` alone is not
    // enough — it only names the branch ("ref: refs/heads/main") and does
    // not change on commit, so the baked version silently stuck at
    // whatever describe said the last time this script happened to run
    // (caught 2026-08-30: a fresh build reporting v0.1.3-dirty from a
    // v0.1.5 tree). `.git/logs/HEAD` is appended on every commit,
    // checkout and pull, which is exactly the set of events that change
    // what describe would say.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");
}
