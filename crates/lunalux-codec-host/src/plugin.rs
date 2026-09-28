//! A loaded plugin, and the encoder and decoder instances it makes.
//!
//! This is where the C ABI stops and Rust's rules start again. Everything
//! below the surface of this module is a raw function pointer out of a
//! library the host did not write; everything above it is checked,
//! lifetime-bound and impossible to misuse from safe code.
//!
//! # Containment, v1
//!
//! `codec-plugin.md` rule 3 — "a plugin must not crash the engine" — and
//! it is explicit that v1's containment is **procedural, not process
//! isolation** (which it says not to build speculatively). Procedurally,
//! that means four habits, each of which has a test:
//!
//! 1. **Load-time validation.** A plugin's `describe` is checked before
//!    anything is called through it: ABI version, strings, and every entry
//!    point its own capability flags promise. A plugin that says it can
//!    encode and leaves `encode_begin` null is refused at load, by name,
//!    rather than at the first frame.
//! 2. **Per-call argument checks on our side of the line.** Null is never
//!    passed. A buffer's length is always sent with it. An index is always
//!    within the count the plugin itself reported.
//! 3. **Destroy exactly once.** An instance owns its pointer and destroys
//!    it in `Drop`; there is no safe way to destroy one twice, because
//!    there is no safe way to have two.
//! 4. **Results are checked, never assumed.** Every return is inspected
//!    and turned into a `Result` carrying the plugin's own `last_error`
//!    text.
//!
//! What this does *not* do is survive a plugin that segfaults. Nothing
//! short of a separate process does, and ADR 0015 budgeted that as a later
//! version's question.

use std::ffi::{c_char, c_void, CStr};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;

use crate::abi::{self, CodecV1};
use crate::error::CodecError;
use crate::frame::{CodecFrame, CodecFrameMut};
use crate::library::Library;

/// Chroma structure, as the ABI spells it.
///
/// Three values since ruling 1. Which one a given number means depends on
/// where it is read, and the distinction is the whole point of the ruling:
///
/// - on a [`CodecConfig`], it is **what the codec is configured to
///   produce** — the structure its bitstream carries. ADR 0026 decision 4
///   settles that for this engine: 4:4:4, never 4:2:0.
/// - on a frame, it is **what the bytes are**. This engine's frames are
///   wire-native, so that is [`Chroma::Yuv422`].
///
/// A plugin advertises, in `chroma_mask`, every chroma a *frame* handed to
/// it may be in — so PyroWave, whose bitstream has no 4:2:2 at all, still
/// advertises 422 and converts internally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    Yuv444,
    Yuv420,
    Yuv422,
}

impl Chroma {
    /// The ABI bit for this structure.
    pub fn bit(self) -> u32 {
        match self {
            Chroma::Yuv444 => abi::CHROMA_444,
            Chroma::Yuv420 => abi::CHROMA_420,
            Chroma::Yuv422 => abi::CHROMA_422,
        }
    }
}

impl std::fmt::Display for Chroma {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Chroma::Yuv444 => "4:4:4",
            Chroma::Yuv420 => "4:2:0",
            Chroma::Yuv422 => "4:2:2",
        })
    }
}

/// Bits per component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Eight,
    Ten,
    Twelve,
}

impl Depth {
    /// The ABI bit for this depth.
    pub fn bit(self) -> u32 {
        match self {
            Depth::Eight => abi::DEPTH_8,
            Depth::Ten => abi::DEPTH_10,
            Depth::Twelve => abi::DEPTH_12,
        }
    }

    /// Bits, as a number.
    pub fn bits(self) -> u8 {
        match self {
            Depth::Eight => 8,
            Depth::Ten => 10,
            Depth::Twelve => 12,
        }
    }
}

impl std::fmt::Display for Depth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-bit", self.bits())
    }
}

/// What an encoder or decoder instance is being asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecConfig {
    pub width: u32,
    pub height: u32,
    pub chroma: Chroma,
    pub depth: Depth,
    /// Target bits per pixel × 1000, as an integer — 400 is 0.4 bpp, the
    /// rate C-01 measured a luma ramp going transparent at. Zero asks for
    /// the codec's own default.
    pub bpp_x1000: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    /// Bytes to aim to fit one coded packet into — the session's payload
    /// boundary, which the host knows and the codec cannot (ruling 4).
    /// Zero asks for the codec's own default.
    pub packet_boundary: u32,
}

impl CodecConfig {
    fn to_abi(self) -> abi::Config {
        abi::Config {
            width: self.width,
            height: self.height,
            chroma: self.chroma.bit(),
            depth: self.depth.bit(),
            bpp_x1000: self.bpp_x1000,
            frame_rate_num: self.frame_rate_num,
            frame_rate_den: self.frame_rate_den,
            packet_boundary: self.packet_boundary,
        }
    }

    fn geometry(&self) -> String {
        format!(
            "{}x{} {} {} at {}/{}",
            self.width,
            self.height,
            self.chroma,
            self.depth,
            self.frame_rate_num,
            self.frame_rate_den
        )
    }
}

/// What a plugin says about itself — everything from `describe`, copied
/// into owned Rust values at load time.
///
/// Copied rather than borrowed on purpose: the strings live in the
/// library's memory, and a host holding `&str` into a library it might
/// unload would have exactly the lifetime bug this module exists to make
/// impossible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecInfo {
    /// Stable machine identity, e.g. `"pyrowave"`.
    pub codec_id: String,
    /// The SDP media subtype, without the `video/`.
    pub media_subtype: String,
    /// What a human reads.
    pub display_name: String,
    /// The plugin's own version string.
    pub plugin_version: String,
    /// Raw capability flags.
    pub capabilities: u32,
    /// Chroma structures this codec can be configured with.
    pub chroma: Vec<Chroma>,
    /// Bit depths this codec can be configured with.
    pub depths: Vec<Depth>,
    /// Where it was loaded from.
    pub path: PathBuf,
}

impl CodecInfo {
    pub fn can_encode(&self) -> bool {
        self.capabilities & abi::CAP_ENCODE != 0
    }

    pub fn can_decode(&self) -> bool {
        self.capabilities & abi::CAP_DECODE != 0
    }

    /// Whether a frame may be handed over as a platform surface — ADR
    /// 0025's path, and the reason a GPU producer pays nothing.
    pub fn accepts_surface(&self) -> bool {
        self.capabilities & abi::CAP_SURFACE != 0
    }

    /// Whether a frame may be handed over as host planes.
    pub fn accepts_host_planes(&self) -> bool {
        self.capabilities & abi::CAP_HOST_PLANES != 0
    }

    pub fn supports(&self, chroma: Chroma, depth: Depth) -> bool {
        self.chroma.contains(&chroma) && self.depths.contains(&depth)
    }
}

impl std::fmt::Display for CodecInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}) {} — video/{}",
            self.display_name, self.codec_id, self.plugin_version, self.media_subtype
        )
    }
}

/// The library plus its entry points, shared by the plugin and every
/// instance made from it so that nothing outlives the code behind it.
#[derive(Debug)]
pub(crate) struct PluginInner {
    api: CodecV1,
    codec_id: String,
    /// Every chroma a *frame* handed to this plugin may be in — the
    /// `chroma_mask` it advertised (ruling 1). Held here so an instance
    /// can refuse a frame by name without a second trip through
    /// `describe`.
    accepted_chroma: Vec<Chroma>,
    _library: Library,
}

// SAFETY: `CodecV1` is a bag of function pointers and `*const c_char`s
// into the library's read-only data. Neither is mutated; the library is
// `Send + Sync` for the reasons stated there. Whether calling *into* a
// plugin from two threads is safe is a different question, and the answer
// is that an `Encoder`/`Decoder` instance is never shared — each is owned
// by one session thread, which is what "the host owns every thread" means.
unsafe impl Send for PluginInner {}
unsafe impl Sync for PluginInner {}

/// Which of the two typed `last_error` calls a failure should be read
/// from (ruling 6).
#[derive(Debug, Clone, Copy)]
pub(crate) enum ErrorSource {
    Encoder,
    Decoder,
}

impl PluginInner {
    /// The plugin's `last_error` for a live instance, copied out
    /// immediately.
    fn last_error(&self, which: ErrorSource, instance: *mut c_void) -> String {
        let f = match which {
            ErrorSource::Encoder => self.api.encoder_last_error,
            ErrorSource::Decoder => self.api.decoder_last_error,
        };
        let Some(f) = f else {
            return "the plugin offers no error text".to_string();
        };
        // SAFETY: validated non-null at load, and `instance` is a live
        // instance of the matching kind from this plugin — which is what
        // makes the two typed calls safe to pick between here.
        Self::text(unsafe { f(instance) })
    }

    /// Why a create returned NULL. The one failure with no instance to
    /// hang an error off (ruling 6).
    fn create_error(&self) -> String {
        let Some(f) = self.api.create_error else {
            return "the plugin offers no error text".to_string();
        };
        // SAFETY: validated non-null at load and taking no arguments.
        Self::text(unsafe { f() })
    }

    /// Refuse, by name, a frame whose chroma this plugin did not
    /// advertise — **ruling 1's first-run refusal**.
    ///
    /// This is the check that turns the worst failure this boundary can
    /// have into the mildest one. `frame.chroma` says what the bytes are;
    /// a plugin that never advertised that structure would read them as
    /// something else and produce a picture that is wrong but not
    /// obviously wrong. Refusing here means a plugin author, or an
    /// operator with a codec that does not suit the path, finds out on the
    /// first frame with a message naming both sides of the disagreement.
    ///
    /// Checked on our side rather than left to the plugin for the reason
    /// `check_config` gives: a plugin is entitled to answer "unsupported"
    /// and this host would report that faithfully, but the message from
    /// *here* names what the codec does accept, which is what the reader
    /// needs in order to change something.
    fn check_frame_chroma(&self, chroma: Chroma) -> Result<(), CodecError> {
        if self.accepted_chroma.contains(&chroma) {
            return Ok(());
        }
        Err(CodecError::FrameChroma {
            codec: self.codec_id.clone(),
            found: chroma.to_string(),
            advertised: self
                .accepted_chroma
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" and "),
        })
    }

    fn text(raw: *const c_char) -> String {
        if raw.is_null() {
            // The ABI says never null. A plugin that breaks that promise
            // is reported for breaking it rather than followed into a
            // dereference of address zero.
            return "the plugin returned a null error string".to_string();
        }
        // SAFETY: non-null and, per the ABI, NUL-terminated and valid
        // until the next call on this instance — which has not happened.
        unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned()
    }
}

/// A codec plugin, loaded and validated.
///
/// Cheap to clone: every clone shares the one loaded library.
#[derive(Debug, Clone)]
pub struct CodecPlugin {
    inner: Arc<PluginInner>,
    info: CodecInfo,
}

impl CodecPlugin {
    /// Load and validate the plugin at `path`.
    ///
    /// Everything that can be wrong with a plugin that is *not* its code
    /// running is found here: a file that is not a library, a library that
    /// is not a plugin, a plugin from a version we do not speak, a plugin
    /// whose flags and entry points disagree.
    pub fn load(path: &Path) -> Result<Self, CodecError> {
        // LX-12: opening the library runs its initializers and `describe`
        // may create a GPU instance (PyroWave's dma-buf probe does), so
        // neither may overlap a window's wgpu start-up.
        let _gpu = crate::gpu_start_up();
        let library = Library::open(path)?;
        // SAFETY: the one symbol this host ever looks up, whose signature
        // is fixed by the committed header and cross-checked against it by
        // `tests/header_sync.rs`.
        let symbol = unsafe { library.symbol(abi::DESCRIBE_SYMBOL) }.ok_or_else(|| {
            CodecError::NoDescribeSymbol {
                path: path.to_path_buf(),
            }
        })?;
        // SAFETY: as above — the symbol is `lunalux_codec_describe_v1`.
        let describe: abi::DescribeFn = unsafe { std::mem::transmute(symbol.as_ptr()) };
        // SAFETY: the plugin's own entry point, taking nothing.
        let raw = unsafe { describe() };
        if raw.is_null() {
            return Err(CodecError::DescribeReturnedNull {
                path: path.to_path_buf(),
            });
        }
        // SAFETY: non-null, and the ABI requires it to point at a struct
        // with static lifetime — so reading it here, and copying it, is
        // valid for as long as the library is loaded, which the `Arc`
        // below guarantees covers every use.
        let api = unsafe { *raw };

        // Version first, before any other field is read for meaning: a
        // struct from a version we do not speak has no fields whose
        // meaning we may assume.
        if api.abi_version != abi::ABI_VERSION {
            return Err(CodecError::AbiVersion {
                path: path.to_path_buf(),
                found: api.abi_version,
                expected: abi::ABI_VERSION,
            });
        }

        let info = validate(path, &api, library.path())?;
        Ok(Self {
            inner: Arc::new(PluginInner {
                api,
                codec_id: info.codec_id.clone(),
                accepted_chroma: info.chroma.clone(),
                _library: library,
            }),
            info,
        })
    }

    /// What this plugin says about itself.
    pub fn info(&self) -> &CodecInfo {
        &self.info
    }

    /// Create an encoder instance.
    pub fn encoder(&self, config: CodecConfig) -> Result<Encoder, CodecError> {
        self.check_config(config, abi::CAP_ENCODE, "encode")?;
        let create = self
            .inner
            .api
            .encoder_create
            .ok_or_else(|| self.cannot("encode"))?;
        let abi_config = config.to_abi();
        // SAFETY: a validated entry point, given a pointer to a config
        // that outlives the call. The plugin either returns an instance or
        // null, both handled. Under the GPU start-up lock: an encoder
        // builds a device (LX-12, `gpu_lock`).
        let raw = {
            let _gpu = crate::gpu_start_up();
            unsafe { create(&abi_config) }
        };
        let instance = NonNull::new(raw).ok_or_else(|| CodecError::Configure {
            codec: self.info.codec_id.clone(),
            geometry: config.geometry(),
            reason: self.inner.create_error(),
        })?;
        Ok(Encoder {
            inner: Arc::clone(&self.inner),
            instance,
            config,
            packet_count: None,
        })
    }

    /// Create a decoder instance.
    pub fn decoder(&self, config: CodecConfig) -> Result<Decoder, CodecError> {
        self.check_config(config, abi::CAP_DECODE, "decode")?;
        let create = self
            .inner
            .api
            .decoder_create
            .ok_or_else(|| self.cannot("decode"))?;
        let abi_config = config.to_abi();
        // SAFETY: as for `encoder`, lock included.
        let raw = {
            let _gpu = crate::gpu_start_up();
            unsafe { create(&abi_config) }
        };
        let instance = NonNull::new(raw).ok_or_else(|| CodecError::Configure {
            codec: self.info.codec_id.clone(),
            geometry: config.geometry(),
            reason: self.inner.create_error(),
        })?;
        Ok(Decoder {
            inner: Arc::clone(&self.inner),
            instance,
            config,
        })
    }

    fn cannot(&self, what: &str) -> CodecError {
        CodecError::Unsupported {
            codec: self.info.codec_id.clone(),
            what: what.to_string(),
        }
    }

    /// Refuse a configuration the plugin's own `describe` says it cannot
    /// do, here rather than by asking it and reading the failure.
    ///
    /// Not defensiveness for its own sake: a plugin is entitled to answer
    /// "unsupported" and this host would report that faithfully — but the
    /// message an operator gets from *this* check names the configuration
    /// and what the codec actually supports, which is what they need to
    /// change. That is `conventions.md`'s "a receiver declines clearly",
    /// applied to a codec.
    fn check_config(
        &self,
        config: CodecConfig,
        capability: u32,
        what: &str,
    ) -> Result<(), CodecError> {
        if self.info.capabilities & capability == 0 {
            return Err(self.cannot(what));
        }
        if config.width == 0 || config.height == 0 {
            return Err(CodecError::Configure {
                codec: self.info.codec_id.clone(),
                geometry: config.geometry(),
                reason: "a frame of no pixels".to_string(),
            });
        }
        if config.frame_rate_den == 0 {
            return Err(CodecError::Configure {
                codec: self.info.codec_id.clone(),
                geometry: config.geometry(),
                reason: "a frame rate with a zero denominator is not a rate".to_string(),
            });
        }
        if !self.info.supports(config.chroma, config.depth) {
            return Err(CodecError::Configure {
                codec: self.info.codec_id.clone(),
                geometry: config.geometry(),
                reason: format!(
                    "it supports {} at {}",
                    self.info
                        .chroma
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" and "),
                    self.info
                        .depths
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" and ")
                ),
            });
        }
        Ok(())
    }
}

/// One encoder instance. Destroys itself on drop, exactly once.
#[derive(Debug)]
pub struct Encoder {
    inner: Arc<PluginInner>,
    instance: NonNull<c_void>,
    config: CodecConfig,
    /// Packets the last [`begin`](Self::begin) reported, so
    /// [`take`](Self::take) can refuse an index the plugin never promised
    /// instead of passing it through and hoping.
    packet_count: Option<u32>,
}

// SAFETY: an instance is owned by exactly one thread at a time (Rust's own
// rules see to that — there is no `Clone` and no shared handle), and the
// ABI forbids the plugin from calling back in or starting threads of its
// own. Moving one between threads is therefore as safe as moving a `Box`.
unsafe impl Send for Encoder {}

impl Encoder {
    /// The configuration this instance was made with.
    pub fn config(&self) -> CodecConfig {
        self.config
    }

    /// Encode one frame and report how many packets it became.
    ///
    /// This is the half of the two-call encode that exists for the ST
    /// 2110-21 pacer: it needs N at frame start, before a single packet
    /// goes out (ADR 0026 decision 2), and N varies per frame for a
    /// compressed essence where it was constant for an uncompressed one.
    pub fn begin(&mut self, frame: &CodecFrame<'_>) -> Result<u32, CodecError> {
        self.packet_count = None;
        // Ruling 1, before anything is handed over: this frame's bytes are
        // in a structure the plugin said it could read, or it does not go.
        self.inner.check_frame_chroma(frame.chroma)?;
        let begin = self
            .inner
            .api
            .encode_begin
            .ok_or_else(|| CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "encode".to_string(),
            })?;
        if frame.is_surface() && self.inner.api.capabilities & abi::CAP_SURFACE == 0 {
            return Err(CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "a GPU-resident frame (it did not declare CAP_SURFACE)".to_string(),
            });
        }
        let mut dmabuf = [abi::DmabufPlane::default(); abi::MAX_SURFACES];
        let abi_frame = frame.to_abi(&self.inner.codec_id, &mut dmabuf)?;
        // SAFETY: a validated entry point, a live instance, and a frame
        // struct whose pointers borrow memory that outlives this call —
        // for a dma-buf frame, `dmabuf` included.
        let result = unsafe { begin(self.instance.as_ptr(), &abi_frame) };
        if result < 0 {
            return Err(self.call_failed("encode_begin", result));
        }
        let count = result as u32;
        self.packet_count = Some(count);
        Ok(count)
    }

    /// Packets the last [`begin`](Self::begin) produced, if one has run.
    pub fn packet_count(&self) -> Option<u32> {
        self.packet_count
    }

    /// Copy packet `index` into `buf`, returning its length.
    ///
    /// A packet may be **larger than the packet boundary the encoder was
    /// configured with** — C-01 measured 1592 bytes against a 1200-byte
    /// request — so a caller whose buffer is too small gets
    /// [`CodecError::PacketBuffer`] naming the capacity, and may retry the
    /// same index with a bigger one. That is the contract that lets the
    /// -22 payload format split such a packet instead of dropping it.
    pub fn take(&mut self, index: u32, buf: &mut [u8]) -> Result<usize, CodecError> {
        let Some(count) = self.packet_count else {
            return Err(CodecError::Call {
                codec: self.inner.codec_id.clone(),
                call: "encode_take",
                detail: "called before encode_begin",
                reason: "no frame has been encoded on this instance yet".to_string(),
            });
        };
        if index >= count {
            return Err(CodecError::Call {
                codec: self.inner.codec_id.clone(),
                call: "encode_take",
                detail: "index past the packet count the plugin reported",
                reason: format!("packet {index} of {count}"),
            });
        }
        let take = self
            .inner
            .api
            .encode_take
            .ok_or_else(|| CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "encode".to_string(),
            })?;
        // SAFETY: a validated entry point, a live instance, an index the
        // plugin itself reported, and a buffer whose real length travels
        // with it.
        let result = unsafe { take(self.instance.as_ptr(), index, buf.as_mut_ptr(), buf.len()) };
        if result == abi::ERR_SHORT_BUFFER {
            return Err(CodecError::PacketBuffer {
                codec: self.inner.codec_id.clone(),
                index,
                capacity: buf.len(),
            });
        }
        if result < 0 {
            return Err(self.call_failed("encode_take", result));
        }
        let len = result as usize;
        if len > buf.len() {
            // A plugin claiming to have written more than it was given
            // room for. Refused loudly: believing it would mean reading
            // past the end of our own buffer.
            return Err(CodecError::Call {
                codec: self.inner.codec_id.clone(),
                call: "encode_take",
                detail: "reported writing more bytes than the buffer holds",
                reason: format!("{len} bytes into {} bytes of room", buf.len()),
            });
        }
        Ok(len)
    }

    fn call_failed(&self, call: &'static str, code: i32) -> CodecError {
        CodecError::Call {
            codec: self.inner.codec_id.clone(),
            call,
            detail: abi::error_name(code),
            reason: self
                .inner
                .last_error(ErrorSource::Encoder, self.instance.as_ptr()),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(destroy) = self.inner.api.encoder_destroy {
            // SAFETY: a live instance from this plugin, destroyed exactly
            // once — this type has no `Clone`, so there is no second owner
            // that could destroy it again. Under the GPU start-up lock:
            // tearing a device down can unload the driver another thread
            // is starting up in (LX-12).
            let _gpu = crate::gpu_start_up();
            unsafe { destroy(self.instance.as_ptr()) };
        }
    }
}

/// One decoder instance. Destroys itself on drop, exactly once.
#[derive(Debug)]
pub struct Decoder {
    inner: Arc<PluginInner>,
    instance: NonNull<c_void>,
    config: CodecConfig,
}

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// The configuration this instance was made with.
    pub fn config(&self) -> CodecConfig {
        self.config
    }

    /// Offer one coded packet.
    ///
    /// Any number of times, and with any number of a frame's packets
    /// missing: loss tolerance is the ABI's contract, not a best effort.
    /// The host never promises delivery or order.
    pub fn packet(&mut self, bytes: &[u8]) -> Result<(), CodecError> {
        if bytes.is_empty() {
            return Err(CodecError::Call {
                codec: self.inner.codec_id.clone(),
                call: "decode_packet",
                detail: "an empty packet",
                reason: "a packet with no bytes says nothing".to_string(),
            });
        }
        let packet = self
            .inner
            .api
            .decode_packet
            .ok_or_else(|| CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "decode".to_string(),
            })?;
        // SAFETY: a validated entry point, a live instance, and a slice
        // whose length travels with its pointer.
        let result = unsafe { packet(self.instance.as_ptr(), bytes.as_ptr(), bytes.len()) };
        if result < 0 {
            return Err(self.call_failed("decode_packet", result));
        }
        Ok(())
    }

    /// Produce the frame from whatever packets arrived, into `out`.
    ///
    /// Regions no packet covered come back filled deterministically — the
    /// plugin's contract — so the outcome of loss is a defined picture,
    /// never a torn one and never whatever the buffer held before.
    pub fn finish(&mut self, out: &mut CodecFrameMut<'_>) -> Result<(), CodecError> {
        // Ruling 1 applies in this direction too: the host is asking the
        // plugin to *write* bytes in a particular structure, and a plugin
        // that never advertised it cannot.
        self.inner.check_frame_chroma(out.chroma)?;
        let finish = self
            .inner
            .api
            .decode_finish
            .ok_or_else(|| CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "decode".to_string(),
            })?;
        // A GPU-resident frame goes only to a plugin that said it takes one
        // — refused here by name rather than left for the plugin to read a
        // frame kind it never declared.
        if out.is_surface() && self.inner.api.capabilities & abi::CAP_SURFACE == 0 {
            return Err(CodecError::Unsupported {
                codec: self.inner.codec_id.clone(),
                what: "a GPU-resident frame (it did not declare CAP_SURFACE)".to_string(),
            });
        }
        let mut dmabuf = [abi::DmabufPlane::default(); abi::MAX_SURFACES];
        let mut abi_frame = out.as_abi(&self.inner.codec_id, &mut dmabuf)?;
        // SAFETY: a validated entry point, a live instance, and a frame
        // struct whose pointers borrow memory `out` owns for this call —
        // and, for a dma-buf frame, into `dmabuf`, which outlives it.
        let result = unsafe { finish(self.instance.as_ptr(), &mut abi_frame) };
        if result < 0 {
            return Err(self.call_failed("decode_finish", result));
        }
        Ok(())
    }

    fn call_failed(&self, call: &'static str, code: i32) -> CodecError {
        CodecError::Call {
            codec: self.inner.codec_id.clone(),
            call,
            detail: abi::error_name(code),
            reason: self
                .inner
                .last_error(ErrorSource::Decoder, self.instance.as_ptr()),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(destroy) = self.inner.api.decoder_destroy {
            // SAFETY: as for `Encoder::drop`, lock included.
            let _gpu = crate::gpu_start_up();
            unsafe { destroy(self.instance.as_ptr()) };
        }
    }
}

// =====================================================================
// Load-time validation
// =====================================================================

/// Reads a plugin's `describe` into owned values, refusing anything whose
/// flags and entry points disagree.
fn validate(path: &Path, api: &CodecV1, library_path: &Path) -> Result<CodecInfo, CodecError> {
    let string =
        |raw: *const std::ffi::c_char, field: &'static str| -> Result<String, CodecError> {
            if raw.is_null() {
                return Err(CodecError::BadString {
                    path: path.to_path_buf(),
                    field,
                    reason: "null",
                });
            }
            // SAFETY: non-null, and the ABI requires a static NUL-terminated
            // string. Copied here so nothing borrows the library's memory.
            let text = unsafe { CStr::from_ptr(raw) };
            let text = text.to_str().map_err(|_| CodecError::BadString {
                path: path.to_path_buf(),
                field,
                reason: "not UTF-8",
            })?;
            if text.is_empty() {
                return Err(CodecError::BadString {
                    path: path.to_path_buf(),
                    field,
                    reason: "empty",
                });
            }
            Ok(text.to_string())
        };

    let codec_id = string(api.codec_id, "codec_id")?;
    let media_subtype = string(api.media_subtype, "media_subtype")?;
    let display_name = string(api.display_name, "display_name")?;
    let plugin_version = string(api.plugin_version, "plugin_version")?;

    if codec_id.contains(char::is_whitespace) {
        return Err(CodecError::BadString {
            path: path.to_path_buf(),
            field: "codec_id",
            reason: "not a single word",
        });
    }
    if media_subtype.contains(char::is_whitespace) || media_subtype.contains('/') {
        return Err(CodecError::BadString {
            path: path.to_path_buf(),
            field: "media_subtype",
            reason: "not a bare SDP subtype (write `pyrowave`, not `video/pyrowave`)",
        });
    }

    let missing = |capability, entry_point| CodecError::MissingEntryPoint {
        path: path.to_path_buf(),
        capability,
        entry_point,
    };
    if api.capabilities & abi::CAP_ENCODE != 0 {
        if api.encoder_create.is_none() {
            return Err(missing("encode", "encoder_create"));
        }
        if api.encoder_destroy.is_none() {
            return Err(missing("encode", "encoder_destroy"));
        }
        if api.encode_begin.is_none() {
            return Err(missing("encode", "encode_begin"));
        }
        if api.encode_take.is_none() {
            return Err(missing("encode", "encode_take"));
        }
    }
    if api.capabilities & abi::CAP_DECODE != 0 {
        if api.decoder_create.is_none() {
            return Err(missing("decode", "decoder_create"));
        }
        if api.decoder_destroy.is_none() {
            return Err(missing("decode", "decoder_destroy"));
        }
        if api.decode_packet.is_none() {
            return Err(missing("decode", "decode_packet"));
        }
        if api.decode_finish.is_none() {
            return Err(missing("decode", "decode_finish"));
        }
    }
    if api.capabilities & abi::CAP_ENCODE != 0 && api.encoder_last_error.is_none() {
        return Err(missing("encode", "encoder_last_error"));
    }
    if api.capabilities & abi::CAP_DECODE != 0 && api.decoder_last_error.is_none() {
        return Err(missing("decode", "decoder_last_error"));
    }
    if api.create_error.is_none() {
        return Err(missing("any capability", "create_error"));
    }
    if api.capabilities & (abi::CAP_ENCODE | abi::CAP_DECODE) == 0 {
        return Err(CodecError::NoCapabilities {
            path: path.to_path_buf(),
        });
    }
    if api.capabilities & (abi::CAP_SURFACE | abi::CAP_HOST_PLANES) == 0 {
        return Err(CodecError::NoFrameKind {
            path: path.to_path_buf(),
        });
    }

    let mut chroma = Vec::new();
    if api.chroma_mask & abi::CHROMA_444 != 0 {
        chroma.push(Chroma::Yuv444);
    }
    if api.chroma_mask & abi::CHROMA_420 != 0 {
        chroma.push(Chroma::Yuv420);
    }
    if api.chroma_mask & abi::CHROMA_422 != 0 {
        chroma.push(Chroma::Yuv422);
    }
    let mut depths = Vec::new();
    if api.depth_mask & abi::DEPTH_8 != 0 {
        depths.push(Depth::Eight);
    }
    if api.depth_mask & abi::DEPTH_10 != 0 {
        depths.push(Depth::Ten);
    }
    if api.depth_mask & abi::DEPTH_12 != 0 {
        depths.push(Depth::Twelve);
    }
    if chroma.is_empty() {
        return Err(CodecError::BadString {
            path: path.to_path_buf(),
            field: "chroma_mask",
            reason: "empty: a codec that supports no chroma structure could never be configured",
        });
    }
    if depths.is_empty() {
        return Err(CodecError::BadString {
            path: path.to_path_buf(),
            field: "depth_mask",
            reason: "empty: a codec that supports no bit depth could never be configured",
        });
    }

    Ok(CodecInfo {
        codec_id,
        media_subtype,
        display_name,
        plugin_version,
        capabilities: api.capabilities,
        chroma,
        depths,
        path: library_path.to_path_buf(),
    })
}
