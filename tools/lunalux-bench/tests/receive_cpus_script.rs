//! LX-16: the installer's own test of `lunalux-receive-cpus`, in the gate.
//!
//! The script that pins the media network's receive interrupts runs as
//! root at install and at boot, where nothing tests it. Its test runs it
//! against a machine laid out like the-brain under a temporary folder
//! (`scripts/deb/test-receive-cpus.sh`); `check-package.sh` runs the same
//! test on every `.deb` build, and this keeps it from rotting between them.

#[test]
fn the_installer_pins_receive_interrupts_on_a_machine_like_the_brain() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/deb/test-receive-cpus.sh"
    );
    let out = std::process::Command::new("bash")
        .arg(script)
        .output()
        .expect("bash runs");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
