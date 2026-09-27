//! What a receiver advertises it can be given (OBS-10, MV-07), from what
//! the codec directory really holds.
//!
//! Bench's viewer slots and the wall's tiles advertise this list as IS-04
//! `caps.media_types`, and a controller's patch gate reads it. A type
//! listed with no decoder behind it is a route that ends in "no codec"; a
//! decoder left off is a sender the operator cannot route (the 2026-09-26
//! bench: a PyroWave sender greyed out against a wall that decodes it).

mod support;

use lunalux_codec_host::{decodable_media_types, CodecRegistry};
use support::CodecDir;

#[test]
fn a_directory_with_a_decoder_advertises_its_media_type_after_raw() {
    let dir = CodecDir::with_null("null");
    assert_eq!(
        decodable_media_types(Some(dir.path())),
        ["video/raw", "video/lunalux-null"],
        "uncompressed first, then every decoder's type"
    );
}

#[test]
fn two_plugins_answering_to_one_subtype_list_it_once() {
    let dir = CodecDir::with_null("a");
    std::fs::copy(
        support::null_codec_path(),
        dir.path()
            .join(format!("b.{}", lunalux_codec_host::PLUGIN_EXTENSION)),
    )
    .expect("a second copy");
    let registry = CodecRegistry::load_dir(dir.path()).expect("the directory loads");
    assert_eq!(registry.plugins().len(), 2, "both copies load");
    assert_eq!(
        registry.decodable_media_types(),
        ["video/raw", "video/lunalux-null"]
    );
}

#[test]
fn no_codecs_advertises_uncompressed_alone() {
    let empty = CodecDir::empty();
    assert_eq!(decodable_media_types(Some(empty.path())), ["video/raw"]);
    // A directory that is not there is the ordinary "nothing installed".
    let missing = empty.path().join("not-there");
    assert_eq!(decodable_media_types(Some(&missing)), ["video/raw"]);
}
