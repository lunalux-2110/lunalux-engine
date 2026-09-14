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
 * off the function pointers in the struct that call returns. One symbol
 * rather than a dozen because that is what makes rule 4 (versioning is
 * additive) true in practice: a v2 is a second exported symbol returning
 * a different struct, and a host can speak both without a plugin having
 * to guess which it is talking to.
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
 * Error reporting
 * ===================================================================
 *
 * Integer-returning entry points return >= 0 on success and one of the
 * LUNALUX_CODEC_ERR_* values below on failure. Pointer-returning ones
 * return NULL. Either way `last_error` gives a human-readable reason:
 *
 *   - `last_error(instance)` for a failure on a live instance;
 *   - `last_error(NULL)` for a failure that happened before an instance
 *     existed, i.e. `encoder_create`/`decoder_create` returning NULL.
 *
 * The returned string is valid until the next call on that instance (or,
 * for the NULL form, until the next create on any thread). The host
 * copies it before doing anything else.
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
 * the surface over and no one pays the staging copy. */
#define LUNALUX_CODEC_CAP_SURFACE       (1u << 2)
/* The plugin accepts a frame whose `kind` is host planes. A plugin that
 * declares neither this nor CAP_SURFACE is refused at load: it could not
 * be given a frame at all. */
#define LUNALUX_CODEC_CAP_HOST_PLANES   (1u << 3)

/* ---------------------------------------------------------------- */
/* Chroma and depth — masks in `describe`, single values in a config */
/* ---------------------------------------------------------------- */

#define LUNALUX_CODEC_CHROMA_444        (1u << 0)
#define LUNALUX_CODEC_CHROMA_420        (1u << 1)

#define LUNALUX_CODEC_DEPTH_8           (1u << 0)
#define LUNALUX_CODEC_DEPTH_10          (1u << 1)
#define LUNALUX_CODEC_DEPTH_12          (1u << 2)

/* ---------------------------------------------------------------- */
/* Errors                                                           */
/* ---------------------------------------------------------------- */

#define LUNALUX_CODEC_ERR_ARGUMENT     (-1)  /* null or nonsensical argument */
#define LUNALUX_CODEC_ERR_UNSUPPORTED  (-2)  /* a configuration this codec cannot do */
#define LUNALUX_CODEC_ERR_BUFFER       (-3)  /* the host's buffer is too small */
#define LUNALUX_CODEC_ERR_STATE        (-4)  /* called out of order (take before begin, …) */
#define LUNALUX_CODEC_ERR_INTERNAL     (-5)  /* the codec itself failed */

/* ---------------------------------------------------------------- */
/* Frames                                                            */
/* ---------------------------------------------------------------- */

/* Which storage a frame is in.
 *
 * Open until STABLE (codec-plugin.md): the exact platform-surface
 * spelling. `IOSURFACE` is the Darwin one and today's only one; the next
 * platform takes the next number and no existing value moves. */
#define LUNALUX_CODEC_FRAME_HOST_PLANES 0u
#define LUNALUX_CODEC_FRAME_IOSURFACE   1u

/* Planes a frame may carry. Four covers Y/Cb/Cr plus alpha; nothing this
 * project transports needs more, and a fixed array keeps the struct plain
 * C with no allocation on either side. */
#define LUNALUX_CODEC_MAX_PLANES 4

/* One frame handed across the boundary, in either storage.
 *
 * One struct rather than a union, so that a language binding that cannot
 * express a C union can still describe it exactly. Fields belonging to
 * the other `kind` are zero and must be ignored.
 *
 * For HOST_PLANES: `plane_count` entries of `planes`/`strides` are valid,
 * each plane being `height` (or the chroma-subsampled height) rows of
 * `strides[i]` bytes. For IOSURFACE: `surface` is an `IOSurfaceRef`,
 * borrowed for the duration of the call — a plugin that wants it longer
 * calls `CFRetain` itself.
 *
 * `planes` is `uint8_t *` and not `const uint8_t *` because one struct
 * serves both directions and `decode_finish` writes through it. **An
 * encode input is read-only**: a plugin that writes into the frame it was
 * given for `encode_begin` is breaking this contract, not using it.
 *
 * OPEN (codec-plugin.md, "Open until STABLE"): `chroma` here is one of
 * the CHROMA_* values, and v1 has only 4:4:4 and 4:2:0 — which is what
 * PyroWave's bitstream carries. **LunaLux's wire format is 4:2:2**, so
 * there is currently no way to label a wire-native frame, and the two
 * readings of this field (the frame's own sampling, or what the codec is
 * configured to produce) give different behaviour with no error in
 * between. C-02 raised this rather than choosing; see its SESSION-NOTES.
 * Until it is settled, a plugin should not compute a frame's size from
 * `chroma` alone.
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
    void    *surface;         /* IOSURFACE only; NULL otherwise */
} lunalux_codec_frame;

/* ---------------------------------------------------------------- */
/* Instance configuration                                            */
/* ---------------------------------------------------------------- */

/* What an encoder or decoder instance is being asked to do.
 *
 * `bpp_x1000` is the target bits per pixel times 1000, as an integer, so
 * that the boundary carries no floating point: 0.4 bpp is 400, 6.0 bpp is
 * 6000. A decoder ignores it. Zero means "the codec's own default".
 */
typedef struct lunalux_codec_config {
    uint32_t width;
    uint32_t height;
    uint32_t chroma;          /* one LUNALUX_CODEC_CHROMA_* value */
    uint32_t depth;           /* one LUNALUX_CODEC_DEPTH_* value */
    uint32_t bpp_x1000;       /* target bits per pixel × 1000; 0 = default */
    uint32_t frame_rate_num;
    uint32_t frame_rate_den;
    uint32_t reserved;        /* must be zero */
} lunalux_codec_config;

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

    /* Chroma structures this codec can be configured with, as a mask of
     * LUNALUX_CODEC_CHROMA_*. */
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

    /* Returns an opaque instance, or NULL (see `last_error(NULL)`). */
    void *(*encoder_create)(const lunalux_codec_config *config);
    /* Destroys an instance. Must tolerate NULL as a no-op, and must not
     * be called twice on the same pointer. */
    void (*encoder_destroy)(void *instance);

    /* Encode is two calls, because the ST 2110-21 pacer needs to know how
     * many packets a frame will take BEFORE any of them is sent (ADR 0026
     * decision 2). `encode_begin` does the work and reports the count;
     * `encode_take` copies packet payloads out one at a time.
     *
     * Returns the packet count (>= 0) or a LUNALUX_CODEC_ERR_* value. */
    int32_t (*encode_begin)(void *instance, const lunalux_codec_frame *frame);

    /* Copies packet `index` (0 .. count-1 from the last `encode_begin`)
     * into `buf`, which holds `cap` bytes. Returns bytes written, or
     * LUNALUX_CODEC_ERR_BUFFER if `cap` is too small — in which case the
     * host may retry the same index with a bigger buffer.
     *
     * NOTE (C-01, measured): a packet may be LARGER than the packet
     * boundary the encoder was configured with — 1592 bytes was observed
     * against a 1200-byte request. Splitting such a packet across RTP
     * packets is the host's job and is none of the plugin's business. */
    int32_t (*encode_take)(void *instance, uint32_t index, uint8_t *buf, size_t cap);

    /* ---- decoder ---------------------------------------------- */

    void *(*decoder_create)(const lunalux_codec_config *config);
    void (*decoder_destroy)(void *instance);

    /* Offers one coded packet, as produced by `encode_take` on the far
     * end. May be called any number of times before `decode_finish`, in
     * any order, with any number of the frame's packets MISSING — loss
     * tolerance is contractual, not best-effort.
     *
     * Returns 0 on success or a LUNALUX_CODEC_ERR_* value. A packet the
     * codec cannot make sense of is an error, not a crash. */
    int32_t (*decode_packet)(void *instance, const uint8_t *buf, size_t len);

    /* Produces the frame from whatever packets arrived and resets the
     * instance for the next frame.
     *
     * `frame_out` is a host-owned frame the plugin WRITES INTO: the host
     * fills in kind, geometry and plane pointers/strides (or the
     * surface), and the plugin puts pixels there. Regions no packet
     * covered must be filled DETERMINISTICALLY — the same input must
     * always give the same output — and never left as whatever was in the
     * buffer. A torn frame is not an acceptable outcome of loss.
     *
     * Returns 0 on success or a LUNALUX_CODEC_ERR_* value. */
    int32_t (*decode_finish)(void *instance, lunalux_codec_frame *frame_out);

    /* ---- diagnostics ------------------------------------------ */

    /* A human-readable reason for the last failure on `instance`, or on
     * the plugin itself when `instance` is NULL. Never returns NULL:
     * "no error" is a string like any other. Valid until the next call
     * on that instance. */
    const char *(*last_error)(void *instance);
} lunalux_codec_v1;

/* The one exported symbol. Returns a pointer to a static struct that
 * outlives the library's presence in the address space. */
const lunalux_codec_v1 *lunalux_codec_describe_v1(void);

/* The symbol's name, for a host doing the lookup by string. */
#define LUNALUX_CODEC_DESCRIBE_SYMBOL "lunalux_codec_describe_v1"

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* LUNALUX_CODEC_H */
