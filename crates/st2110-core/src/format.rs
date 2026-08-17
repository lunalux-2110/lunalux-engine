//! The engine's video format: what the bytes in a frame buffer *are*.
//!
//! `frame-model.md` calls for two format types on purpose, and this is the
//! second one. [`crate::format::VideoFormat`] is the *engine's* format,
//! owned here because this crate owns the wire math;
//! `lunalux_sdp::VideoFmtp` is the *declared* format, spelled the way SDP
//! spells it. `lunalux-stream` maps declaration → engine format at session
//! configuration time and declines what it cannot map (ratified split, see
//! frame-model.md).
//!
//! The point of the enum is that adding a pixel format is a
//! compile-visible event: every `match` on [`PixelFormat`] has to grow a
//! new arm, so nothing silently mis-decodes a format nobody wrote the
//! pgroup math for. [`PixelFormat::YCbCr422_10`] is the only variant today
//! — the broadcast default, what the Blackmagic oracle emits, and the only
//! layout [`crate::pgroup`] implements.

use std::fmt;

use crate::scanline::{self, ScanlineError};

/// Wire pixel layout: sampling structure and bit depth as one unit, because
/// that pair is what decides the byte packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// YCbCr 4:2:2, 10 bits per component: 2 pixels per 5-byte pixel group
    /// (RFC 4175 §4.3, [`crate::pgroup`]).
    YCbCr422_10,
}

impl PixelFormat {
    /// Bytes in one pixel group of this format.
    pub fn pgroup_bytes(self) -> usize {
        match self {
            PixelFormat::YCbCr422_10 => crate::pgroup::PGROUP_BYTES,
        }
    }

    /// Pixels carried by one pixel group of this format. Also the alignment
    /// every SRD fragment of this format obeys: a fragment cannot start or
    /// end mid-pgroup.
    pub fn pgroup_pixels(self) -> usize {
        match self {
            PixelFormat::YCbCr422_10 => crate::pgroup::PGROUP_PIXELS,
        }
    }

    /// Bytes in one packed scan row at `width` pixels.
    pub fn row_bytes(self, width: u32) -> Result<usize, ScanlineError> {
        match self {
            PixelFormat::YCbCr422_10 => scanline::row_bytes(width),
        }
    }

    /// Bytes in one whole frame buffer at this geometry — the size
    /// `lunalux-stream`'s frame pool allocates its buffers at, and the
    /// exact length [`crate::scanline::Depacketizer`] expects.
    pub fn frame_bytes(self, width: u32, height: u32) -> Result<usize, ScanlineError> {
        match self {
            PixelFormat::YCbCr422_10 => scanline::frame_bytes(width, height),
        }
    }
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PixelFormat::YCbCr422_10 => "YCbCr-4:2:2 10-bit",
        })
    }
}

/// Colour encoding of the components, as ST 2110-20 declares it.
///
/// Carried through untouched: this crate does no colour conversion beyond
/// the reference RGB path in [`crate::convert`], and per ADR 0004 frames
/// reach consumers wire-native. `Unspecified` is what an SDP that omits
/// `colorimetry` maps to — honest about not knowing rather than guessing
/// BT.709.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Colorimetry {
    Bt601,
    Bt709,
    Bt2020,
    Bt2100,
    Unspecified,
}

impl fmt::Display for Colorimetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Colorimetry::Bt601 => "BT601",
            Colorimetry::Bt709 => "BT709",
            Colorimetry::Bt2020 => "BT2020",
            Colorimetry::Bt2100 => "BT2100",
            Colorimetry::Unspecified => "unspecified-colorimetry",
        })
    }
}

/// How a frame's rows relate to fields (ST 2110-20 `interlace` /
/// `segmented` fmtp flags).
///
/// The SRD `F` bit selects the field for the two non-progressive modes;
/// `height` in that case is the *frame* height, both fields together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanMode {
    /// One frame, rows in order, `F` always 0.
    Progressive,
    /// Two interleaved fields per frame (`interlace`).
    Interlaced,
    /// Progressive image transported as two fields (`interlace` +
    /// `segmented`, "PsF").
    SegmentedFrame,
}

impl ScanMode {
    /// Whether frames of this mode arrive as two `F`-distinguished fields.
    pub fn is_field_based(self) -> bool {
        matches!(self, ScanMode::Interlaced | ScanMode::SegmentedFrame)
    }
}

impl fmt::Display for ScanMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ScanMode::Progressive => "progressive",
            ScanMode::Interlaced => "interlaced",
            ScanMode::SegmentedFrame => "segmented",
        })
    }
}

/// What the bytes of a frame buffer are: pixel layout plus the parameters
/// that describe them without changing the packing.
///
/// Geometry is deliberately *not* here — a frame carries its own `width`
/// and `height` (frame-model.md), and a session that renegotiates geometry
/// keeps the same `VideoFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoFormat {
    pub pixel: PixelFormat,
    pub colorimetry: Colorimetry,
    pub scan: ScanMode,
}

impl VideoFormat {
    /// The 4:2:2 10-bit progressive format every ST 2110 device speaks,
    /// with the given colorimetry.
    pub fn ycbcr422_10(colorimetry: Colorimetry) -> Self {
        Self {
            pixel: PixelFormat::YCbCr422_10,
            colorimetry,
            scan: ScanMode::Progressive,
        }
    }

    /// Same format, different scan mode.
    pub fn with_scan(mut self, scan: ScanMode) -> Self {
        self.scan = scan;
        self
    }

    /// Bytes in one packed scan row at `width` pixels.
    pub fn row_bytes(&self, width: u32) -> Result<usize, ScanlineError> {
        self.pixel.row_bytes(width)
    }

    /// Bytes in one whole frame buffer at this geometry.
    pub fn frame_bytes(&self, width: u32, height: u32) -> Result<usize, ScanlineError> {
        self.pixel.frame_bytes(width, height)
    }
}

impl fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.pixel, self.colorimetry, self.scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ycbcr422_10_geometry_math_matches_the_pgroup_layout() {
        let fmt = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
        assert_eq!(fmt.pixel.pgroup_bytes(), 5);
        assert_eq!(fmt.pixel.pgroup_pixels(), 2);
        // 1920 px = 960 pgroups = 4800 bytes/row; 1080 rows = 5,184,000.
        assert_eq!(fmt.row_bytes(1920).unwrap(), 4800);
        assert_eq!(fmt.frame_bytes(1920, 1080).unwrap(), 5_184_000);
    }

    #[test]
    fn invalid_geometry_is_an_error_not_a_panic() {
        let fmt = VideoFormat::ycbcr422_10(Colorimetry::Unspecified);
        assert_eq!(
            fmt.row_bytes(1921).unwrap_err(),
            ScanlineError::InvalidWidth { width: 1921 }
        );
        assert_eq!(
            fmt.frame_bytes(1920, 0).unwrap_err(),
            ScanlineError::InvalidHeight { height: 0 }
        );
    }

    #[test]
    fn scan_mode_field_based_is_the_two_interlaced_modes() {
        assert!(!ScanMode::Progressive.is_field_based());
        assert!(ScanMode::Interlaced.is_field_based());
        assert!(ScanMode::SegmentedFrame.is_field_based());
    }

    #[test]
    fn display_is_human_readable_for_logs_and_errors() {
        let fmt = VideoFormat::ycbcr422_10(Colorimetry::Bt709).with_scan(ScanMode::Interlaced);
        assert_eq!(fmt.to_string(), "YCbCr-4:2:2 10-bit BT709 interlaced");
    }
}
