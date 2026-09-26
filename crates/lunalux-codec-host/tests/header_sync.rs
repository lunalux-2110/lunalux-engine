//! The C header and the Rust mirror are the same thing, checked by a
//! compiler rather than by a comment.
//!
//! `include/lunalux_codec.h` is the definition of this ABI — a plugin may
//! be written in any language that speaks C, and none of them read
//! `src/abi.rs`. So the risk worth engineering against is the two drifting
//! apart: a field inserted on one side, a `size_t` that is 4 bytes
//! somewhere, an array length changed in one place. Either would produce a
//! host and a plugin that load each other happily and read different
//! bytes, which is the worst failure this boundary can have.
//!
//! This test compiles a small C program against the real header, has it
//! print every size, alignment and field offset, and compares the lot with
//! what Rust computes. It needs a C compiler; without one it says so and
//! skips, because a missing `cc` is a statement about the machine and not
//! about the code.

use std::collections::BTreeMap;
use std::mem::{align_of, offset_of, size_of};
use std::process::Command;

use lunalux_codec_host::abi::{CodecV1, Config, DmabufPlane, Frame};

/// The C program: one `printf` per fact, in `name=value` lines.
const PROBE: &str = r#"
#include <stdio.h>
#include <stddef.h>
#include "lunalux_codec.h"

#define SZ(t)     printf("size.%s=%zu\n", #t, sizeof(t))
#define AL(t)     printf("align.%s=%zu\n", #t, _Alignof(t))
#define OFF(t, f) printf("offset.%s.%s=%zu\n", #t, #f, offsetof(t, f))

int main(void) {
    printf("abi_version=%u\n", (unsigned)LUNALUX_CODEC_ABI_VERSION);
    printf("max_planes=%u\n", (unsigned)LUNALUX_CODEC_MAX_PLANES);
    printf("max_surfaces=%u\n", (unsigned)LUNALUX_CODEC_MAX_SURFACES);

    /* Ruling 1's third chroma bit and ruling 6's result values are part of
     * the ABI as much as any offset is: a host and a plugin that disagree
     * about which bit means 4:2:2, or about what -4 stands for, load each
     * other happily and then behave differently. */
    printf("chroma.444=%u\n", (unsigned)LUNALUX_CODEC_CHROMA_444);
    printf("chroma.420=%u\n", (unsigned)LUNALUX_CODEC_CHROMA_420);
    printf("chroma.422=%u\n", (unsigned)LUNALUX_CODEC_CHROMA_422);
    printf("result.short_buffer=%d\n", (int)LUNALUX_CODEC_ERR_SHORT_BUFFER);
    printf("result.corrupt_packet=%d\n", (int)LUNALUX_CODEC_ERR_CORRUPT_PACKET);
    printf("result.backend=%d\n", (int)LUNALUX_CODEC_ERR_BACKEND);

    SZ(lunalux_codec_frame);  AL(lunalux_codec_frame);
    OFF(lunalux_codec_frame, kind);
    OFF(lunalux_codec_frame, width);
    OFF(lunalux_codec_frame, height);
    OFF(lunalux_codec_frame, chroma);
    OFF(lunalux_codec_frame, depth);
    OFF(lunalux_codec_frame, plane_count);
    OFF(lunalux_codec_frame, planes);
    OFF(lunalux_codec_frame, strides);
    OFF(lunalux_codec_frame, surfaces);

    printf("frame.dmabuf=%u\n", (unsigned)LUNALUX_CODEC_FRAME_DMABUF);
    SZ(lunalux_codec_dmabuf_plane); AL(lunalux_codec_dmabuf_plane);
    OFF(lunalux_codec_dmabuf_plane, struct_size);
    OFF(lunalux_codec_dmabuf_plane, fd);
    OFF(lunalux_codec_dmabuf_plane, offset);
    OFF(lunalux_codec_dmabuf_plane, pitch);
    OFF(lunalux_codec_dmabuf_plane, modifier);
    OFF(lunalux_codec_dmabuf_plane, acquire_fence_fd);
    OFF(lunalux_codec_dmabuf_plane, reserved);

    SZ(lunalux_codec_config); AL(lunalux_codec_config);
    OFF(lunalux_codec_config, width);
    OFF(lunalux_codec_config, height);
    OFF(lunalux_codec_config, chroma);
    OFF(lunalux_codec_config, depth);
    OFF(lunalux_codec_config, bpp_x1000);
    OFF(lunalux_codec_config, frame_rate_num);
    OFF(lunalux_codec_config, frame_rate_den);
    OFF(lunalux_codec_config, packet_boundary);

    SZ(lunalux_codec_v1);     AL(lunalux_codec_v1);
    OFF(lunalux_codec_v1, abi_version);
    OFF(lunalux_codec_v1, capabilities);
    OFF(lunalux_codec_v1, chroma_mask);
    OFF(lunalux_codec_v1, depth_mask);
    OFF(lunalux_codec_v1, codec_id);
    OFF(lunalux_codec_v1, media_subtype);
    OFF(lunalux_codec_v1, display_name);
    OFF(lunalux_codec_v1, plugin_version);
    OFF(lunalux_codec_v1, encoder_create);
    OFF(lunalux_codec_v1, encoder_destroy);
    OFF(lunalux_codec_v1, encode_begin);
    OFF(lunalux_codec_v1, encode_take);
    OFF(lunalux_codec_v1, decoder_create);
    OFF(lunalux_codec_v1, decoder_destroy);
    OFF(lunalux_codec_v1, decode_packet);
    OFF(lunalux_codec_v1, decode_finish);
    OFF(lunalux_codec_v1, encoder_last_error);
    OFF(lunalux_codec_v1, decoder_last_error);
    OFF(lunalux_codec_v1, create_error);
    return 0;
}
"#;

/// Compiles and runs the probe, or `None` if this machine has no C
/// compiler.
fn c_facts() -> Option<BTreeMap<String, i64>> {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    if Command::new(&cc).arg("--version").output().is_err() {
        return None;
    }

    let dir = std::env::temp_dir().join(format!("lunalux-header-sync-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let source = dir.join("probe.c");
    let binary = dir.join("probe");
    std::fs::write(&source, PROBE).expect("writes the probe");

    let include = concat!(env!("CARGO_MANIFEST_DIR"), "/include");
    let built = Command::new(&cc)
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Werror")
        .arg("-I")
        .arg(include)
        .arg("-o")
        .arg(&binary)
        .arg(&source)
        .output()
        .expect("the compiler runs");
    assert!(
        built.status.success(),
        "the header does not compile as C11 with -Wall -Werror:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );

    let run = Command::new(&binary).output().expect("the probe runs");
    assert!(run.status.success(), "the probe exited non-zero");
    let text = String::from_utf8(run.stdout).expect("probe output is text");
    let _ = std::fs::remove_dir_all(&dir);

    Some(
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_string(), v.trim().parse::<i64>().expect("a number")))
            .collect(),
    )
}

#[test]
fn the_rust_mirror_has_the_same_layout_as_the_c_header() {
    let Some(c) = c_facts() else {
        eprintln!("no C compiler on this machine: header layout not cross-checked");
        return;
    };

    let get = |key: &str| -> i64 {
        *c.get(key)
            .unwrap_or_else(|| panic!("the probe printed no `{key}`"))
    };

    assert_eq!(
        get("abi_version"),
        i64::from(lunalux_codec_host::abi::ABI_VERSION)
    );
    assert_eq!(
        get("max_planes"),
        lunalux_codec_host::abi::MAX_PLANES as i64
    );
    assert_eq!(
        get("max_surfaces"),
        lunalux_codec_host::abi::MAX_SURFACES as i64
    );

    // The constants, not just the layout.
    for (key, value) in [
        ("chroma.444", lunalux_codec_host::abi::CHROMA_444 as i64),
        ("chroma.420", lunalux_codec_host::abi::CHROMA_420 as i64),
        ("chroma.422", lunalux_codec_host::abi::CHROMA_422 as i64),
        (
            "result.short_buffer",
            lunalux_codec_host::abi::ERR_SHORT_BUFFER as i64,
        ),
        (
            "result.corrupt_packet",
            lunalux_codec_host::abi::ERR_CORRUPT_PACKET as i64,
        ),
        (
            "result.backend",
            lunalux_codec_host::abi::ERR_BACKEND as i64,
        ),
    ] {
        assert_eq!(get(key), value, "{key}");
    }

    // Frame.
    assert_eq!(get("size.lunalux_codec_frame"), size_of::<Frame>() as i64);
    assert_eq!(get("align.lunalux_codec_frame"), align_of::<Frame>() as i64);
    assert_eq!(
        get("offset.lunalux_codec_frame.kind"),
        offset_of!(Frame, kind) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.width"),
        offset_of!(Frame, width) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.height"),
        offset_of!(Frame, height) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.chroma"),
        offset_of!(Frame, chroma) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.depth"),
        offset_of!(Frame, depth) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.plane_count"),
        offset_of!(Frame, plane_count) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.planes"),
        offset_of!(Frame, planes) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.strides"),
        offset_of!(Frame, strides) as i64
    );
    assert_eq!(
        get("offset.lunalux_codec_frame.surfaces"),
        offset_of!(Frame, surfaces) as i64
    );

    // Ruling 10's plane: 40 bytes, no implicit padding — the ratified
    // text says so, and a mirror that disagreed would hand a plugin a
    // pitch where it reads a modifier.
    assert_eq!(
        get("frame.dmabuf"),
        lunalux_codec_host::abi::FRAME_DMABUF as i64
    );
    assert_eq!(get("size.lunalux_codec_dmabuf_plane"), 40);
    assert_eq!(
        get("size.lunalux_codec_dmabuf_plane"),
        size_of::<DmabufPlane>() as i64
    );
    assert_eq!(
        get("align.lunalux_codec_dmabuf_plane"),
        align_of::<DmabufPlane>() as i64
    );
    for (key, offset) in [
        ("struct_size", offset_of!(DmabufPlane, struct_size)),
        ("fd", offset_of!(DmabufPlane, fd)),
        ("offset", offset_of!(DmabufPlane, offset)),
        ("pitch", offset_of!(DmabufPlane, pitch)),
        ("modifier", offset_of!(DmabufPlane, modifier)),
        (
            "acquire_fence_fd",
            offset_of!(DmabufPlane, acquire_fence_fd),
        ),
        ("reserved", offset_of!(DmabufPlane, reserved)),
    ] {
        assert_eq!(
            get(&format!("offset.lunalux_codec_dmabuf_plane.{key}")),
            offset as i64,
            "dmabuf_plane.{key}"
        );
    }

    // Config.
    assert_eq!(get("size.lunalux_codec_config"), size_of::<Config>() as i64);
    assert_eq!(
        get("align.lunalux_codec_config"),
        align_of::<Config>() as i64
    );
    for (key, offset) in [
        ("width", offset_of!(Config, width)),
        ("height", offset_of!(Config, height)),
        ("chroma", offset_of!(Config, chroma)),
        ("depth", offset_of!(Config, depth)),
        ("bpp_x1000", offset_of!(Config, bpp_x1000)),
        ("frame_rate_num", offset_of!(Config, frame_rate_num)),
        ("frame_rate_den", offset_of!(Config, frame_rate_den)),
        ("packet_boundary", offset_of!(Config, packet_boundary)),
    ] {
        assert_eq!(
            get(&format!("offset.lunalux_codec_config.{key}")),
            offset as i64,
            "config.{key}"
        );
    }

    // The describe struct, whose function-pointer half is where a
    // mis-ordered entry point would hide.
    assert_eq!(get("size.lunalux_codec_v1"), size_of::<CodecV1>() as i64);
    assert_eq!(get("align.lunalux_codec_v1"), align_of::<CodecV1>() as i64);
    for (key, offset) in [
        ("abi_version", offset_of!(CodecV1, abi_version)),
        ("capabilities", offset_of!(CodecV1, capabilities)),
        ("chroma_mask", offset_of!(CodecV1, chroma_mask)),
        ("depth_mask", offset_of!(CodecV1, depth_mask)),
        ("codec_id", offset_of!(CodecV1, codec_id)),
        ("media_subtype", offset_of!(CodecV1, media_subtype)),
        ("display_name", offset_of!(CodecV1, display_name)),
        ("plugin_version", offset_of!(CodecV1, plugin_version)),
        ("encoder_create", offset_of!(CodecV1, encoder_create)),
        ("encoder_destroy", offset_of!(CodecV1, encoder_destroy)),
        ("encode_begin", offset_of!(CodecV1, encode_begin)),
        ("encode_take", offset_of!(CodecV1, encode_take)),
        ("decoder_create", offset_of!(CodecV1, decoder_create)),
        ("decoder_destroy", offset_of!(CodecV1, decoder_destroy)),
        ("decode_packet", offset_of!(CodecV1, decode_packet)),
        ("decode_finish", offset_of!(CodecV1, decode_finish)),
        (
            "encoder_last_error",
            offset_of!(CodecV1, encoder_last_error),
        ),
        (
            "decoder_last_error",
            offset_of!(CodecV1, decoder_last_error),
        ),
        ("create_error", offset_of!(CodecV1, create_error)),
    ] {
        assert_eq!(
            get(&format!("offset.lunalux_codec_v1.{key}")),
            offset as i64,
            "lunalux_codec_v1.{key} — a mis-ordered entry point is a host \
             calling one function and a plugin running another"
        );
    }
}
