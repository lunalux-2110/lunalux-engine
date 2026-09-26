/* LunaLux 2110 — the codec plugin ABI, version 1.
 *
 * The contract prose is `lunalux-meta/interfaces/codec-plugin.md`; this
 * file is its exact spelling, and it is the artifact both halves build
 * against — the host in `lunalux-codec-host`, and every plugin, starting
 * with `lunalux-codec-pyrowave`.
 *
 * WRITTEN BY HAND, not generated. `lunalux.h` is cbindgen output because
 * its Rust side is the definition; here the *header* is the definition —
 * a plugin may be written in C, C++, Zig or anything else that speaks the
 * C ABI, and none of those would read a Rust crate. The Rust mirror lives
 * in `src/abi.rs` and is kept in sync by a test that compares every size,
 * alignment and field offset against this file's layout.
 *
 * RECONCILED 2026-09-14 (C-04) against `codec-plugin.md`'s Rulings
 * section. C-02 wrote this header and C-03 wrote a provisional copy, in
 * parallel, against prose that did not reach every spelling; the architect
 * ruled on all seven divergences and this file is both halves' single
 * answer. Each ruling is cited at the declaration it governs, so that a
 * future reader can tell a ruled decision from a free one.
 *
 * Licensed MIT OR Apache-2.0. A plugin author takes neither licence by
 * implementing this interface: ADR 0015's whole point is that the
 * licensing question lands at this boundary and not inside it.
 *
 * ===================================================================
 * How a plugin is loaded
 * ===================================================================
 *
 * A plugin is a dynamic library exporting exactly ONE symbol:
 *
 *     const lunalux_codec_v1 *lunalux_codec_describe_v1(void);
 *
 * Everything else — creating an encoder, taking packets, decoding — hangs
 * off the function pointers in the struct that call returns (RULING 2).
 * One symbol rather than a dozen because that is what makes rule 4
 * (versioning is additive) true in practice: a v2 is a second exported
 * symbol returning a different struct, and a host can speak both without
 * a plugin having to guess which it is talking to.
 *
 * The host calls describe once at load time and checks `abi_version`. A
 * version it does not speak means the plugin is SKIPPED AND NAMED in the
 * log — never loaded hopefully, never guessed at.
 *
 * ===================================================================
 * Ownership
 * ===================================================================
 *
 * 1. The host owns every buffer it passes in; the plugin must not keep a
 *    pointer past the call it arrived on.
 * 2. Everything reachable from `lunalux_codec_v1` — the strings, the
 *    struct itself — belongs to the plugin and must have STATIC lifetime.
 *    The host never frees any of it.
 * 3. Coded packets are copied into host-provided buffers. One memcpy is
 *    the toll this boundary charges.
 * 4. No callbacks cross the boundary in either direction. The host owns
 *    every thread; a plugin must not create one that calls back in.
 *
 * ===================================================================
 * Sample layout  (RULING 3)
 * ===================================================================
 *
 * Every sample a frame carries is one unit per component per position:
 *
 *   -  8-bit: one `uint8_t`.
 *   - 10-bit: one `uint16_t`, native endian, **normalized over the full
 *     16-bit range** — `c << 6 | c >> 4` on the way in, `>> 6` on the way
 *     out. That is bit replication, which is exact in both directions.
 *
 * Full-range and not right-justified because it is the only layout that
 * costs nothing on either side: it is what an `R16Unorm` texture and an
 * IOSurface of 2-byte elements already mean, so no pass over the pixels
 * happens at the boundary. A host that hands over right-justified codes
 * gets a picture at 1/64 amplitude — loud rather than subtle, which is
 * the point.
 *
 * **A consequence worth stating plainly, because it is not obvious:** a
 * bit-packed wire format is NOT a frame this ABI can carry. ST 2110-20's
 * 4:2:2 10-bit pixel group is 40 bits of `cb y0 cr y1` sliced into five
 * octets (RFC 4175 §4.3) and contains no 16-bit sample anywhere. Whatever
 * unpacks those pgroups into samples does so BEFORE this boundary.
 *
 * ===================================================================
 * Error reporting  (RULING 6)
 * ===================================================================
 *
 * Integer-returning entry points return >= 0 on success — a count or a
 * length — and a negative `lunalux_codec_result` on failure. Calls with
 * nothing to count return `LUNALUX_CODEC_OK`, which is zero.
 * Pointer-returning ones return NULL. Three calls give the reason:
 *
 *   - `encoder_last_error(instance)` / `decoder_last_error(instance)` for
 *     a failure on a live instance. Two calls rather than one because C
 *     has no common type over two opaque instance kinds to spell it with.
 *   - `create_error()` for a create that returned no instance, which is
 *     the one failure with nowhere to hang an error off.
 *
 * A returned string is valid until the next call on that instance (or,
 * for `create_error`, until the next create). The host copies it before
 * doing anything else. None of the three ever returns NULL: "no error" is
 * a string like any other.
 */

#ifndef LUNALUX_CODEC_H
#define LUNALUX_CODEC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The ABI version this header describes. */
#define LUNALUX_CODEC_ABI_VERSION 1u

/* ---------------------------------------------------------------- */
/* Capability flags — `lunalux_codec_v1.capabilities`                */
/* ---------------------------------------------------------------- */

/* The plugin can encode. `encoder_create` and the two encode calls must
 * be non-NULL. */
#define LUNALUX_CODEC_CAP_ENCODE        (1u << 0)
/* The plugin can decode. `decoder_create` and the two decode calls must
 * be non-NULL. */
#define LUNALUX_CODEC_CAP_DECODE        (1u << 1)
/* The plugin accepts a frame whose `kind` is a platform surface. This is
 * the ADR 0025 path: a producer whose pixels are already on the GPU hands
 * the surfaces over and no one pays the staging copy. */
#define LUNALUX_CODEC_CAP_SURFACE       (1u << 2)
/* The plugin accepts a frame whose `kind` is host planes. A plugin that
 * declares neither this nor CAP_SURFACE is refused at load: it could not
 * be given a frame at all. */
#define LUNALUX_CODEC_CAP_HOST_PLANES   (1u << 3)

/* ---------------------------------------------------------------- */
/* Chroma and depth — masks in `describe`, single values elsewhere   */
/* ---------------------------------------------------------------- */

/* Chroma structure. One set of constants serves three jobs: a mask in
 * `describe`, a single value in a config, and a single value on a frame.
 *
 * RULING 1: **`LUNALUX_CODEC_CHROMA_422` exists**, and it is a third mask
 * bit rather than a re-spelling of the other two — additive, which is what
 * rule 4 protects. C-02 raised the gap and recommended exactly this; the
 * architect adopted it.
 *
 * The two places this value appears mean DIFFERENT things, and conflating
 * them is the wrong-pixels failure this ruling exists to prevent:
 *
 *   - `lunalux_codec_config.chroma` is **what the codec is configured to
 *     produce** — the structure its bitstream carries.
 *   - `lunalux_codec_frame.chroma` is **what the bytes are**, never what
 *     the codec was configured with.
 *
 * So a plugin whose bitstream has no 4:2:2 (PyroWave: one bit, 420 or
 * 444) still advertises 422 in `chroma_mask` and converts internally —
 * C-01 measured that conversion exactly invertible, which is what makes
 * 4:4:4 the honest carriage for a 4:2:2 source. A host hands over a frame
 * whose `chroma` a plugin did NOT advertise at its peril: the plugin
 * refuses it by name. A configuration refusal on a first run, never wrong
 * pixels silently.
 *
 * `chroma_mask` is therefore the set of chroma a FRAME may be in. A codec
 * that can be *configured* 444 and *fed* 422 advertises both bits. */
#define LUNALUX_CODEC_CHROMA_444        (1u << 0)
#define LUNALUX_CODEC_CHROMA_420        (1u << 1)
#define LUNALUX_CODEC_CHROMA_422        (1u << 2)

#define LUNALUX_CODEC_DEPTH_8           (1u << 0)
#define LUNALUX_CODEC_DEPTH_10          (1u << 1)
#define LUNALUX_CODEC_DEPTH_12          (1u << 2)

/* ---------------------------------------------------------------- */
/* Results  (RULING 6 — the convention C-03 built, ratified)         */
/* ---------------------------------------------------------------- */

/* Zero is success and every error is negative, as in `lunalux.h`.
 *
 * The sentinel pins the enum to `int`, so a `lunalux_codec_result` and the
 * `int32_t` the vtable's entry points return are the same 4 bytes. The
 * vtable spells them `int32_t` because half of those calls return a count
 * or a length in the same slot, and one type across the whole table is
 * what keeps `tests/header_sync.rs` able to check it. */
typedef enum lunalux_codec_result
{
    LUNALUX_CODEC_OK = 0,

    /* A required pointer argument was null. */
    LUNALUX_CODEC_ERR_NULL_ARG = -1,
    /* An instance handle was not one this plugin handed out, or was
     * already destroyed. Refused, never dereferenced (rule 3). */
    LUNALUX_CODEC_ERR_BAD_HANDLE = -2,
    /* A field of the config or the frame is out of range, or names
     * something the plugin did not declare in `describe`. A frame whose
     * `chroma` is not in `chroma_mask` lands here (RULING 1). */
    LUNALUX_CODEC_ERR_UNSUPPORTED = -3,
    /* A host-provided buffer was too small. `last_error` names it, with
     * the size it needed. */
    LUNALUX_CODEC_ERR_SHORT_BUFFER = -4,
    /* A packet index was outside the range `encode_begin` reported. */
    LUNALUX_CODEC_ERR_RANGE = -5,
    /* `encode_take` before `encode_begin`, or a call out of order. */
    LUNALUX_CODEC_ERR_SEQUENCE = -6,
    /* A pushed packet did not parse. NOT fatal: the frame still decodes,
     * with whatever the packet carried missing (loss tolerance by
     * contract). The host may count these. */
    LUNALUX_CODEC_ERR_CORRUPT_PACKET = -7,
    /* Out of memory, or a GPU allocation failed. */
    LUNALUX_CODEC_ERR_NO_MEMORY = -8,
    /* The codec backend refused, and `last_error` carries its words. */
    LUNALUX_CODEC_ERR_BACKEND = -9,

    LUNALUX_CODEC_RESULT_INT_MAX = 0x7fffffff
} lunalux_codec_result;

/* ---------------------------------------------------------------- */
/* Frames                                                            */
/* ---------------------------------------------------------------- */

/* Which storage a frame is in.
 *
 * RULING 5 closes this doc's own open spelling: `IOSURFACE` is the Darwin
 * one and today's only one; the next platform takes the next number and no
 * existing value moves. */
#define LUNALUX_CODEC_FRAME_HOST_PLANES 0u
#define LUNALUX_CODEC_FRAME_IOSURFACE   1u
/* RULING 10 (ADR 0029): the Linux one. Each `surfaces[i]` points at one
 * `lunalux_codec_dmabuf_plane`, defined below the frame struct. */
#define LUNALUX_CODEC_FRAME_DMABUF      2u

/* Planes a frame may carry in host memory. Four covers Y/Cb/Cr plus
 * alpha; nothing this project transports needs more, and a fixed array
 * keeps the struct plain C with no allocation on either side. */
#define LUNALUX_CODEC_MAX_PLANES 4

/* Platform surfaces a frame may carry.
 *
 * RULING 5: platform surfaces are **per-plane**, `void *surfaces[3]`. A
 * planar codec takes planar surfaces; one packed surface would have
 * forced a second vendored patch on PyroWave, whose GPU entry point takes
 * three `IOSurfaceRef`s (`pyrowave_gpu_input.planes[3]`).
 *
 * Three and not MAX_PLANES: the ruling says three, and this file follows
 * the ruling rather than tidying it. The asymmetry is real and means an
 * alpha plane can cross in host memory but not as a surface — no producer
 * this engine has needs that, and widening it later is additive. */
#define LUNALUX_CODEC_MAX_SURFACES 3

/* One frame handed across the boundary, in either storage.
 *
 * One struct rather than a union, so that a language binding that cannot
 * express a C union can still describe it exactly. Fields belonging to
 * the other `kind` are zero and must be ignored.
 *
 * For HOST_PLANES: `plane_count` entries of `planes`/`strides` are valid,
 * each plane being as many rows as its component has (`height` for luma,
 * and the chroma-subsampled height for chroma) of `strides[i]` bytes.
 * For IOSURFACE: `surfaces` holds one `IOSurfaceRef` per plane, borrowed
 * for the duration of the call — a plugin that wants one longer calls
 * `CFRetain` itself. For DMABUF: one `lunalux_codec_dmabuf_plane *` per
 * plane, likewise borrowed (see that struct).
 *
 * `planes` is `uint8_t *` and not `const uint8_t *` because one struct
 * serves both directions and `decode_finish` writes through it. **An
 * encode input is read-only**: a plugin that writes into the frame it was
 * given for `encode_begin` is breaking this contract, not using it.
 *
 * `chroma` is **what these bytes are** (RULING 1) — see the CHROMA_*
 * constants. `depth` says how wide a sample is; the layout is RULING 3's,
 * documented at the top of this file. Between them they fix the meaning
 * of every byte `planes`/`surfaces` point at, which is the property that
 * makes a frame readable by a plugin that did not produce it.
 */
typedef struct lunalux_codec_frame {
    uint32_t kind;            /* LUNALUX_CODEC_FRAME_* */
    uint32_t width;
    uint32_t height;
    uint32_t chroma;          /* one LUNALUX_CODEC_CHROMA_* value */
    uint32_t depth;           /* one LUNALUX_CODEC_DEPTH_* value */
    uint32_t plane_count;     /* HOST_PLANES only; 0 otherwise */
    uint8_t *planes[LUNALUX_CODEC_MAX_PLANES];   /* HOST_PLANES only */
    size_t   strides[LUNALUX_CODEC_MAX_PLANES];  /* bytes per row */
    void    *surfaces[LUNALUX_CODEC_MAX_SURFACES]; /* IOSURFACE, DMABUF */
} lunalux_codec_frame;

/* One plane of a DMABUF frame (RULING 10; the struct C-11 built and the
 * architect ratified on 2026-09-22, folded into this header by LX-09, the
 * first engine host to hand one over).
 *
 *     lunalux_codec_dmabuf_plane planes[3] = { ... };
 *     frame.kind = LUNALUX_CODEC_FRAME_DMABUF;
 *     frame.plane_count = 0;
 *     frame.surfaces[0] = &planes[0];   (and [1], [2])
 *
 * A dma-buf and not a GPU API handle, so the ABI names no GPU API
 * (ADR 0029 section 1) and no pixel format: only a pitch, with the sample
 * width implied by `depth` (RULING 3 -- 10-bit is one uint16_t normalized
 * over the full 16-bit range) and the plane's extent by `width`, `height`
 * and `chroma`, exactly as for host planes.
 *
 *  - `fd` is **borrowed** (section 4). The host owns and closes it; a
 *    plugin that needs the buffer past the call duplicates it first.
 *  - `modifier` is a property of the frame: every plane of one frame
 *    carries the same value, and a plugin refuses a frame whose planes
 *    disagree, by name.
 *  - `acquire_fence_fd` is likewise per frame: -1 means the producer's
 *    writes have completed; otherwise a borrowed sync_file the plugin
 *    waits on before reading (Vulkan does not wait on a dma-buf's implicit
 *    fence). For a decode target the host passes -1.
 *  - `struct_size` is `sizeof(lunalux_codec_dmabuf_plane)`: this struct is
 *    reached through a `void *`, where no compiler checks the two sides
 *    agree, so a plugin refuses a size it does not know by name.
 *
 * A plugin advertises that it takes this kind by setting CAP_SURFACE in
 * `describe` on Linux, only when it can import at runtime. */
typedef struct lunalux_codec_dmabuf_plane {
    uint32_t struct_size;      /* = sizeof(lunalux_codec_dmabuf_plane) */
    int32_t  fd;               /* borrowed; the plugin never closes it */
    uint64_t offset;           /* first byte of this plane in the buffer */
    uint64_t pitch;            /* bytes per row, never samples */
    uint64_t modifier;         /* DRM format modifier; per FRAME */
    int32_t  acquire_fence_fd; /* sync_file, or -1; per FRAME; borrowed */
    int32_t  reserved;         /* must be 0 */
} lunalux_codec_dmabuf_plane;  /* 40 bytes, no implicit padding */

/* ---------------------------------------------------------------- */
/* Instance configuration                                            */
/* ---------------------------------------------------------------- */

/* What an encoder or decoder instance is being asked to do.
 *
 * `bpp_x1000` is the target bits per pixel times 1000, as an integer, so
 * that the boundary carries no floating point: 0.4 bpp is 400, 6.0 bpp is
 * 6000. A decoder ignores it. Zero means "the codec's own default".
 *
 * `chroma` here is **what the codec is configured to produce** — the
 * structure of its bitstream — which is not necessarily the chroma of the
 * frames it will be handed (RULING 1; see the CHROMA_* constants).
 */
typedef struct lunalux_codec_config {
    uint32_t width;
    uint32_t height;
    uint32_t chroma;          /* one LUNALUX_CODEC_CHROMA_* value */
    uint32_t depth;           /* one LUNALUX_CODEC_DEPTH_* value */
    uint32_t bpp_x1000;       /* target bits per pixel × 1000; 0 = default */
    uint32_t frame_rate_num;
    uint32_t frame_rate_den;

    /* Bytes the encoder should aim to fit one coded packet into.
     *
     * RULING 4: this **joins the config** because it is a property of the
     * path, not of the codec — it follows the MTU, and TR-06's jumbo lever
     * moves it from 1200 to 8000, which C-01 measured as the difference
     * between 51 oversized packets per frame and none. The host passes the
     * session's payload boundary: the same number the packetizer uses.
     *
     * It is a request, not a guarantee. A coded block is the smallest unit
     * a packet can carry, so a packet may come back LARGER than this —
     * C-01 measured 1592 bytes against a 1200-byte ask. Splitting such a
     * packet is the payload format's job (ADR 0026 §2). A decoder ignores
     * this field; zero asks for the codec's own default. */
    uint32_t packet_boundary;
} lunalux_codec_config;

/* ---------------------------------------------------------------- */
/* Instance handles                                                  */
/* ---------------------------------------------------------------- */

/* Opaque, and two distinct types rather than one `void *`, which is what
 * lets `encoder_last_error` and `decoder_last_error` be two separately
 * typed calls (RULING 6) instead of one call a caller can pass the wrong
 * kind of instance to. */
typedef struct lunalux_codec_encoder_opaque *lunalux_codec_encoder;
typedef struct lunalux_codec_decoder_opaque *lunalux_codec_decoder;

/* ---------------------------------------------------------------- */
/* The one struct the one exported symbol returns                    */
/* ---------------------------------------------------------------- */

typedef struct lunalux_codec_v1 {
    /* Must equal LUNALUX_CODEC_ABI_VERSION. Checked first, before any
     * other field is read: a struct from a version we do not speak has
     * no fields we may assume the meaning of. */
    uint32_t abi_version;

    /* Capability flags, LUNALUX_CODEC_CAP_*. */
    uint32_t capabilities;

    /* Chroma structures a FRAME handed to this codec may be in, as a mask
     * of LUNALUX_CODEC_CHROMA_* (RULING 1). */
    uint32_t chroma_mask;

    /* Bit depths this codec can be configured with, as a mask of
     * LUNALUX_CODEC_DEPTH_*. */
    uint32_t depth_mask;

    /* Stable machine identity, e.g. "pyrowave". ASCII, no spaces. This is
     * what a configuration file names and what a log line prints. */
    const char *codec_id;

    /* The SDP media subtype this codec answers to, without the "video/"
     * — "pyrowave" for `video/pyrowave`. Usually but not necessarily the
     * same string as `codec_id`: a codec may answer to a registered
     * subtype whose name is not its own. */
    const char *media_subtype;

    /* What a human reads, e.g. "PyroWave (Metal)". */
    const char *display_name;

    /* The plugin's own version, its spelling entirely its own business. */
    const char *plugin_version;

    /* ---- encoder ---------------------------------------------- */

    /* Returns an opaque instance, or NULL (see `create_error`). */
    lunalux_codec_encoder (*encoder_create)(const lunalux_codec_config *config);
    /* Destroys an instance. Must tolerate NULL as a no-op, and must
     * tolerate a handle it did not hand out — which is what makes a
     * double destroy a no-op rather than a crash (rule 3). */
    void (*encoder_destroy)(lunalux_codec_encoder instance);

    /* Encode is two calls, because the ST 2110-21 pacer needs to know how
     * many packets a frame will take BEFORE any of them is sent (ADR 0026
     * decision 2). `encode_begin` does the work and reports the count;
     * `encode_take` copies packet payloads out one at a time.
     *
     * Returns the packet count (>= 0) or a negative lunalux_codec_result.
     *
     * RULING 7: `encode_begin` reports **no per-frame byte total**. The
     * first open question in `codec-plugin.md` is closed *no* until CBR
     * padding produces a real caller — the sender builds its grid from the
     * datagram count, which it derives itself. */
    int32_t (*encode_begin)(lunalux_codec_encoder instance,
                            const lunalux_codec_frame *frame);

    /* Copies packet `index` (0 .. count-1 from the last `encode_begin`)
     * into `buf`, which holds `cap` bytes. Returns bytes written, or
     * LUNALUX_CODEC_ERR_SHORT_BUFFER if `cap` is too small — in which case
     * the host may retry the same index with a bigger buffer, and
     * `last_error` names the size it needed.
     *
     * Every byte written is bitstream or zero. A packet carries no
     * uninitialised memory: padding a coded block does not fill is zeroed,
     * because a datagram is a place process memory must never leak to
     * (ADR 0026's 2026-09-14 consequences). */
    int32_t (*encode_take)(lunalux_codec_encoder instance, uint32_t index,
                           uint8_t *buf, size_t cap);

    /* ---- decoder ---------------------------------------------- */

    lunalux_codec_decoder (*decoder_create)(const lunalux_codec_config *config);
    void (*decoder_destroy)(lunalux_codec_decoder instance);

    /* Offers one coded packet, as produced by `encode_take` on the far
     * end. May be called any number of times before `decode_finish`, in
     * any order, with any number of the frame's packets MISSING — loss
     * tolerance is contractual, not best-effort.
     *
     * Returns LUNALUX_CODEC_OK or a negative lunalux_codec_result. A
     * packet the codec cannot make sense of is
     * LUNALUX_CODEC_ERR_CORRUPT_PACKET — a counter for the host, not a
     * failure of the frame, and never a crash. */
    int32_t (*decode_packet)(lunalux_codec_decoder instance,
                             const uint8_t *buf, size_t len);

    /* Produces the frame from whatever packets arrived and resets the
     * instance for the next frame.
     *
     * `frame_out` is a host-owned frame the plugin WRITES INTO: the host
     * fills in kind, geometry and plane pointers/strides (or the
     * surfaces), and the plugin puts pixels there. Regions no packet
     * covered must be filled DETERMINISTICALLY — the same input must
     * always give the same output — and never left as whatever was in the
     * buffer. A torn frame is not an acceptable outcome of loss.
     *
     * Returns LUNALUX_CODEC_OK or a negative lunalux_codec_result. */
    int32_t (*decode_finish)(lunalux_codec_decoder instance,
                             lunalux_codec_frame *frame_out);

    /* ---- diagnostics  (RULING 6) ------------------------------ */

    /* Why the last call on this instance failed. Never NULL: "no error"
     * is a string like any other. Valid until the next call on that
     * instance. Two calls because C cannot spell one over two opaque
     * instance types. */
    const char *(*encoder_last_error)(lunalux_codec_encoder instance);
    const char *(*decoder_last_error)(lunalux_codec_decoder instance);

    /* Why the last `encoder_create`/`decoder_create` returned NULL — the
     * one failure with no instance to hang an error off. Valid until the
     * next create. Never NULL. */
    const char *(*create_error)(void);
} lunalux_codec_v1;

/* The one exported symbol. Returns a pointer to a static struct that
 * outlives the library's presence in the address space. */
const lunalux_codec_v1 *lunalux_codec_describe_v1(void);

/* The symbol's name, for a host doing the lookup by string. */
#define LUNALUX_CODEC_DESCRIBE_SYMBOL "lunalux_codec_describe_v1"

/* The signature, so a host need not spell it out to cast a `dlsym`. */
typedef const lunalux_codec_v1 *(*lunalux_codec_describe_v1_fn)(void);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* LUNALUX_CODEC_H */
