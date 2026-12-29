//! Driver types, power-gate trait, and optional secondary SPI adapters for `flex_epd`.

use embedded_hal_async::spi::SpiDevice;
use od_proto::drive_modes::sequence::{
    compute_plane_bytes, is_differential_two_plane, FlexSeqError, SequenceSummary,
};
use od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX;

use crate::epd::EpdError;
use crate::{DisplayConfiguration, PartialRect};

/// Minimum DMA staging bytes left at the front of `stage` when its tail holds a decompressed mode.
pub(super) const MIN_DMA_STAGE_WITH_COMPRESSED_SEQ: usize = 512;

/// Partition `stage_len` into `[0..seq_start)` for DMA staging and `[seq_start..stage_len)`
/// for a decompressed `DisplayMode` sequence, returning `None` if insufficient headroom remains.
pub(super) const fn compressed_stage_partition(stage_len: usize) -> Option<usize> {
    if stage_len < MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ {
        None
    } else {
        Some(stage_len - MODE_SEQUENCE_OUTPUT_MAX)
    }
}

#[derive(Clone, Copy)]
pub(super) struct PanelInfo {
    pub(super) busy_timeout_ms: u32,
    pub(super) busy_fixed_delay_ms: u32,
    pub(super) sleep_offset: usize,
    pub(super) sleep_len: usize,
    pub(super) busy_usable: bool,
    pub(super) busy_idle_high: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ModeSpan {
    pub(super) offset: usize,
    pub(super) len: usize,
    pub(super) lut_slots: [u8; 8],
    pub(super) vsn1: [u8; 8],
    pub(super) passes: u8,
    pub(super) is_fast_ext: bool,
    pub(super) compressed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ModeTarget {
    Full,
    Fast,
    Partial,
}

/// Validate an optional partial update rectangle against `display` dimensions.
///
/// Returns `(resolved_rect, is_sub_rect)` where `is_sub_rect` is `true` when
/// `partial_rect` targets a strict sub-region of the display (requiring a
/// `DriveSeqEscape::Window` in the active mode). Rejects zero-area,
/// out-of-bounds, and `u16`-overflowing rectangles before panel reset.
pub(super) fn validate_partial_rect(
    display: DisplayConfiguration,
    partial_rect: Option<PartialRect>,
) -> Option<(PartialRect, bool)> {
    match partial_rect {
        None => Some((
            PartialRect {
                x: 0,
                y: 0,
                w: display.width,
                h: display.height,
            },
            false,
        )),
        Some(rect) => {
            if rect.w == 0 || rect.h == 0 {
                return None;
            }
            if !rect
                .x
                .checked_add(rect.w)
                .is_some_and(|e| e <= display.width)
                || !rect
                    .y
                    .checked_add(rect.h)
                    .is_some_and(|e| e <= display.height)
            {
                return None;
            }
            let is_sub_rect =
                rect.x != 0 || rect.y != 0 || rect.w != display.width || rect.h != display.height;
            Some((rect, is_sub_rect))
        }
    }
}

/// Config acceptance, transfer preflight and execution must agree on how
/// many bytes can be streamed into each image escape.
pub(super) fn plane_bytes_for_mode(
    summary: SequenceSummary,
    display: DisplayConfiguration,
    partial_rect: Option<PartialRect>,
    mode: ModeSpan,
) -> Option<usize> {
    let region = match partial_rect {
        Some(rect) => DisplayConfiguration {
            width: rect.w,
            height: rect.h,
            ..display
        },
        None => display,
    };
    let differential = is_differential_two_plane(
        display.color_scheme,
        summary.image_count,
        partial_rect.is_some() || summary.has_window,
        mode.is_fast_ext,
    );
    compute_plane_bytes(region.frame_len()?, summary.image_count, differential)
}

#[derive(Clone, Copy)]
pub(super) struct PreparedMode {
    pub(super) summary: SequenceSummary,
    pub(super) staged_seq: Option<(usize, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexEpdError<S, P> {
    Epd(EpdError<S, P>),
    MissingMode,
    InvalidSequence,
    UnsupportedEscape(u8),
}

impl<S, P> From<EpdError<S, P>> for FlexEpdError<S, P> {
    fn from(value: EpdError<S, P>) -> Self {
        Self::Epd(value)
    }
}

impl<S, P> From<FlexSeqError> for FlexEpdError<S, P> {
    fn from(value: FlexSeqError) -> Self {
        match value {
            FlexSeqError::InvalidSequence => Self::InvalidSequence,
            FlexSeqError::UnknownEscape(esc) => Self::UnsupportedEscape(esc),
        }
    }
}

/// Optional switched power-rail controller for [`super::FlexDisplaySink`].
///
/// Implementations gate the display power rail (`SystemConfig.pwr_pin`,
/// `OD_DEVICE_FLAG_PWR_PIN`, `OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW`) and park
/// SPI/control pins safely before removing power so the panel cannot be
/// phantom-powered through ESD clamp diodes.
pub trait PanelPowerGate {
    /// Whether this gate removes power from the panel while idle.
    fn switches_power_rail(&self) -> bool;

    /// Ensure the panel power rail is ON and bus pins are ready for SPI
    /// communication. Must be idempotent when the rail is already ON.
    fn power_on(&mut self) -> impl core::future::Future<Output = ()>;

    /// Park SPI bus pins safely (LOW) and turn the panel power rail OFF.
    /// For a switched rail, called after `DC` and `RST` are parked LOW.
    fn power_off(&mut self) -> impl core::future::Future<Output = ()>;
}

/// Default no-op [`PanelPowerGate`] for boards without a switched display power rail.
#[derive(Clone, Copy, Debug, Default)]
pub struct AlwaysOnPowerGate;

impl PanelPowerGate for AlwaysOnPowerGate {
    fn switches_power_rail(&self) -> bool {
        false
    }

    async fn power_on(&mut self) {}
    async fn power_off(&mut self) {}
}

/// Optional secondary SPI bus (`cs_pin_2`) for dual-CS split panels
/// (`DriveSeqEscape::CsSelect(1)`, e.g. `EP81_SPECTRA_1024x576`, `EP133_SPECTRA_1200x1600`).
pub trait SecondarySpi<E> {
    /// Returns `true` when a physical secondary SPI CS bus is wired.
    fn is_present(&self) -> bool;

    /// Write bytes on the secondary CS bus.
    fn write_secondary(&mut self, data: &[u8])
        -> impl core::future::Future<Output = Result<(), E>>;

    /// Read bytes on the secondary CS bus.
    fn read_secondary(
        &mut self,
        data: &mut [u8],
    ) -> impl core::future::Future<Output = Result<(), E>>;
}

/// Zero-sized default [`SecondarySpi`] for single-CS boards.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSecondarySpi;

impl<E> SecondarySpi<E> for NoSecondarySpi {
    fn is_present(&self) -> bool {
        false
    }

    async fn write_secondary(&mut self, _data: &[u8]) -> Result<(), E> {
        Ok(())
    }

    async fn read_secondary(&mut self, _data: &mut [u8]) -> Result<(), E> {
        Ok(())
    }
}

/// Adapter exposing any `embedded_hal_async::spi::SpiDevice` as a secondary CS bus.
pub struct SecondSpi<S>(pub S);

impl<S: SpiDevice> SecondarySpi<S::Error> for SecondSpi<S> {
    fn is_present(&self) -> bool {
        true
    }

    async fn write_secondary(&mut self, data: &[u8]) -> Result<(), S::Error> {
        self.0.write(data).await
    }

    async fn read_secondary(&mut self, data: &mut [u8]) -> Result<(), S::Error> {
        self.0.read(data).await
    }
}

/// Runtime-optional secondary SPI CS bus (`cs_pin_2`) for boards that resolve
/// single-CS vs dual-CS panels from FlexTLV at boot without duplicating
/// [`super::FlexDisplaySink`] monomorphizations.
pub struct OptionalSecondSpi<S>(pub Option<S>);

impl<S: SpiDevice> SecondarySpi<S::Error> for OptionalSecondSpi<S> {
    fn is_present(&self) -> bool {
        self.0.is_some()
    }

    async fn write_secondary(&mut self, data: &[u8]) -> Result<(), S::Error> {
        if let Some(spi) = self.0.as_mut() {
            spi.write(data).await
        } else {
            Ok(())
        }
    }

    async fn read_secondary(&mut self, data: &mut [u8]) -> Result<(), S::Error> {
        if let Some(spi) = self.0.as_mut() {
            spi.read(data).await
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum PanelPowerState {
    #[default]
    Off,
    On,
    ShuttingDown,
}
