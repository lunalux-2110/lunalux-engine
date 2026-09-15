//! The FFI discipline, at the boundary: null, double-destroy, short
//! buffers, calls out of order, and lies from the far side.
//!
//! `codec-plugin.md` rule 3 says a plugin must not crash the engine, and
//! says in terms that v1's containment is **procedural** rather than
//! process isolation. Procedural containment is only as good as the tests
//! that hold it in place, so these are those tests: each one is a way the
//! boundary could take the process down, driven through the real loader
//! against the real conformance fixture.
//!
//! Every test here passing means one thing: the failure it describes is a
//! `Result`, with a message naming the codec, rather than a crash.

mod support;

use lunalux_codec_host::{
    Chroma, CodecConfig, CodecFrame, CodecFrameMut, CodecPlugin, Depth, Plane, PlaneMut,
};
use support::{null_codec_path, CodecDir};

fn config() -> CodecConfig {
    CodecConfig {
        width: 64,
        height: 32,
        chroma: Chroma::Yuv444,
        depth: Depth::Eight,
        bpp_x1000: 1000,
        frame_rate_num: 60,
        frame_rate_den: 1,
        packet_boundary: 1192,
    }
}

/// 64×32 4:4:4 8-bit is 3 bytes a pixel.
const FRAME_BYTES: usize = 64 * 32 * 3;

fn load_null() -> CodecPlugin {
    CodecPlugin::load(&null_codec_path()).expect("the null codec loads")
}

#[test]
fn a_file_that_is_not_a_library_is_an_error_not_a_crash() {
    let dir = CodecDir::empty();
    let junk = dir.path().join("junk.dylib");
    std::fs::write(&junk, b"\x7fELF definitely not").expect("writes");
    let err = CodecPlugin::load(&junk).unwrap_err();
    assert!(err.to_string().contains("junk.dylib"), "{err}");
}

/// A real library that is not a plugin. `libSystem` is guaranteed present
/// on macOS and exports plenty of symbols — just not ours.
#[test]
fn a_library_without_the_describe_symbol_is_refused_by_name() {
    let system = if cfg!(target_os = "macos") {
        "/usr/lib/libSystem.B.dylib"
    } else {
        "/lib/x86_64-linux-gnu/libc.so.6"
    };
    if !std::path::Path::new(system).exists() {
        eprintln!("{system} is not on this machine; skipping");
        return;
    }
    let err = CodecPlugin::load(std::path::Path::new(system)).unwrap_err();
    assert!(
        err.to_string().contains("lunalux_codec_describe_v1"),
        "{err}"
    );
}

/// Destroying twice is impossible from safe code, which is the point: an
/// instance owns its pointer and there is no way to have two of it. This
/// asserts the shape that makes it so, and that dropping in any order is
/// fine.
#[test]
fn an_instance_is_destroyed_exactly_once_by_construction() {
    let plugin = load_null();
    let encoder = plugin.encoder(config()).expect("an encoder");
    let decoder = plugin.decoder(config()).expect("a decoder");
    // Dropping the plugin first must not take the instances' library with
    // it: the `Arc` is what makes that true.
    drop(plugin);
    drop(encoder);
    drop(decoder);

    // And an instance that outlives every other reference still unloads
    // cleanly when it goes.
    let again = load_null();
    let encoder = again.encoder(config()).expect("an encoder");
    drop(again);
    drop(encoder);
}

#[test]
fn a_buffer_too_small_for_a_packet_is_named_not_overrun() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let pixels = vec![0x11u8; FRAME_BYTES];
    let planes = [Plane {
        data: &pixels,
        stride: 64 * 3,
    }];
    let frame = CodecFrame::packed(64, 32, Chroma::Yuv444, Depth::Eight, &planes);
    let count = encoder.begin(&frame).expect("encodes");
    assert!(count > 0);

    let mut tiny = [0u8; 4];
    let err = encoder.take(0, &mut tiny).unwrap_err();
    assert!(err.to_string().contains("too small"), "{err}");
    assert!(
        err.to_string().contains("null"),
        "the codec is named: {err}"
    );

    // And the same index with a real buffer still works afterwards: a
    // refused take must not have consumed anything.
    let mut buf = vec![0u8; 8192];
    let len = encoder.take(0, &mut buf).expect("takes with room");
    assert!(len > 0);
}

#[test]
fn taking_a_packet_before_encoding_one_is_refused() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let mut buf = vec![0u8; 8192];
    let err = encoder.take(0, &mut buf).unwrap_err();
    assert!(err.to_string().contains("before encode_begin"), "{err}");
}

#[test]
fn taking_a_packet_the_plugin_never_promised_is_refused_by_the_host() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let pixels = vec![0u8; FRAME_BYTES];
    let planes = [Plane {
        data: &pixels,
        stride: 64 * 3,
    }];
    let count = encoder
        .begin(&CodecFrame::packed(
            64,
            32,
            Chroma::Yuv444,
            Depth::Eight,
            &planes,
        ))
        .expect("encodes");

    let mut buf = vec![0u8; 8192];
    let err = encoder.take(count, &mut buf).unwrap_err();
    assert!(err.to_string().contains("index past"), "{err}");
}

#[test]
fn a_frame_with_no_planes_is_refused_before_it_reaches_the_plugin() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let empty: [Plane; 0] = [];
    let err = encoder
        .begin(&CodecFrame::packed(
            64,
            32,
            Chroma::Yuv444,
            Depth::Eight,
            &empty,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("neither"), "{err}");
}

/// A frame bigger than the configuration could ever describe is refused
/// by the plugin, in the plugin's own words, and those words reach the
/// operator with the codec named.
#[test]
fn a_frame_beyond_the_codecs_ceiling_is_refused_and_the_reason_reaches_us() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    // Six bytes a pixel is the most v1's chroma and depth can describe,
    // so a frame at ten is past any ceiling this configuration has.
    let pixels = vec![0u8; 64 * 32 * 10];
    let planes = [Plane {
        data: &pixels,
        stride: 64 * 10,
    }];
    let err = encoder
        .begin(&CodecFrame::packed(
            64,
            32,
            Chroma::Yuv444,
            Depth::Eight,
            &planes,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("ceiling"), "{err}");
    assert!(
        err.to_string().contains("null"),
        "the codec is named: {err}"
    );
}

#[test]
fn an_empty_packet_is_refused_before_it_reaches_the_plugin() {
    let plugin = load_null();
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    let err = decoder.packet(&[]).unwrap_err();
    assert!(err.to_string().contains("no bytes"), "{err}");
}

#[test]
fn a_packet_that_is_nonsense_is_an_error_not_a_crash() {
    let plugin = load_null();
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    // Too short to carry the codec's own header.
    let err = decoder.packet(&[1, 2, 3]).unwrap_err();
    assert!(err.to_string().contains("null"), "{err}");

    // Well-formed header, impossible offset.
    let mut packet = Vec::new();
    packet.extend_from_slice(&u32::MAX.to_le_bytes());
    packet.extend_from_slice(&4u32.to_le_bytes());
    packet.extend_from_slice(&[0, 0, 0, 0]);
    let err = decoder.packet(&packet).unwrap_err();
    assert!(err.to_string().contains("frame"), "{err}");
}

/// Not one packet arrived, and `finish` is still called. The contract says
/// a whole frame of the deterministic fill — not a stall, not an error,
/// and not whatever the buffer held before.
#[test]
fn finishing_a_frame_that_received_nothing_gives_the_contracted_fill() {
    let plugin = load_null();
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    let mut pixels = vec![0x5Au8; FRAME_BYTES];
    let mut planes = [PlaneMut {
        data: &mut pixels,
        stride: 64 * 3,
    }];
    let mut out = CodecFrameMut::packed(64, 32, Chroma::Yuv444, Depth::Eight, &mut planes);
    decoder.finish(&mut out).expect("finishes");
    assert!(
        pixels.iter().all(|&b| b == lunalux_codec_null::FILL),
        "every byte is the fill, deterministically"
    );
}

#[test]
fn a_configuration_the_codec_cannot_do_is_declined_with_what_it_can() {
    let plugin = load_null();
    let mut config = config();
    config.width = 0;
    let err = plugin.encoder(config).unwrap_err();
    assert!(err.to_string().contains("no pixels"), "{err}");

    let mut config = self::config();
    config.frame_rate_den = 0;
    let err = plugin.encoder(config).unwrap_err();
    assert!(err.to_string().contains("not a rate"), "{err}");
}

/// The `--codec-dir` override, and the one number an operator watches: how
/// many codecs are actually loaded.
#[test]
fn a_staged_codec_directory_loads_what_is_in_it() {
    use lunalux_codec_host::CodecRegistry;

    let dir = CodecDir::with_null("lunalux-codec-null");
    let registry = CodecRegistry::load_dir(dir.path()).expect("loads");
    assert_eq!(registry.plugins().len(), 1);
    assert_eq!(registry.plugins()[0].info().codec_id, "null");
    assert!(registry.find_by_subtype("lunalux-null").is_some());
    assert!(
        registry.find_by_subtype("LUNALUX-NULL").is_some(),
        "SDP is case-insensitive"
    );
    assert!(registry.find_by_subtype("pyrowave").is_none());
    assert!(registry.notes().iter().all(|n| !n.is_skip()));
    assert!(
        registry.notes()[0].to_string().starts_with("codec loaded:"),
        "{}",
        registry.notes()[0]
    );
}
