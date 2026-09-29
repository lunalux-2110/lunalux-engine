//! A raw frame, read by the GPU where reassembly wrote it (MV-19).
//!
//! Before: every shown raw frame was copied by `queue.write_buffer` into
//! a buffer of the tile's own — a memcpy into wgpu's staging on the render
//! thread and a copy on the GPU after it. On lab-brat's bench wall that
//! was 0.9–2.1 ms of the render thread per tile per pass, 6 ms for four
//! tiles, and some 60 MB of memory traffic a frame on a machine whose
//! NIC drops packets when memory is busy (R-47).
//!
//! A Mac's memory is the GPU's memory. The frame pool's buffers start on
//! page boundaries (`lunalux_net::PoolBuf::page_span`), so each one can be
//! wrapped once as a Metal buffer (`newBufferWithBytesNoCopy`) and the GPU
//! copies the frame into the tile from there: no memcpy on the render
//! thread and no staging buffer.
//!
//! **Why a copy on the GPU and not a read in place.** Measured on
//! prawnstar, the unpack and the compose read these host pages at about
//! half the speed they read the tile's own buffer (compose 2.6 ms against
//! 1.4 at 2×1080p into 4K). The wall composes from its tiles every pass, so
//! one blit per new frame is the cheaper of the two.
//!
//! **Who keeps the memory alive.** The wrapped buffer borrows the pool's
//! bytes and does not own them. The frame is kept until the GPU's copy of
//! it has finished (`render.rs`); only then does its buffer go back to the
//! pool for the receiver to write again.

use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLBuffer, MTLDevice, MTLResourceOptions};

/// A tile's wrapped pool buffers, by address. A receiver's pool is fixed
/// for its session, so this settles at the pool's size.
pub(crate) struct HostBuffers {
    entries: Vec<(usize, usize, wgpu::Buffer)>,
    /// Set when Metal would not wrap a span: this tile copies from then on,
    /// and says so once.
    refused: bool,
}

/// More than any receiver's pool; a session that somehow cycles through
/// more addresses than this starts the cache again.
const MOST: usize = 16;

impl HostBuffers {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            refused: false,
        }
    }

    /// The GPU buffer over `span`, wrapping it the first time. `None` when
    /// Metal refused, or this is not a Metal device: the caller copies.
    ///
    /// # Safety
    ///
    /// `span` must be readable memory that stays allocated while the GPU
    /// can still read through the returned buffer — a pool buffer whose
    /// frame the caller holds until its GPU work is done.
    pub(crate) unsafe fn buffer_for(
        &mut self,
        device: &wgpu::Device,
        (start, len): (NonNull<u8>, usize),
        label: &str,
    ) -> Option<wgpu::Buffer> {
        if self.refused {
            return None;
        }
        let key = start.as_ptr() as usize;
        if let Some((_, _, buffer)) = self
            .entries
            .iter()
            .find(|(at, bytes, _)| *at == key && *bytes == len)
        {
            return Some(buffer.clone());
        }
        // SAFETY: the caller's contract.
        match unsafe { wrap(device, start, len) } {
            Some(buffer) => {
                if self.entries.len() >= MOST {
                    self.entries.clear();
                }
                self.entries.push((key, len, buffer.clone()));
                Some(buffer)
            }
            None => {
                self.refused = true;
                lunalux_log::say!(
                    "viewer-dev: {label}: the GPU would not read this stream's frames where they \
                     were received; copying each one instead"
                );
                None
            }
        }
    }
}

/// Wrap `len` bytes at `start` as a storage buffer this device reads.
///
/// # Safety
///
/// As [`HostBuffers::buffer_for`].
unsafe fn wrap(device: &wgpu::Device, start: NonNull<u8>, len: usize) -> Option<wgpu::Buffer> {
    // SAFETY: the hal device is borrowed for the guard's life, and
    // everything below happens inside it.
    let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
    // SAFETY: `start` is a page-aligned span of whole pages the caller
    // keeps allocated (`PoolBuf::page_span`); no deallocator, because the
    // pool owns the memory and frees it itself.
    let raw: Retained<ProtocolObject<dyn MTLBuffer>> = unsafe {
        hal_device
            .raw_device()
            .newBufferWithBytesNoCopy_length_options_deallocator(
                start.cast(),
                len,
                MTLResourceOptions::StorageModeShared,
                None,
            )
    }?;
    // SAFETY: `raw` was made on this device's own MTLDevice, is `len`
    // bytes, and is initialized (the pool zero-fills its buffers).
    let hal_buffer = unsafe { wgpu::hal::metal::Device::buffer_from_raw(raw, len as u64) };
    drop(hal_device);
    // SAFETY: as above; the descriptor says what the buffer is.
    Some(unsafe {
        device.create_buffer_from_hal::<wgpu::hal::api::Metal>(
            hal_buffer,
            &wgpu::BufferDescriptor {
                label: Some("a received frame, where it was received"),
                size: len as u64,
                usage: wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_stream::FramePool;
    use st2110_core::format::{Colorimetry, VideoFormat};

    /// A frame straight out of a receiver's pool, copied on the GPU from
    /// where it sits, arrives byte for byte — the whole claim of this
    /// module, checked without a window.
    #[test]
    fn a_pooled_frame_blitted_from_where_it_was_received_arrives_intact() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
        let pool = FramePool::for_geometry(&format, 1920, 1080, 2).expect("a pool");
        let mut frame = pool.acquire().expect("a frame");
        for (i, byte) in frame.fill_mut().iter_mut().enumerate() {
            *byte = (i * 7 + i / 4099) as u8;
        }
        let bytes = frame.len() as u64;

        let mut host = HostBuffers::new();
        let span = frame.page_span().expect("a frame pool is page-aligned");
        // SAFETY: `frame` is held until the GPU wait below.
        let received = unsafe { host.buffer_for(&gpu.device, span, "test") }
            .expect("Metal wraps a page-aligned span");
        // The same buffer comes back for the same frame, not a second wrap.
        let again = unsafe { host.buffer_for(&gpu.device, span, "test") }.expect("cached");
        assert!(received == again);

        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_buffer_to_buffer(&received, 0, &readback, 0, bytes);
        gpu.queue.submit([encoder.finish()]);
        readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        crate::gpu::wait_for_gpu(&gpu.device);
        let copied = readback
            .slice(..)
            .get_mapped_range()
            .expect("mapped")
            .to_vec();
        assert!(
            copied == frame[..],
            "the GPU copied the frame as it was received"
        );
    }
}
