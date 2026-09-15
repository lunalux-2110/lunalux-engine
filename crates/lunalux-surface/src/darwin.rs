//! `IOSurface`, wrapped.
//!
//! An `IOSurface` is a CoreFoundation object holding a chunk of memory both
//! the CPU and the GPU can address, and it is the currency every Apple API
//! this project will meet deals in: `CVPixelBuffer` wraps one, Metal makes
//! a texture from one, ScreenCaptureKit hands one out, and PyroWave's Metal
//! port takes one directly (C-01 measured its IOSurface entry point at
//! 2.24 ms/frame against the CPU-buffer path's 3.77).
//!
//! # The unsafe here
//!
//! Three C calls, an ownership rule and a lock. Per `conventions.md`'s 2026-08-31
//! clarification this is the "already-established FFI pattern in a new
//! place" case — `lunalux-net/src/sys.rs` and `lunalux-timebase/src/sys/darwin.rs`
//! are the standing precedent — except that the *decision* to have a
//! surface kind at all was non-trivial, and that decision is ADR 0025.
//!
//! The ownership rule is CoreFoundation's Create Rule: [`Surface::new`]
//! owns the reference `IOSurfaceCreate` returned, [`Surface::from_raw`]
//! takes a reference of its own with `CFRetain`, and [`Drop`] releases
//! exactly one. A `Surface` is therefore always the sole owner of one
//! reference count, which is what makes `Clone` a retain and nothing else.

use std::ffi::c_void;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

use crate::{SurfaceDesc, SurfaceError};

// =====================================================================
// The C surface we use
// =====================================================================

#[allow(non_camel_case_types)]
type CFTypeRef = *const c_void;
#[allow(non_camel_case_types)]
type CFStringRef = *const c_void;
#[allow(non_camel_case_types)]
type CFAllocatorRef = *const c_void;
#[allow(non_camel_case_types)]
type CFDictionaryRef = *const c_void;
#[allow(non_camel_case_types)]
type CFNumberRef = *const c_void;
#[allow(non_camel_case_types)]
type IOSurfaceRef = *const c_void;
#[allow(non_camel_case_types)]
type IOReturn = i32;

/// `kCFNumberSInt64Type` from `CFNumber.h`. The dictionary IOSurface reads
/// its properties from wants CFNumbers, and every property we set is a
/// size.
const K_CF_NUMBER_SINT64_TYPE: i32 = 4;

/// `kIOSurfaceLockReadOnly`. Not used by [`Surface::map`] — a frame buffer
/// is written as well as read — but named here because its absence is the
/// decision: mapping read-write is what lets a CPU producer fill a surface
/// in place.
#[allow(dead_code)]
const K_IOSURFACE_LOCK_READ_ONLY: u32 = 0x0000_0001;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: i32,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
}

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    static kIOSurfaceWidth: CFStringRef;
    static kIOSurfaceHeight: CFStringRef;
    static kIOSurfaceBytesPerElement: CFStringRef;
    static kIOSurfaceBytesPerRow: CFStringRef;
    static kIOSurfaceAllocSize: CFStringRef;
    static kIOSurfacePixelFormat: CFStringRef;

    fn IOSurfaceCreate(properties: CFDictionaryRef) -> IOSurfaceRef;
    fn IOSurfaceLock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> IOReturn;
    fn IOSurfaceUnlock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> IOReturn;
    fn IOSurfaceGetBaseAddress(buffer: IOSurfaceRef) -> *mut c_void;
    fn IOSurfaceGetAllocSize(buffer: IOSurfaceRef) -> usize;
    fn IOSurfaceGetWidth(buffer: IOSurfaceRef) -> usize;
    fn IOSurfaceGetHeight(buffer: IOSurfaceRef) -> usize;
    fn IOSurfaceGetBytesPerRow(buffer: IOSurfaceRef) -> usize;
}

/// A CFNumber holding `value`, released when it drops.
struct CfNumber(CFNumberRef);

impl CfNumber {
    fn new(value: i64) -> Option<Self> {
        // SAFETY: `value` outlives the call; CFNumberCreate copies it.
        let raw = unsafe {
            CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT64_TYPE,
                (&value as *const i64).cast(),
            )
        };
        (!raw.is_null()).then_some(Self(raw))
    }
}

impl Drop for CfNumber {
    fn drop(&mut self) {
        // SAFETY: created by CFNumberCreate, released exactly once.
        unsafe { CFRelease(self.0) };
    }
}

// =====================================================================
// Surface
// =====================================================================

/// A reference-counted handle to one `IOSurface`.
///
/// Cloning retains; dropping releases. Sharing one between threads is
/// sound — `IOSurface` is documented as usable from several processes, let
/// alone several threads — but *writing* it from two places at once is the
/// caller's problem exactly as it would be for a `&mut [u8]`, which is why
/// [`map_mut`](Self::map_mut) takes `&mut self`.
pub struct Surface {
    raw: NonNull<c_void>,
    len: usize,
}

// SAFETY: the handle is a CoreFoundation object whose reference count is
// maintained atomically, and every method either takes `&self` and only
// reads immutable geometry, or takes `&mut self` for write access.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

/// Row alignment Metal demands of a surface it will wrap as a texture.
///
/// **Found by MV-02, on hardware, as an abort rather than an error**:
/// `newTextureWithDescriptor:iosurface:plane:` asserts that an IOSurface
/// texture's `bytesPerRow` is a multiple of 16, and a 66-sample plane of
/// 16-bit samples is 132 bytes — so the first raster tried that was not a
/// broadcast one killed the process inside Metal's validation layer,
/// before any Rust error could be returned.
///
/// So the alignment is applied here, where a surface is made, rather than
/// waited for: `SurfaceDesc::plane` exists precisely so that a plane can
/// be wrapped as a texture, and a plane surface that cannot be is not a
/// surface this crate should ever hand out. Broadcast rasters were always
/// aligned by accident (1920 samples is 3840 bytes); odd ones — the
/// resolution independence the manifesto claims, and the geometries the
/// gate tests with — were not.
///
/// Callers are unaffected: every converter in this project already asks
/// [`Surface::bytes_per_row`] rather than computing it, because a surface
/// was always allowed to pad. This makes it pad on purpose.
const METAL_ROW_ALIGNMENT: usize = 16;

impl Surface {
    /// Allocate a new surface of this shape.
    ///
    /// The `AllocSize` property is set explicitly rather than left to the
    /// system so that [`len`](Self::len) is a number this crate chose and
    /// not one it discovered: a caller sizing a frame pool needs the answer
    /// before the allocation, and a surface silently rounded up would make
    /// `frame_bytes` a lie.
    ///
    /// A surface with **rows** — a plane, [`SurfaceDesc::plane`] — pads
    /// each row to [`METAL_ROW_ALIGNMENT`], which is what makes it
    /// wrappable as a Metal texture at any raster rather than only at the
    /// ones whose arithmetic happened to come out even.
    ///
    /// A **linear** surface ([`SurfaceDesc::linear`], the ST 2110-20
    /// path's shape) is one row and is left exactly the size it asked for:
    /// its single "row" is the whole frame, padding it would pad the
    /// frame, and [`len`](Self::len) being the frame's own byte count is
    /// something that path relies on. So the -20 surface is byte for byte
    /// what it was before this, which is the rule ADR 0025 set for it.
    pub fn new(desc: SurfaceDesc) -> Result<Self, SurfaceError> {
        if desc.bytes() == 0 {
            return Err(SurfaceError::Empty);
        }
        let row = desc.width.saturating_mul(desc.bytes_per_element);
        let bytes_per_row = match desc.height {
            0 | 1 => row,
            _ => row.next_multiple_of(METAL_ROW_ALIGNMENT),
        };
        let bytes = bytes_per_row.saturating_mul(desc.height);

        let numbers = [
            CfNumber::new(desc.width as i64),
            CfNumber::new(desc.height as i64),
            CfNumber::new(desc.bytes_per_element as i64),
            CfNumber::new(bytes_per_row as i64),
            CfNumber::new(bytes as i64),
            CfNumber::new(i64::from(desc.pixel_format)),
        ];
        let mut values = [std::ptr::null(); 6];
        for (slot, number) in values.iter_mut().zip(numbers.iter()) {
            let Some(number) = number.as_ref() else {
                return Err(SurfaceError::Allocation { bytes });
            };
            *slot = number.0;
        }
        // SAFETY: the key globals are CoreFoundation string constants with
        // static lifetime.
        let keys: [*const c_void; 6] = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfaceAllocSize,
                kIOSurfacePixelFormat,
            ]
        };

        // SAFETY: six keys and six values, both arrays alive across the
        // call; the dictionary retains what it stores, so the CfNumbers may
        // drop afterwards.
        let properties = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            )
        };
        if properties.is_null() {
            return Err(SurfaceError::Allocation { bytes });
        }
        // SAFETY: a dictionary we created; released once, below.
        let raw = unsafe { IOSurfaceCreate(properties) };
        // SAFETY: created by CFDictionaryCreate and no longer needed —
        // IOSurfaceCreate copied what it wanted.
        unsafe { CFRelease(properties) };

        let Some(raw) = NonNull::new(raw.cast_mut()) else {
            return Err(SurfaceError::Allocation { bytes });
        };
        // SAFETY: `raw` is a live IOSurface this call owns.
        let len = unsafe { IOSurfaceGetAllocSize(raw.as_ptr()) };
        Ok(Self { raw, len })
    }

    /// Adopt an `IOSurfaceRef` made elsewhere — a Metal texture's backing
    /// store, a capture frame — taking a reference of our own.
    ///
    /// # Safety
    ///
    /// `raw` must be a live `IOSurfaceRef`. This call retains it, so the
    /// caller keeps whatever reference it already had and releases it
    /// normally.
    pub unsafe fn from_raw(raw: NonNull<c_void>) -> Self {
        // SAFETY: caller contract — `raw` is a live CoreFoundation object.
        unsafe { CFRetain(raw.as_ptr()) };
        // SAFETY: as above.
        let len = unsafe { IOSurfaceGetAllocSize(raw.as_ptr()) };
        Self { raw, len }
    }

    /// The `IOSurfaceRef`, borrowed. What a codec plugin that declared
    /// `ACCEPTS_SURFACE` is handed.
    ///
    /// Borrowed rather than retained: the pointer is valid for as long as
    /// this `Surface` lives, and a callee that wants it longer retains it
    /// itself, which is the CoreFoundation Get Rule.
    pub fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    /// Bytes the system allocated for this surface.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the surface allocated nothing, which [`Surface::new`] makes
    /// impossible and an adopted surface could in principle be.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Elements per row, as the system recorded it.
    pub fn width(&self) -> usize {
        // SAFETY: a live surface this handle owns a reference to.
        unsafe { IOSurfaceGetWidth(self.raw.as_ptr()) }
    }

    /// Rows, as the system recorded it.
    pub fn height(&self) -> usize {
        // SAFETY: as above.
        unsafe { IOSurfaceGetHeight(self.raw.as_ptr()) }
    }

    /// Bytes per row, which the system may have padded above what
    /// [`SurfaceDesc`] asked for.
    pub fn bytes_per_row(&self) -> usize {
        // SAFETY: as above.
        unsafe { IOSurfaceGetBytesPerRow(self.raw.as_ptr()) }
    }

    /// Map the surface for CPU reading, holding the lock until the returned
    /// [`SurfaceMap`] drops.
    pub fn map(&self) -> Result<SurfaceMap<'_>, SurfaceError> {
        SurfaceMap::new(self)
    }

    /// Map the surface for CPU reading and writing.
    ///
    /// The same lock as [`map`](Self::map) — `IOSurfaceLock` has no
    /// read-write distinction beyond the read-only *hint*, which this call
    /// declines to give — but `&mut self` so that Rust's own aliasing rules
    /// stand behind the mutable slice.
    pub fn map_mut(&mut self) -> Result<SurfaceMap<'_>, SurfaceError> {
        SurfaceMap::new(self)
    }
}

impl Clone for Surface {
    fn clone(&self) -> Self {
        // SAFETY: a live surface; the retain is balanced by this clone's
        // own `Drop`.
        unsafe { CFRetain(self.raw.as_ptr()) };
        Self {
            raw: self.raw,
            len: self.len,
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: exactly one reference per `Surface`, released once.
        unsafe { CFRelease(self.raw.as_ptr()) };
    }
}

impl fmt::Debug for Surface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Surface")
            .field("ptr", &self.raw.as_ptr())
            .field("len", &self.len)
            .finish()
    }
}

/// A surface locked for CPU access: bytes while it lives, unlocked when it
/// drops.
///
/// This is the "pay the copy at the point of need" seam ADR 0025 describes.
/// Establishing it is a lock, not a copy; the copy — if the consumer wants
/// one — is whatever it does with the slice.
pub struct SurfaceMap<'a> {
    surface: &'a Surface,
    base: NonNull<u8>,
    len: usize,
}

impl<'a> SurfaceMap<'a> {
    fn new(surface: &'a Surface) -> Result<Self, SurfaceError> {
        let mut seed: u32 = 0;
        // SAFETY: a live surface; `seed` is a valid out-parameter.
        let code = unsafe { IOSurfaceLock(surface.raw.as_ptr(), 0, &mut seed) };
        if code != 0 {
            return Err(SurfaceError::Lock { code });
        }
        // SAFETY: the surface is locked, so its base address is valid and
        // stable until the matching unlock in `Drop`.
        let base = unsafe { IOSurfaceGetBaseAddress(surface.raw.as_ptr()) };
        let Some(base) = NonNull::new(base.cast::<u8>()) else {
            // SAFETY: balancing the lock taken above before giving up.
            unsafe { IOSurfaceUnlock(surface.raw.as_ptr(), 0, &mut seed) };
            return Err(SurfaceError::NullBaseAddress);
        };
        Ok(Self {
            surface,
            base,
            len: surface.len,
        })
    }
}

impl Deref for SurfaceMap<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the lock is held for this map's whole lifetime, so `base`
        // addresses `len` initialised bytes the kernel allocated for us.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }
}

impl DerefMut for SurfaceMap<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and `&mut self` means no other slice into this
        // mapping exists.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

impl Drop for SurfaceMap<'_> {
    fn drop(&mut self) {
        let mut seed: u32 = 0;
        // SAFETY: balancing the lock this map took when it was created.
        unsafe { IOSurfaceUnlock(self.surface.raw.as_ptr(), 0, &mut seed) };
    }
}

impl fmt::Debug for SurfaceMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceMap")
            .field("len", &self.len)
            .finish()
    }
}

/// A surface that owns its own CPU mapping: bytes for as long as it lives.
///
/// [`SurfaceMap`] borrows its surface, which is right for a consumer that
/// wants pixels for the length of a function. A *frame* needs the other
/// shape — one value, owning both the surface and the lock — because
/// `FrameBuf` is moved between a producer, a queue and a sender thread, and
/// a borrow cannot cross those moves.
///
/// ADR 0025's "map the surface and pay the copy there, once" is this type:
/// the lock is taken once when the frame is made and released once when it
/// drops, and no byte of the frame is copied on the way through. v1 takes
/// that lock eagerly so that reading the bytes cannot fail halfway through
/// a session; making it lazy — so a frame that only ever goes GPU-to-GPU
/// never locks at all — is measurable work that belongs to MV-02, not here.
pub struct MappedSurface {
    surface: Surface,
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: same reasoning as `Surface` — the handle is atomically
// refcounted, and the mapping is owned exclusively by this value, so
// `&mut` access is genuinely exclusive.
unsafe impl Send for MappedSurface {}
unsafe impl Sync for MappedSurface {}

impl MappedSurface {
    /// Lock `surface` for CPU access and keep it locked.
    pub fn new(surface: Surface) -> Result<Self, SurfaceError> {
        let mut seed: u32 = 0;
        // SAFETY: a live surface; `seed` is a valid out-parameter.
        let code = unsafe { IOSurfaceLock(surface.raw.as_ptr(), 0, &mut seed) };
        if code != 0 {
            return Err(SurfaceError::Lock { code });
        }
        // SAFETY: the surface is locked, so its base address is valid and
        // stable until the matching unlock in `Drop`.
        let base = unsafe { IOSurfaceGetBaseAddress(surface.raw.as_ptr()) };
        let Some(base) = NonNull::new(base.cast::<u8>()) else {
            // SAFETY: balancing the lock taken above before giving up.
            unsafe { IOSurfaceUnlock(surface.raw.as_ptr(), 0, &mut seed) };
            return Err(SurfaceError::NullBaseAddress);
        };
        let len = surface.len;
        Ok(Self { surface, base, len })
    }

    /// Allocate a surface of this shape and map it in one step.
    pub fn allocate(desc: SurfaceDesc) -> Result<Self, SurfaceError> {
        Self::new(Surface::new(desc)?)
    }

    /// The surface underneath, for a callee that wants the handle rather
    /// than the bytes — a codec plugin that declared `ACCEPTS_SURFACE`.
    pub fn surface(&self) -> &Surface {
        &self.surface
    }

    /// Bytes in the mapping.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the mapping covers no bytes, which [`Surface::new`] makes
    /// impossible.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Deref for MappedSurface {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the lock is held for this value's whole lifetime, so
        // `base` addresses `len` bytes the kernel allocated for us.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }
}

impl DerefMut for MappedSurface {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and `&mut self` means no other slice into this
        // mapping exists.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

impl Drop for MappedSurface {
    fn drop(&mut self) {
        let mut seed: u32 = 0;
        // SAFETY: balancing the lock this value took when it was created.
        unsafe { IOSurfaceUnlock(self.surface.raw.as_ptr(), 0, &mut seed) };
    }
}

impl fmt::Debug for MappedSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedSurface")
            .field("ptr", &self.surface.raw.as_ptr())
            .field("len", &self.len)
            .finish()
    }
}

#[cfg(test)]
mod owned_mapping_tests {
    use super::*;

    #[test]
    fn an_owned_mapping_moves_with_its_bytes() {
        let mut mapped = MappedSurface::allocate(SurfaceDesc::linear(128)).expect("a mapping");
        mapped[3] = 0x5A;
        // The move a frame makes on its way to a sender thread.
        let moved = mapped;
        assert_eq!(moved[3], 0x5A);
        assert_eq!(moved.len(), 128);
        assert!(!moved.surface().as_ptr().is_null());
    }

    #[test]
    fn the_surface_outlives_the_mapping_when_something_else_holds_it() {
        let surface = Surface::new(SurfaceDesc::linear(64)).expect("a surface");
        let kept = surface.clone();
        let mut mapped = MappedSurface::new(surface).expect("a mapping");
        mapped[0] = 9;
        drop(mapped);
        assert_eq!(kept.map().expect("still there")[0], 9);
    }
}

#[cfg(test)]
mod planar_tests {
    use crate::{PlanarSurfaces, SurfaceDesc};

    /// The three descriptions a 1080p 4:2:2 16-bit frame implies. Written
    /// out rather than computed from `st2110-core`, because this crate is
    /// below it and must not learn what 4:2:2 means to use it.
    fn descs_1080p() -> [SurfaceDesc; 3] {
        [
            SurfaceDesc::plane(1920, 1080, 2),
            SurfaceDesc::plane(960, 1080, 2),
            SurfaceDesc::plane(960, 1080, 2),
        ]
    }

    #[test]
    fn three_planes_allocate_and_hand_back_three_distinct_handles() {
        let planar = PlanarSurfaces::new(descs_1080p()).expect("three planes allocate");
        let handles = planar.handles();

        // Three handles, and three *different* ones: `surfaces[3]` with the
        // same pointer repeated would decode all three components into one
        // plane and look like a colour bug rather than an allocation bug.
        assert!(handles.iter().all(|h| !h.is_null()));
        assert_ne!(handles[0], handles[1]);
        assert_ne!(handles[1], handles[2]);
        assert_ne!(handles[0], handles[2]);
    }

    #[test]
    fn each_plane_reports_the_stride_the_system_chose() {
        let planar = PlanarSurfaces::new(descs_1080p()).expect("three planes allocate");
        let strides = planar.strides();

        // At least the unpadded row, and the system is free to give more.
        // A converter must write at *these* numbers, not at the ideal ones.
        assert!(strides[0] >= 1920 * 2, "Y stride {}", strides[0]);
        assert!(strides[1] >= 960 * 2, "Cb stride {}", strides[1]);
        assert!(strides[2] >= 960 * 2, "Cr stride {}", strides[2]);
        for (i, stride) in strides.iter().enumerate() {
            assert!(
                planar.plane(i).len() >= stride * 1080,
                "plane {i} holds its rows"
            );
        }
    }

    #[test]
    fn a_plane_is_writable_and_reads_back_what_was_written() {
        let mut planar = PlanarSurfaces::new([
            SurfaceDesc::plane(8, 4, 2),
            SurfaceDesc::plane(4, 4, 2),
            SurfaceDesc::plane(4, 4, 2),
        ])
        .expect("three small planes allocate");

        let stride = planar.strides()[1];
        {
            let plane = &mut planar.planes_mut()[1];
            let mut map = plane.map_mut().expect("mappable");
            // Row 2, sample 1 — through the stride, so a mistake there
            // shows up as reading the wrong row rather than as a shift.
            map[stride * 2 + 2..stride * 2 + 4].copy_from_slice(&0xBEEFu16.to_ne_bytes());
        }

        let map = planar.plane(1).map().expect("mappable");
        assert_eq!(
            u16::from_ne_bytes([map[stride * 2 + 2], map[stride * 2 + 3]]),
            0xBEEF
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linear_surface_allocates_what_was_asked_for() {
        let surface = Surface::new(SurfaceDesc::linear(4096)).expect("a 4 KiB surface");
        assert_eq!(surface.len(), 4096);
        assert_eq!(surface.width(), 4096);
        assert_eq!(surface.height(), 1);
        assert!(!surface.is_empty());
    }

    #[test]
    fn a_zero_byte_surface_is_refused_not_rounded_up() {
        assert_eq!(
            Surface::new(SurfaceDesc::linear(0)).unwrap_err(),
            SurfaceError::Empty
        );
    }

    #[test]
    fn what_the_cpu_writes_through_the_map_is_what_it_reads_back() {
        let mut surface = Surface::new(SurfaceDesc::linear(256)).expect("a surface");
        {
            let mut map = surface.map_mut().expect("a writable map");
            for (i, byte) in map.iter_mut().enumerate() {
                *byte = i as u8;
            }
        } // unlocked here
        let map = surface.map().expect("a readable map");
        assert_eq!(map[0], 0);
        assert_eq!(map[255], 255);
        assert_eq!(map.len(), 256);
    }

    #[test]
    fn a_clone_is_the_same_memory_and_survives_the_original() {
        let mut surface = Surface::new(SurfaceDesc::linear(64)).expect("a surface");
        surface.map_mut().expect("a map")[7] = 0xAB;
        let same = surface.clone();
        assert_eq!(same.as_ptr(), surface.as_ptr(), "a clone is a retain");
        drop(surface);
        assert_eq!(same.map().expect("still mapped")[7], 0xAB);
    }

    #[test]
    fn an_adopted_surface_keeps_the_memory_alive_on_its_own() {
        let original = Surface::new(SurfaceDesc::linear(32)).expect("a surface");
        let ptr = NonNull::new(original.as_ptr()).expect("non-null");
        // SAFETY: `original` is live for the duration of this call, which
        // is exactly the contract `from_raw` states.
        let adopted = unsafe { Surface::from_raw(ptr) };
        drop(original);
        assert_eq!(adopted.len(), 32, "the adopted reference kept it alive");
    }

    #[test]
    fn an_image_surface_reports_the_row_stride_the_system_chose() {
        let surface = Surface::new(SurfaceDesc {
            width: 64,
            height: 4,
            bytes_per_element: 4,
            pixel_format: u32::from_be_bytes(*b"BGRA"),
        })
        .expect("an image surface");
        assert_eq!(surface.width(), 64);
        assert_eq!(surface.height(), 4);
        assert!(
            surface.bytes_per_row() >= 64 * 4,
            "the system may pad a row but never shortens it"
        );
    }
}
