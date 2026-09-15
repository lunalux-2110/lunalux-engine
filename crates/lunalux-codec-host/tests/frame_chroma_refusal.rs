//! **Ruling 1's refusal**: a frame whose chroma a plugin did not
//! advertise is declined by name, before a byte of it is handed over.
//!
//! This is the test for the sharpest hazard at this boundary, and it is
//! worth saying plainly what it is guarding. `frame.chroma` says *what the
//! bytes are*. A plugin that was never told 4:2:2 exists, handed 4:2:2
//! bytes, would read them as whatever it was configured for and produce a
//! picture that is **wrong but not obviously wrong** — no error, no crash,
//! just chroma in the wrong places. C-02 and C-03 both stopped on this
//! rather than guessing, and the architect ruled: the host refuses, and
//! the refusal names both sides of the disagreement so that whoever reads
//! it knows what to change.
//!
//! Its own test binary because the seam it needs is an environment
//! variable, and an environment is process-wide: run beside other tests in
//! one binary it would narrow *their* describe calls too. One test, one
//! process, no interference — the same reason `abi_version.rs` is separate.

mod support;

use lunalux_codec_host::{
    Chroma, CodecConfig, CodecFrame, CodecFrameMut, CodecPlugin, Depth, Plane, PlaneMut,
};
use support::null_codec_path;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
/// Enough bytes for any structure this test asks for; the frame is never
/// actually read, because the refusal happens first.
const FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize * 4;

fn config() -> CodecConfig {
    CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        // The codec is *configured* 4:4:4 — which the narrowed fixture
        // does support, so `encoder_create` succeeds. That is the whole
        // shape of the hazard: the configuration is fine and the frame is
        // not, and only a per-frame check catches it.
        chroma: Chroma::Yuv444,
        depth: Depth::Eight,
        bpp_x1000: 1000,
        frame_rate_num: 60,
        frame_rate_den: 1,
        packet_boundary: 1192,
    }
}

#[test]
fn a_frame_whose_chroma_the_plugin_did_not_advertise_is_refused_by_name() {
    // The fixture's second test seam: describe reports 4:4:4 alone, so
    // this codec becomes one that genuinely cannot read a 4:2:2 frame.
    std::env::set_var(lunalux_codec_null::CHROMA_MASK_ENV, "1");

    let plugin = CodecPlugin::load(&null_codec_path()).expect("the null codec loads");
    assert_eq!(
        plugin.info().chroma,
        vec![Chroma::Yuv444],
        "the seam narrowed the advertised set"
    );

    // Configuring succeeds: 4:4:4 is what this codec says it produces.
    let mut encoder = plugin
        .encoder(config())
        .expect("a 4:4:4 configuration is one it advertised");

    // Handing it a wire-native 4:2:2 frame does not.
    let pixels = vec![0u8; FRAME_BYTES];
    let planes = [Plane {
        data: &pixels,
        stride: FRAME_BYTES / HEIGHT as usize,
    }];
    let err = encoder
        .begin(&CodecFrame::packed(
            WIDTH,
            HEIGHT,
            Chroma::Yuv422,
            Depth::Eight,
            &planes,
        ))
        .expect_err("4:2:2 is not in the advertised set");

    let message = err.to_string();
    // Named: the codec, the chroma it was handed, and what it does take.
    assert!(message.contains("null"), "names the codec: {message}");
    assert!(
        message.contains("4:2:2"),
        "names what it was handed: {message}"
    );
    assert!(
        message.contains("4:4:4"),
        "names what it does accept: {message}"
    );
    // And says which kind of problem this is, because "convert the
    // picture" is the wrong response and the message should not invite it.
    assert!(
        message.contains("configuration"),
        "says it is a configuration to fix: {message}"
    );

    // The same refusal in the decode direction: the host is asking the
    // plugin to *write* 4:2:2 bytes, which it equally cannot do.
    let mut decoder = plugin.decoder(config()).expect("a decoder configures");
    let mut out_pixels = vec![0u8; FRAME_BYTES];
    let stride = FRAME_BYTES / HEIGHT as usize;
    let mut out_planes = [PlaneMut {
        data: &mut out_pixels,
        stride,
    }];
    let err = decoder
        .finish(&mut CodecFrameMut::packed(
            WIDTH,
            HEIGHT,
            Chroma::Yuv422,
            Depth::Eight,
            &mut out_planes,
        ))
        .expect_err("a decoder cannot write a structure it never advertised");
    assert!(err.to_string().contains("4:2:2"), "{err}");

    // A frame in a structure it *did* advertise is not refused — the check
    // declines the wrong thing, not everything. This is the assertion that
    // would catch a refusal accidentally written to always fire.
    let ok_planes = [Plane {
        data: &pixels,
        stride: FRAME_BYTES / HEIGHT as usize,
    }];
    encoder
        .begin(&CodecFrame::packed(
            WIDTH,
            HEIGHT,
            Chroma::Yuv444,
            Depth::Eight,
            &ok_planes,
        ))
        .expect("4:4:4 is in the advertised set");

    std::env::remove_var(lunalux_codec_null::CHROMA_MASK_ENV);
}
