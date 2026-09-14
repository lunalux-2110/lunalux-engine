//! A plugin from an ABI version this host does not speak is skipped, and
//! said.
//!
//! Its own test binary because it works by setting an environment
//! variable before loading, and an environment is process-wide: run beside
//! other tests in one binary, it would decide their describe calls too.
//! One test, one process, no interference.
//!
//! The acceptance criterion this answers, from the brief: "A plugin with a
//! wrong ABI version is skipped with a named log line."

mod support;

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use support::{null_codec_path, CodecDir};

#[test]
fn a_plugin_from_a_version_we_do_not_speak_is_skipped_and_named() {
    // The fixture's one test seam: describe reports a version from the
    // future. See `lunalux_codec_null`'s module docs.
    std::env::set_var(lunalux_codec_null::ABI_VERSION_ENV, "1");

    // Loaded directly: the error names the file, both versions, and says
    // what happened to it.
    let err = CodecPlugin::load(&null_codec_path()).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("57005"), "the version found: {message}");
    assert!(
        message.contains("version 1"),
        "the version we speak: {message}"
    );
    assert!(message.contains("skipped"), "{message}");

    // And through the registry, where it becomes the log line an operator
    // reads — with the directory still loading normally around it.
    let dir = CodecDir::with_null("future-codec");
    let registry = CodecRegistry::load_dir(dir.path()).expect("a bad plugin is not a bad load");
    assert!(
        registry.is_empty(),
        "nothing from a version we do not speak is loaded hopefully"
    );
    assert_eq!(registry.notes().len(), 1);
    let note = registry.notes()[0].to_string();
    assert!(note.starts_with("codec skipped:"), "{note}");
    assert!(note.contains("future-codec"), "{note}");
    assert!(note.contains("codec ABI version"), "{note}");

    std::env::remove_var(lunalux_codec_null::ABI_VERSION_ENV);
}
