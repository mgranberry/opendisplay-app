//! Generic Flex-bytecode async EPD driver (`OD-93`).
//!
//! Executes `DisplayPanel` (`0xB1`), `DisplayMode` (`0xAE`), and `DisplayLut` (`0xAF`)
//! sequences directly out of the active Flex config buffer with ~64 bytes of
//! state overhead, zero heap allocation, and 4 KiB DMA write coalescing.

use embassy_time::{with_timeout, Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;
use od_proto::config::FlexEnvelope;
use od_proto::drive_modes::sequence::{
    compute_plane_bytes, is_differential_two_plane, stored_mode_sequence, FlexSeqCursor,
    FlexSeqError, FlexSeqStep, SequenceSummary, SetPinState, SubstItem, DRIVE_SEQ_MAX_PAIRS,
    DRIVE_SEQ_SCRATCH_LEN,
};
pub use od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX;
use od_proto::generated::tlv_schema::{DisplayConfigRef, DisplayLut, DisplayMode, DisplayPanel};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;

use crate::epd::{plan_staged_write, EpdError, BUSY_ASSERT_SETTLE_MS, DIRECT_WRITE_MIN_LEN};
use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

const MIN_BUSY_TIMEOUT_MS: u64 = 1_000;
/// Settle delay (ms) after enabling a switched panel power rail on cold boot before pre-driving signals
/// (matches `Firmware_Unified` `OD_PANEL_RAIL_SETTLE_MS`).
pub const PANEL_RAIL_SETTLE_MS: u64 = 800;
/// Settle delay (ms) after re-enabling a switched panel power rail for a refresh.
pub const PANEL_RAIL_WAKE_SETTLE_MS: u64 = 100;
/// Settle delay (ms) after pre-driving idle `CS`/`DC`/`RST` levels before the first `RST` toggle
/// (matches `Firmware_Unified` `OD_PANEL_PIN_SETTLE_MS`).
pub const PANEL_PIN_SETTLE_MS: u64 = 100;
/// Minimum DMA staging bytes left at the front of `stage` when its tail holds a decompressed mode.
const MIN_DMA_STAGE_WITH_COMPRESSED_SEQ: usize = 512;
const COLOR_SCHEME_INHERIT: u8 = 0xFF;
const LUT_SLOT_NONE: u8 = 0xFF;
const LUT_SLOT_ID_MASK: u8 = 0x0F;
const LUT_SLOT_FLAG_COMPRESSED: u8 = 0x80;
const PANEL_FLAG_BUSY_USABLE: u8 = 0x01;

const LUT_VSN1_PATCH_OFFSET: usize = 3;
/// Reserved bits `6..4` of `DisplayLutHead.lut_slot`: must be 0 or the LUT packet is ignored.
const LUT_SLOT_RESERVED_MASK: u8 = 0x70;
/// Default ambient temperature (°C) used by `Subst` when caller has not supplied one.
const DEFAULT_SUBST_TEMP_C: i8 = 25;

/// Partition `stage_len` into `[0..seq_start)` for DMA staging and `[seq_start..stage_len)`
/// for a decompressed `DisplayMode` sequence, returning `None` if insufficient headroom remains.
const fn compressed_stage_partition(stage_len: usize) -> Option<usize> {
    if stage_len < MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ {
        None
    } else {
        Some(stage_len - MODE_SEQUENCE_OUTPUT_MAX)
    }
}

#[derive(Clone, Copy)]
struct PanelInfo {
    busy_usable: bool,
    busy_idle_high: bool,
    busy_timeout_ms: u64,
    busy_fixed_delay_ms: u64,
    sleep_offset: usize,
    sleep_len: usize,
}

#[derive(Clone, Copy)]
struct ModeSpan {
    offset: usize,
    len: usize,
    lut_slots: [u8; 8],
    vsn1: [u8; 8],
    passes: u8,
    is_fast_ext: bool,
    compressed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeTarget {
    Full,
    Fast,
    Partial,
}

/// Config acceptance, transfer preflight and execution must agree on how
/// many bytes can be streamed into each image escape.
fn plane_bytes_for_mode(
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
struct PreparedMode {
    summary: SequenceSummary,
    staged_seq: Option<(usize, usize)>,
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

/// Optional switched power-rail controller for [`FlexDisplaySink`].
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
/// [`FlexDisplaySink`] monomorphizations.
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
enum PanelPowerState {
    #[default]
    Off,
    On,
    ShuttingDown,
}

/// Hardware-agnostic Flex-sequence display sink over `embedded-hal-async`.
///
/// Reads `DisplayPanel` (`0xB1`), `DisplayMode` (`0xAE`), and `DisplayLut` (`0xAF`)
/// directly from `config_blob` in place (zero heap, zero duplicate config buffer).
pub struct FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR = AlwaysOnPowerGate, SPI2 = NoSecondarySpi> {
    spi: SPI,
    spi2: SPI2,
    active_cs: u8,
    dc: DC,
    rst: RST,
    busy: BUSY,
    power_gate: PWR,
    stage: &'a mut [u8],
    stage_len: usize,
    config_blob: &'a [u8],
    inflater: Option<&'a mut BoundedZlibInflater>,
    telemetry: Option<&'a crate::power::BoardTelemetry>,
    active_mode_offset: usize,
    active_mode_len: usize,
    active_mode_in_stage: bool,
    active_mode_stage_start: usize,
    seq_cursor: usize,
    plane_bytes: usize,
    plane_remaining: usize,
    active_rect: PartialRect,
    active_display: DisplayConfiguration,
    busy_usable: bool,
    busy_idle_high: bool,
    busy_timeout_ms: u64,
    busy_fixed_delay_ms: u64,
    active_lut_slots: [u8; 8],
    active_vsn1: [u8; 8],
    active_passes: u8,
    current_pass: u8,
    selected_mode: Option<u8>,
    active_explicit_mode: bool,
    active_is_partial: bool,
    skip_old_plane: bool,
    scratch: [u8; DRIVE_SEQ_SCRATCH_LEN],
    temperature_c: i8,
    keep_awake: bool,
    power_state: PanelPowerState,
}

impl<'a, SPI, DC, RST, BUSY, P>
    FlexDisplaySink<'a, SPI, DC, RST, BUSY, AlwaysOnPowerGate, NoSecondarySpi>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    /// Create a Flex display sink backed by `config_blob` and a caller-owned `stage` buffer.
    pub fn new(
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
        stage: &'a mut [u8],
        config_blob: &'a [u8],
    ) -> Self {
        Self::with_power_gate(spi, dc, rst, busy, AlwaysOnPowerGate, stage, config_blob)
    }
}

impl<'a, SPI, DC, RST, BUSY, PWR, P> FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR, NoSecondarySpi>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: PanelPowerGate,
{
    /// Create a Flex display sink with a config-driven [`PanelPowerGate`].
    pub fn with_power_gate(
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
        power_gate: PWR,
        stage: &'a mut [u8],
        config_blob: &'a [u8],
    ) -> Self {
        Self {
            spi,
            spi2: NoSecondarySpi,
            active_cs: 0,
            dc,
            rst,
            busy,
            power_gate,
            stage,
            stage_len: 0,
            config_blob,
            inflater: None,
            telemetry: None,
            active_mode_offset: 0,
            active_mode_len: 0,
            active_mode_in_stage: false,
            active_mode_stage_start: 0,
            seq_cursor: 0,
            plane_bytes: 0,
            plane_remaining: 0,
            active_rect: PartialRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            active_display: DisplayConfiguration {
                width: 0,
                height: 0,
                color_scheme: 0,
                supports_partial: false,
            },
            busy_usable: true,
            busy_idle_high: false,
            busy_timeout_ms: 30_000,
            busy_fixed_delay_ms: 0,
            active_lut_slots: [LUT_SLOT_NONE; 8],
            active_vsn1: [0; 8],
            active_passes: 1,
            current_pass: 0,
            selected_mode: None,
            active_explicit_mode: false,
            active_is_partial: false,
            skip_old_plane: false,
            scratch: [0u8; DRIVE_SEQ_SCRATCH_LEN],
            temperature_c: DEFAULT_SUBST_TEMP_C,
            keep_awake: false,
            power_state: PanelPowerState::Off,
        }
    }

    /// Attach a secondary SPI CS device (`cs_pin_2`) for dual-CS split panels
    /// (`DriveSeqEscape::CsSelect(1)`).
    pub fn with_secondary_spi<S2: SpiDevice<Error = SPI::Error>>(
        self,
        spi2: S2,
    ) -> FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR, SecondSpi<S2>> {
        self.map_secondary_spi(SecondSpi(spi2))
    }

    /// Attach a runtime-optional secondary SPI CS device (`cs_pin_2`) so boards
    /// can support both single-CS and dual-CS panels with one monomorphization.
    pub fn with_optional_secondary_spi<S2: SpiDevice<Error = SPI::Error>>(
        self,
        spi2: Option<S2>,
    ) -> FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR, OptionalSecondSpi<S2>> {
        self.map_secondary_spi(OptionalSecondSpi(spi2))
    }

    fn map_secondary_spi<SPI2: SecondarySpi<SPI::Error>>(
        self,
        spi2: SPI2,
    ) -> FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR, SPI2> {
        FlexDisplaySink {
            spi: self.spi,
            spi2,
            active_cs: self.active_cs,
            dc: self.dc,
            rst: self.rst,
            busy: self.busy,
            power_gate: self.power_gate,
            stage: self.stage,
            stage_len: self.stage_len,
            config_blob: self.config_blob,
            inflater: self.inflater,
            telemetry: self.telemetry,
            active_mode_offset: self.active_mode_offset,
            active_mode_len: self.active_mode_len,
            active_mode_in_stage: self.active_mode_in_stage,
            active_mode_stage_start: self.active_mode_stage_start,
            seq_cursor: self.seq_cursor,
            plane_bytes: self.plane_bytes,
            plane_remaining: self.plane_remaining,
            active_rect: self.active_rect,
            active_display: self.active_display,
            busy_usable: self.busy_usable,
            busy_idle_high: self.busy_idle_high,
            busy_timeout_ms: self.busy_timeout_ms,
            busy_fixed_delay_ms: self.busy_fixed_delay_ms,
            active_lut_slots: self.active_lut_slots,
            active_vsn1: self.active_vsn1,
            active_passes: self.active_passes,
            current_pass: self.current_pass,
            selected_mode: self.selected_mode,
            active_explicit_mode: self.active_explicit_mode,
            active_is_partial: self.active_is_partial,
            skip_old_plane: self.skip_old_plane,
            scratch: self.scratch,
            temperature_c: self.temperature_c,
            keep_awake: self.keep_awake,
            power_state: self.power_state,
        }
    }
}

impl<'a, SPI, DC, RST, BUSY, PWR, SPI2, P> FlexDisplaySink<'a, SPI, DC, RST, BUSY, PWR, SPI2>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: PanelPowerGate,
    SPI2: SecondarySpi<SPI::Error>,
{
    /// Attach a caller-owned [`BoundedZlibInflater`] for decompressing compressed
    /// `DisplayMode` sequences and `DisplayLut` tables without stack allocation.
    pub fn with_inflater(mut self, inflater: &'a mut BoundedZlibInflater) -> Self {
        self.inflater = Some(inflater);
        self
    }

    /// Attach the board's [`crate::power::BoardTelemetry`] so every EPD refresh
    /// automatically marks `epd_refresh_active` for idle-OCV battery holdoff (`OD-185`).
    pub fn with_telemetry(mut self, telemetry: &'a crate::power::BoardTelemetry) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    /// Borrow or replace the caller-owned [`BoundedZlibInflater`] used for compressed
    /// `DisplayMode` sequences and `DisplayLut` tables.
    pub fn set_inflater(&mut self, inflater: &'a mut BoundedZlibInflater) {
        self.inflater = Some(inflater);
    }

    /// Update the ambient temperature (°C) used by `DriveSeqEscape::Subst`.
    pub fn set_temperature_c(&mut self, temp_c: i8) {
        self.temperature_c = temp_c;
    }

    /// Returns `true` if the active Flex config defines a full-refresh drive mode
    /// matching `color_scheme` (e.g., `ColorScheme::Gray4` on dual-mode mono panels).
    pub fn has_color_scheme(&self, color_scheme: u8) -> bool {
        self.find_mode_span(color_scheme, ModeTarget::Full)
            .is_some()
    }

    /// Park the control pins and turn off the panel rail when it is switched.
    ///
    /// Cancellation-safe (`T13`): transitions to `ShuttingDown` after parking
    /// pins and only marks `Off` once `power_gate.power_off()` completes, so a
    /// subsequent `abort()` finishes gate shutdown without replaying sleep SPI
    /// on already-parked pins.
    pub async fn power_off_idle(&mut self) {
        if self.power_state != PanelPowerState::ShuttingDown {
            let _ = self.dc.set_low();
            if self.power_gate.switches_power_rail() {
                let _ = self.rst.set_low();
            } else {
                let _ = self.rst.set_high();
            }
            self.power_state = PanelPowerState::ShuttingDown;
        }
        self.power_gate.power_off().await;
        self.power_state = PanelPowerState::Off;
    }

    /// Update the active Flex config slice (e.g. after a runtime config commit).
    pub fn set_config_blob(&mut self, config_blob: &'a [u8]) {
        self.config_blob = config_blob;
    }

    #[inline]
    fn dma_stage_cap(&self) -> usize {
        if self.active_mode_in_stage {
            self.active_mode_stage_start
        } else {
            self.stage.len()
        }
    }

    async fn spi_write_active(&mut self, data: &[u8]) -> Result<(), FlexEpdError<SPI::Error, P>> {
        if self.active_cs == 1 {
            self.spi2
                .write_secondary(data)
                .await
                .map_err(EpdError::Spi)?;
        } else {
            self.spi.write(data).await.map_err(EpdError::Spi)?;
        }
        Ok(())
    }

    async fn send_command(&mut self, cmd: u8) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.dc.set_low().map_err(EpdError::Pin)?;
        self.spi_write_active(&[cmd]).await
    }

    async fn send_data(&mut self, data: &[u8]) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.dc.set_high().map_err(EpdError::Pin)?;
        self.spi_write_active(data).await
    }

    async fn wait_busy_idle(&mut self) -> Result<(), FlexEpdError<SPI::Error, P>> {
        if !self.busy_usable {
            Timer::after(Duration::from_millis(self.busy_fixed_delay_ms)).await;
            return Ok(());
        }
        // Allow the panel controller time to assert BUSY after SPI commands such as
        // 0x04 (Power On), 0x12 (Refresh), or 0x02 (Power Off) before sampling idle.
        Timer::after(Duration::from_millis(BUSY_ASSERT_SETTLE_MS)).await;
        let is_idle = if self.busy_idle_high {
            self.busy.is_high().map_err(EpdError::Pin)?
        } else {
            self.busy.is_low().map_err(EpdError::Pin)?
        };
        if is_idle {
            return Ok(());
        }
        let timeout = Duration::from_millis(self.busy_timeout_ms.max(MIN_BUSY_TIMEOUT_MS));
        let res = if self.busy_idle_high {
            with_timeout(timeout, self.busy.wait_for_high()).await
        } else {
            with_timeout(timeout, self.busy.wait_for_low()).await
        };
        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(EpdError::BusyTimeout.into()),
        }
    }

    async fn flush_stage(&mut self) -> Result<(), FlexEpdError<SPI::Error, P>> {
        if self.stage_len > 0 {
            self.dc.set_high().map_err(EpdError::Pin)?;
            if self.active_cs == 1 {
                self.spi2
                    .write_secondary(&self.stage[..self.stage_len])
                    .await
                    .map_err(EpdError::Spi)?;
            } else {
                self.spi
                    .write(&self.stage[..self.stage_len])
                    .await
                    .map_err(EpdError::Spi)?;
            }
            self.stage_len = 0;
        }
        Ok(())
    }

    async fn write_staged_bytes(
        &mut self,
        packed: &[u8],
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        let plan = plan_staged_write(
            self.stage_len,
            self.dma_stage_cap(),
            DIRECT_WRITE_MIN_LEN,
            packed.len(),
        );
        if plan.flush_staged_first {
            self.flush_stage().await?;
        }
        if plan.write_packed_direct {
            return self.send_data(packed).await;
        }
        if packed.is_empty() {
            return Ok(());
        }
        self.stage[self.stage_len..self.stage_len + packed.len()].copy_from_slice(packed);
        self.stage_len += packed.len();
        Ok(())
    }

    fn find_panel(&self) -> Option<PanelInfo> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let panel = env.tlvs().get::<DisplayPanel<'_>>().ok().flatten()?;
        let sleep_seq = panel.sleep_sequence();
        let base_ptr = self.config_blob.as_ptr() as usize;
        let offset = (sleep_seq.as_ptr() as usize).checked_sub(base_ptr)?;
        Some(PanelInfo {
            busy_usable: (panel.panel_flags() & PANEL_FLAG_BUSY_USABLE) != 0,
            busy_idle_high: panel.busy_idle_level() != 0,
            busy_timeout_ms: u64::from(panel.busy_timeout_ms()),
            busy_fixed_delay_ms: u64::from(panel.busy_fixed_delay_ms()),
            sleep_offset: offset,
            sleep_len: sleep_seq.len(),
        })
    }

    fn mode_is_fast_ext(mode: &DisplayMode<'_>) -> bool {
        let Some(ext) = od_proto::config::display_mode_extension(mode.seq_len(), mode.tail())
        else {
            return false;
        };
        if ext.first() != Some(&(wire::OD_DRIVE_MODE_EXT_VERSION as u8)) {
            return false;
        }
        let flags = ext
            .get(wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize)
            .copied()
            .unwrap_or(0);
        (flags & (wire::OD_DRIVE_MODE_FLAG_FAST as u8)) != 0
    }

    fn active_lut_slot(&self) -> u8 {
        self.active_lut_slots[usize::from(self.current_pass).min(self.active_lut_slots.len() - 1)]
    }

    fn active_vsn1_byte(&self) -> u8 {
        self.active_vsn1[usize::from(self.current_pass).min(self.active_vsn1.len() - 1)]
    }

    fn mode_span_from(base_ptr: usize, mode: &DisplayMode<'_>) -> Option<ModeSpan> {
        let (seq, compressed) = stored_mode_sequence(mode)?;
        let offset = (seq.as_ptr() as usize).checked_sub(base_ptr)?;
        Some(ModeSpan {
            offset,
            len: seq.len(),
            lut_slots: *mode.lut_slot(),
            vsn1: *mode.vsn1(),
            passes: mode.passes().clamp(1, 8),
            is_fast_ext: Self::mode_is_fast_ext(mode),
            compressed,
        })
    }

    fn find_mode_span(&self, color_scheme: u8, target: ModeTarget) -> Option<ModeSpan> {
        Self::find_mode_span_in(self.config_blob, color_scheme, target)
    }

    fn find_mode_span_in(
        config_blob: &[u8],
        color_scheme: u8,
        target: ModeTarget,
    ) -> Option<ModeSpan> {
        let env = FlexEnvelope::parse(config_blob).ok()?;
        let base_ptr = config_blob.as_ptr() as usize;
        let default_cs = env
            .tlvs()
            .get::<DisplayConfigRef<'_>>()
            .ok()
            .flatten()
            .map_or(color_scheme, |d| d.color_scheme());
        let mut fallback: Option<ModeSpan> = None;
        for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
            let Ok((_, mode)) = item else { continue };
            if mode.instance_number() != 0 {
                continue;
            }
            let effective_cs = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
                default_cs
            } else {
                mode.color_scheme()
            };
            if effective_cs != color_scheme {
                continue;
            }
            let Some(span) = Self::mode_span_from(base_ptr, &mode) else {
                continue;
            };
            let is_partial = mode.mode_name().starts_with(b"partial");
            let is_fast = span.is_fast_ext || mode.mode_name().starts_with(b"fast");
            match target {
                ModeTarget::Partial => {
                    if is_partial {
                        return Some(span);
                    }
                }
                ModeTarget::Fast => {
                    if !is_partial && is_fast {
                        return Some(span);
                    }
                }
                ModeTarget::Full => {
                    if !is_partial {
                        if !is_fast {
                            return Some(span);
                        }
                        if fallback.is_none() {
                            fallback = Some(span);
                        }
                    }
                }
            }
        }
        fallback
    }

    /// Find the byte offset immediately after the final `Image`/`ImageSlice`
    /// escape in `seq`, used to jump into a `"fast"` mode's post-RAM activation
    /// tail when `RefreshMode::Fast` arrives on Direct/Pipe `END`.
    fn find_post_image_offset(seq: &[u8]) -> Option<usize> {
        let mut cursor = FlexSeqCursor::new(seq);
        let mut after_image = None;
        while let Some(step) = cursor.next_step().ok()? {
            if matches!(step, FlexSeqStep::Image | FlexSeqStep::ImageSlice { .. }) {
                after_image = Some(cursor.position());
            }
        }
        after_image
    }

    /// Switch the remaining refresh tail to the matching `"fast"` Flex mode
    /// when `RefreshMode::Fast` is requested on a full-frame Direct/Pipe write
    /// and the config provides a verified compatible `"fast"` mode (same pass
    /// count, LUT slot, and byte-for-byte identical pre-`Image` + `Image` prefix).
    fn try_switch_to_fast_tail(&mut self) {
        if self.active_mode_in_stage {
            return;
        }
        let Some(fast) = self.find_mode_span(self.active_display.color_scheme, ModeTarget::Fast)
        else {
            return;
        };
        if fast.compressed {
            return;
        }
        let passes = usize::from(self.active_passes).min(self.active_lut_slots.len());
        if fast.passes != self.active_passes
            || fast.lut_slots[..passes] != self.active_lut_slots[..passes]
            || fast.vsn1[..passes] != self.active_vsn1[..passes]
        {
            return;
        }
        let Some(cur_seq) = self
            .config_blob
            .get(self.active_mode_offset..self.active_mode_offset + self.active_mode_len)
        else {
            return;
        };
        let Some(fast_seq) = self.config_blob.get(fast.offset..fast.offset + fast.len) else {
            return;
        };
        let Some(cur_post_image) = Self::find_post_image_offset(cur_seq) else {
            return;
        };
        if self.seq_cursor != cur_post_image
            || Self::find_post_image_offset(&cur_seq[cur_post_image..]).is_some()
        {
            return;
        }
        let Some(fast_post_image) = Self::find_post_image_offset(fast_seq) else {
            return;
        };
        if cur_seq[..cur_post_image] != fast_seq[..fast_post_image] {
            return;
        }
        // Semantically preflight the candidate fast sequence before switching so an
        // unsupported fast-only escape (e.g. CsSelect(1) on a single-CS board, bad
        // SET_PIN, or missing LUT) retains the already-validated full tail.
        if Self::validate_sequence_bytes(
            self.inflater.as_deref_mut(),
            self.config_blob,
            self.spi2.is_present(),
            self.stage,
            fast_seq,
            fast,
            self.active_display,
            self.active_rect,
        )
        .is_err()
        {
            return;
        }
        self.active_mode_offset = fast.offset;
        self.active_mode_len = fast.len;
        self.seq_cursor = fast_post_image;
    }

    fn find_mode_span_by_index(&self, mode_index: u8) -> Option<ModeSpan> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let base_ptr = self.config_blob.as_ptr() as usize;
        for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
            let Ok((_, mode)) = item else { continue };
            if mode.instance_number() != 0 || mode.mode_index() != mode_index {
                continue;
            }
            return Self::mode_span_from(base_ptr, &mode);
        }
        None
    }

    fn find_lut_span_in(
        config_blob: &[u8],
        slot: u8,
    ) -> Result<(usize, usize, bool), FlexEpdError<SPI::Error, P>> {
        if slot == LUT_SLOT_NONE || slot > LUT_SLOT_ID_MASK {
            return Err(FlexEpdError::InvalidSequence);
        }
        let env = FlexEnvelope::parse(config_blob).map_err(|_| FlexEpdError::InvalidSequence)?;
        let base_ptr = config_blob.as_ptr() as usize;
        for item in env.tlvs().iter_of::<DisplayLut<'_>>() {
            let Ok((_, lut)) = item else { continue };
            if lut.instance_number() != 0 || (lut.lut_slot() & LUT_SLOT_RESERVED_MASK) != 0 {
                continue;
            }
            if (lut.lut_slot() & LUT_SLOT_ID_MASK) == slot {
                let compressed = (lut.lut_slot() & LUT_SLOT_FLAG_COMPRESSED) != 0;
                let tail = lut.tail();
                let offset = (tail.as_ptr() as usize)
                    .checked_sub(base_ptr)
                    .ok_or(FlexEpdError::InvalidSequence)?;
                return Ok((offset, tail.len(), compressed));
            }
        }
        Err(FlexEpdError::InvalidSequence)
    }

    fn find_lut_span(&self, slot: u8) -> Result<(usize, usize, bool), FlexEpdError<SPI::Error, P>> {
        Self::find_lut_span_in(self.config_blob, slot)
    }

    #[inline(never)]
    fn decompress_lut_into_buf(
        inflater: Option<&mut BoundedZlibInflater>,
        config_blob: &[u8],
        lut_off: usize,
        lut_len: usize,
        out: &mut [u8],
    ) -> Result<usize, FlexEpdError<SPI::Error, P>> {
        let compressed = config_blob
            .get(lut_off..lut_off + lut_len)
            .ok_or(FlexEpdError::InvalidSequence)?;
        let inflater = inflater.ok_or(FlexEpdError::InvalidSequence)?;
        inflater
            .inflate_raw(compressed, out)
            .map_err(|_| FlexEpdError::InvalidSequence)
    }

    fn active_sequence(&self) -> &[u8] {
        if self.active_mode_in_stage {
            self.stage
                .get(
                    self.active_mode_stage_start
                        ..self.active_mode_stage_start + self.active_mode_len,
                )
                .unwrap_or(&[])
        } else {
            self.config_blob
                .get(self.active_mode_offset..self.active_mode_offset + self.active_mode_len)
                .unwrap_or(&[])
        }
    }

    #[inline(never)]
    fn decompress_mode_into_stage(
        &mut self,
        span: ModeSpan,
    ) -> Result<(usize, usize), FlexEpdError<SPI::Error, P>> {
        Self::decompress_mode_into_buf(
            self.inflater.as_deref_mut(),
            self.config_blob,
            span,
            self.stage,
        )
    }

    #[inline(never)]
    fn decompress_mode_into_buf(
        inflater: Option<&mut BoundedZlibInflater>,
        config_blob: &[u8],
        span: ModeSpan,
        stage: &mut [u8],
    ) -> Result<(usize, usize), FlexEpdError<SPI::Error, P>> {
        let seq_start =
            compressed_stage_partition(stage.len()).ok_or(FlexEpdError::InvalidSequence)?;
        let compressed = config_blob
            .get(span.offset..span.offset + span.len)
            .ok_or(FlexEpdError::InvalidSequence)?;
        let inflater = inflater.ok_or(FlexEpdError::InvalidSequence)?;
        let out_len = inflater
            .inflate_raw(compressed, &mut stage[seq_start..])
            .map_err(|_| FlexEpdError::InvalidSequence)?;
        Ok((seq_start, out_len))
    }

    fn validate_cs_select(
        sel: u8,
        has_secondary_spi: bool,
    ) -> Result<u8, FlexEpdError<SPI::Error, P>> {
        if sel == 0 {
            Ok(0)
        } else if sel == 1 {
            if has_secondary_spi {
                Ok(1)
            } else {
                Err(FlexEpdError::UnsupportedEscape(
                    wire::DriveSeqEscape::CsSelect as u8,
                ))
            }
        } else {
            Err(FlexEpdError::InvalidSequence)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_sequence_bytes(
        mut inflater: Option<&mut BoundedZlibInflater>,
        config_blob: &[u8],
        has_secondary_spi: bool,
        lut_scratch: &mut [u8],
        seq: &[u8],
        span: ModeSpan,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<SequenceSummary, FlexEpdError<SPI::Error, P>> {
        let mut cursor = FlexSeqCursor::new(seq);
        let mut image_count = 0usize;
        let mut has_window = false;
        let mut expected_slice: Option<(u8, u8)> = None;
        while let Some(step) = cursor.next_step()? {
            match step {
                FlexSeqStep::Command { .. }
                | FlexSeqStep::Busy
                | FlexSeqStep::DelayMs(_)
                | FlexSeqStep::WriteScratch { .. } => {}
                FlexSeqStep::Image => {
                    if expected_slice.is_some() {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    image_count += 1;
                }
                FlexSeqStep::ImageSlice {
                    slice: part,
                    slice_of: of,
                } => {
                    match expected_slice {
                        None => {
                            if part != 0 {
                                return Err(FlexEpdError::InvalidSequence);
                            }
                            expected_slice = (of > 1).then_some((1, of));
                        }
                        Some((exp_part, exp_of)) => {
                            if part != exp_part || of != exp_of {
                                return Err(FlexEpdError::InvalidSequence);
                            }
                            expected_slice = (part + 1 < of).then_some((part + 1, of));
                        }
                    }
                    image_count += 1;
                }
                FlexSeqStep::SetPin { pin_id, state } => {
                    if !matches!(
                        wire::DriveSeqPinRef::from_wire(u32::from(pin_id)),
                        Some(wire::DriveSeqPinRef::Reset | wire::DriveSeqPinRef::Dc)
                    ) || !matches!(state, SetPinState::Low | SetPinState::High)
                    {
                        return Err(FlexEpdError::UnsupportedEscape(
                            wire::DriveSeqEscape::SetPin as u8,
                        ));
                    }
                }
                FlexSeqStep::Lut => {
                    for &slot in &span.lut_slots[..usize::from(span.passes)] {
                        let (off, len, compressed) = Self::find_lut_span_in(config_blob, slot)?;
                        if compressed {
                            let _ = Self::decompress_lut_into_buf(
                                inflater.as_deref_mut(),
                                config_blob,
                                off,
                                len,
                                lut_scratch,
                            )?;
                        }
                    }
                }
                FlexSeqStep::LutSlice { offset, length } => {
                    let end = usize::from(offset)
                        .checked_add(usize::from(length))
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    for &slot in &span.lut_slots[..usize::from(span.passes)] {
                        let (lut_off, lut_len, compressed) =
                            Self::find_lut_span_in(config_blob, slot)?;
                        let raw_len = if compressed {
                            Self::decompress_lut_into_buf(
                                inflater.as_deref_mut(),
                                config_blob,
                                lut_off,
                                lut_len,
                                lut_scratch,
                            )?
                        } else {
                            lut_len
                        };
                        if end > raw_len {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                    }
                }
                FlexSeqStep::Window(_) => {
                    has_window = true;
                }
                FlexSeqStep::Fill(spec) => {
                    let _ = spec
                        .byte_count(display.width, display.height, rect)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                }
                FlexSeqStep::Subst(pairs) => {
                    for idx in 0..pairs.len() {
                        let item = pairs.get(idx).ok_or(FlexEpdError::InvalidSequence)?;
                        if let SubstItem::LutByte(lut_idx) = item {
                            let lut_idx = usize::from(lut_idx);
                            for &slot in &span.lut_slots[..usize::from(span.passes)] {
                                let (lut_off, lut_len, compressed) =
                                    Self::find_lut_span_in(config_blob, slot)?;
                                let raw_len = if compressed {
                                    Self::decompress_lut_into_buf(
                                        inflater.as_deref_mut(),
                                        config_blob,
                                        lut_off,
                                        lut_len,
                                        lut_scratch,
                                    )?
                                } else {
                                    lut_len
                                };
                                if lut_idx >= raw_len {
                                    return Err(FlexEpdError::InvalidSequence);
                                }
                            }
                        }
                    }
                }
                FlexSeqStep::CsSelect(sel) => {
                    let _ = Self::validate_cs_select(sel, has_secondary_spi)?;
                }
                FlexSeqStep::ReadScratch { .. } => {
                    // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] and requires pin-selectable
                    // MISO sampling, which FlexDisplaySink does not yet wire. Fail closed upfront.
                    return Err(FlexEpdError::UnsupportedEscape(
                        wire::DriveSeqEscape::ReadScratch as u8,
                    ));
                }
            }
        }
        if expected_slice.is_some() {
            return Err(FlexEpdError::InvalidSequence);
        }
        Ok(SequenceSummary {
            image_count,
            has_window,
        })
    }

    fn prepare_and_validate_mode(
        &mut self,
        span: ModeSpan,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<PreparedMode, FlexEpdError<SPI::Error, P>> {
        let has_spi2 = self.spi2.is_present();
        if span.compressed {
            let (seq_start, seq_len) = self.decompress_mode_into_stage(span)?;
            let (lut_scratch, seq_area) = self.stage.split_at_mut(seq_start);
            let summary = Self::validate_sequence_bytes(
                self.inflater.as_deref_mut(),
                self.config_blob,
                has_spi2,
                lut_scratch,
                &seq_area[..seq_len],
                span,
                display,
                rect,
            )?;
            Ok(PreparedMode {
                summary,
                staged_seq: Some((seq_start, seq_len)),
            })
        } else {
            let seq = self
                .config_blob
                .get(span.offset..span.offset + span.len)
                .ok_or(FlexEpdError::InvalidSequence)?;
            let summary = Self::validate_sequence_bytes(
                self.inflater.as_deref_mut(),
                self.config_blob,
                has_spi2,
                self.stage,
                seq,
                span,
                display,
                rect,
            )?;
            Ok(PreparedMode {
                summary,
                staged_seq: None,
            })
        }
    }

    async fn step_until_image_or_end(&mut self) -> Result<bool, FlexEpdError<SPI::Error, P>> {
        enum ExecAction {
            End,
            Command {
                cmd: u8,
                data_start: usize,
                data_end: usize,
            },
            Busy,
            Subst {
                items: [SubstItem; DRIVE_SEQ_MAX_PAIRS],
                count: usize,
                needs_lut: bool,
            },
            Image,
            DelayMs(u16),
            SetPin {
                pin_id: u8,
                state: SetPinState,
            },
            Lut,
            LutSlice {
                offset: u16,
                length: u16,
            },
            Window {
                buf: [u8; DRIVE_SEQ_MAX_PAIRS],
                count: usize,
            },
            Fill(od_proto::drive_modes::sequence::FillSpec),
            CsSelect(u8),
            ReadScratch,
            WriteScratch {
                command: u8,
                offset: u8,
                length: u8,
            },
        }

        loop {
            let (action, next_pos) = {
                let mut cursor = FlexSeqCursor::new_at(self.active_sequence(), self.seq_cursor);
                let before = cursor.position();
                let step = cursor.next_step()?;
                let after = cursor.position();
                let action = match step {
                    None => ExecAction::End,
                    Some(FlexSeqStep::Command { cmd, .. }) => ExecAction::Command {
                        cmd,
                        data_start: before + 2,
                        data_end: after,
                    },
                    Some(FlexSeqStep::Busy) => ExecAction::Busy,
                    Some(FlexSeqStep::Subst(pairs)) => {
                        let count = pairs.len();
                        let mut items = [SubstItem::Literal(0); DRIVE_SEQ_MAX_PAIRS];
                        let mut needs_lut = false;
                        for (idx, slot) in items.iter_mut().enumerate().take(count) {
                            let item = pairs.get(idx).ok_or(FlexEpdError::InvalidSequence)?;
                            if matches!(item, SubstItem::LutByte(_)) {
                                needs_lut = true;
                            }
                            *slot = item;
                        }
                        ExecAction::Subst {
                            items,
                            count,
                            needs_lut,
                        }
                    }
                    Some(FlexSeqStep::Image | FlexSeqStep::ImageSlice { .. }) => ExecAction::Image,
                    Some(FlexSeqStep::DelayMs(ms)) => ExecAction::DelayMs(ms),
                    Some(FlexSeqStep::SetPin { pin_id, state }) => {
                        ExecAction::SetPin { pin_id, state }
                    }
                    Some(FlexSeqStep::Lut) => ExecAction::Lut,
                    Some(FlexSeqStep::LutSlice { offset, length }) => {
                        ExecAction::LutSlice { offset, length }
                    }
                    Some(FlexSeqStep::Window(pairs)) => {
                        let count = pairs.len();
                        let mut buf = [0u8; DRIVE_SEQ_MAX_PAIRS];
                        for (idx, slot) in buf.iter_mut().enumerate().take(count) {
                            *slot = pairs
                                .eval(
                                    idx,
                                    self.active_display.width,
                                    self.active_display.height,
                                    self.active_rect,
                                )
                                .ok_or(FlexEpdError::InvalidSequence)?;
                        }
                        ExecAction::Window { buf, count }
                    }
                    Some(FlexSeqStep::Fill(spec)) => ExecAction::Fill(spec),
                    Some(FlexSeqStep::CsSelect(sel)) => ExecAction::CsSelect(sel),
                    Some(FlexSeqStep::ReadScratch { .. }) => ExecAction::ReadScratch,
                    Some(FlexSeqStep::WriteScratch {
                        command,
                        offset,
                        length,
                    }) => ExecAction::WriteScratch {
                        command,
                        offset,
                        length,
                    },
                };
                (action, after)
            };

            match action {
                ExecAction::End => {
                    self.seq_cursor = next_pos;
                    return Ok(false);
                }
                ExecAction::Command {
                    cmd,
                    data_start,
                    data_end,
                } => {
                    self.seq_cursor = next_pos;
                    self.send_command(cmd).await?;
                    if data_start < data_end {
                        let mut tmp = [0u8; 128];
                        let mut pos = data_start;
                        while pos < data_end {
                            let n = (data_end - pos).min(tmp.len());
                            tmp[..n].copy_from_slice(&self.active_sequence()[pos..pos + n]);
                            self.send_data(&tmp[..n]).await?;
                            pos += n;
                        }
                    }
                }
                ExecAction::Busy => {
                    self.seq_cursor = next_pos;
                    self.wait_busy_idle().await?;
                }
                ExecAction::Subst {
                    items,
                    count,
                    needs_lut,
                } => {
                    self.seq_cursor = next_pos;
                    let vsn1 = self.active_vsn1_byte();
                    let mut lut_in_stage_len: Option<usize> = None;
                    let mut lut_raw_span: Option<(usize, usize)> = None;
                    if needs_lut {
                        let (lut_off, lut_len, compressed) =
                            self.find_lut_span(self.active_lut_slot())?;
                        if compressed {
                            self.flush_stage().await?;
                            let cap = self.dma_stage_cap();
                            let n = Self::decompress_lut_into_buf(
                                self.inflater.as_deref_mut(),
                                self.config_blob,
                                lut_off,
                                lut_len,
                                &mut self.stage[..cap],
                            )?;
                            lut_in_stage_len = Some(n);
                        } else {
                            lut_raw_span = Some((lut_off, lut_len));
                        }
                    }
                    let mut buf = [0u8; DRIVE_SEQ_MAX_PAIRS];
                    for idx in 0..count {
                        buf[idx] = match items[idx] {
                            SubstItem::Literal(val) => val,
                            SubstItem::Temperature => self.temperature_c as u8,
                            SubstItem::LutByte(lut_idx) => {
                                let lut_idx = usize::from(lut_idx);
                                let lut_slice: &[u8] = if let Some(n) = lut_in_stage_len {
                                    &self.stage[..n]
                                } else if let Some((off, len)) = lut_raw_span {
                                    &self.config_blob[off..off + len]
                                } else {
                                    return Err(FlexEpdError::InvalidSequence);
                                };
                                if lut_idx >= lut_slice.len() {
                                    return Err(FlexEpdError::InvalidSequence);
                                }
                                if lut_idx == LUT_VSN1_PATCH_OFFSET && vsn1 != 0 {
                                    vsn1
                                } else {
                                    lut_slice[lut_idx]
                                }
                            }
                        };
                    }
                    self.send_command(buf[0]).await?;
                    if count > 1 {
                        self.send_data(&buf[1..count]).await?;
                    }
                }
                ExecAction::Image => {
                    self.seq_cursor = next_pos;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    return Ok(true);
                }
                ExecAction::DelayMs(ms) => {
                    self.seq_cursor = next_pos;
                    Timer::after(Duration::from_millis(u64::from(ms))).await;
                }
                ExecAction::SetPin { pin_id, state } => {
                    self.seq_cursor = next_pos;
                    self.flush_stage().await?;
                    match wire::DriveSeqPinRef::from_wire(u32::from(pin_id)) {
                        Some(wire::DriveSeqPinRef::Reset) => match state {
                            SetPinState::Low => self.rst.set_low().map_err(EpdError::Pin)?,
                            SetPinState::High => self.rst.set_high().map_err(EpdError::Pin)?,
                            SetPinState::HighZ => {
                                return Err(FlexEpdError::UnsupportedEscape(
                                    wire::DriveSeqEscape::SetPin as u8,
                                ));
                            }
                        },
                        Some(wire::DriveSeqPinRef::Dc) => match state {
                            SetPinState::Low => self.dc.set_low().map_err(EpdError::Pin)?,
                            SetPinState::High => self.dc.set_high().map_err(EpdError::Pin)?,
                            SetPinState::HighZ => {
                                return Err(FlexEpdError::UnsupportedEscape(
                                    wire::DriveSeqEscape::SetPin as u8,
                                ));
                            }
                        },
                        _ => {
                            return Err(FlexEpdError::UnsupportedEscape(
                                wire::DriveSeqEscape::SetPin as u8,
                            ));
                        }
                    }
                }
                ExecAction::Lut => {
                    self.seq_cursor = next_pos;
                    let (lut_off, lut_len, compressed) =
                        self.find_lut_span(self.active_lut_slot())?;
                    let vsn1 = self.active_vsn1_byte();
                    if compressed {
                        self.flush_stage().await?;
                        let cap = self.dma_stage_cap();
                        let raw_len = Self::decompress_lut_into_buf(
                            self.inflater.as_deref_mut(),
                            self.config_blob,
                            lut_off,
                            lut_len,
                            &mut self.stage[..cap],
                        )?;
                        if vsn1 != 0 && LUT_VSN1_PATCH_OFFSET < raw_len {
                            self.stage[LUT_VSN1_PATCH_OFFSET] = vsn1;
                        }
                        self.dc.set_high().map_err(EpdError::Pin)?;
                        if self.active_cs == 1 {
                            self.spi2
                                .write_secondary(&self.stage[..raw_len])
                                .await
                                .map_err(EpdError::Spi)?;
                        } else {
                            self.spi
                                .write(&self.stage[..raw_len])
                                .await
                                .map_err(EpdError::Spi)?;
                        }
                    } else {
                        let mut tmp = [0u8; 128];
                        let mut pos = 0;
                        while pos < lut_len {
                            let n = (lut_len - pos).min(tmp.len());
                            tmp[..n].copy_from_slice(
                                &self.config_blob[lut_off + pos..lut_off + pos + n],
                            );
                            if vsn1 != 0
                                && LUT_VSN1_PATCH_OFFSET >= pos
                                && LUT_VSN1_PATCH_OFFSET < pos + n
                            {
                                tmp[LUT_VSN1_PATCH_OFFSET - pos] = vsn1;
                            }
                            self.send_data(&tmp[..n]).await?;
                            pos += n;
                        }
                    }
                }
                ExecAction::LutSlice { offset, length } => {
                    self.seq_cursor = next_pos;
                    let off = usize::from(offset);
                    let slice_len = usize::from(length);
                    let (lut_off, lut_len, compressed) =
                        self.find_lut_span(self.active_lut_slot())?;
                    let vsn1 = self.active_vsn1_byte();
                    let end = off
                        .checked_add(slice_len)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    if compressed {
                        self.flush_stage().await?;
                        let cap = self.dma_stage_cap();
                        let raw_len = Self::decompress_lut_into_buf(
                            self.inflater.as_deref_mut(),
                            self.config_blob,
                            lut_off,
                            lut_len,
                            &mut self.stage[..cap],
                        )?;
                        if end > raw_len {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        if vsn1 != 0 && LUT_VSN1_PATCH_OFFSET < raw_len {
                            self.stage[LUT_VSN1_PATCH_OFFSET] = vsn1;
                        }
                        self.dc.set_high().map_err(EpdError::Pin)?;
                        if self.active_cs == 1 {
                            self.spi2
                                .write_secondary(&self.stage[off..end])
                                .await
                                .map_err(EpdError::Spi)?;
                        } else {
                            self.spi
                                .write(&self.stage[off..end])
                                .await
                                .map_err(EpdError::Spi)?;
                        }
                    } else {
                        if end > lut_len {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        let mut tmp = [0u8; 128];
                        let mut pos = 0;
                        while pos < slice_len {
                            let n = (slice_len - pos).min(tmp.len());
                            tmp[..n].copy_from_slice(
                                &self.config_blob[lut_off + off + pos..lut_off + off + pos + n],
                            );
                            if vsn1 != 0
                                && LUT_VSN1_PATCH_OFFSET >= off + pos
                                && LUT_VSN1_PATCH_OFFSET < off + pos + n
                            {
                                tmp[LUT_VSN1_PATCH_OFFSET - (off + pos)] = vsn1;
                            }
                            self.send_data(&tmp[..n]).await?;
                            pos += n;
                        }
                    }
                }
                ExecAction::Window { buf, count } => {
                    self.seq_cursor = next_pos;
                    self.send_command(buf[0]).await?;
                    if count > 1 {
                        self.send_data(&buf[1..count]).await?;
                    }
                }
                ExecAction::Fill(spec) => {
                    let mut remaining = spec
                        .byte_count(
                            self.active_display.width,
                            self.active_display.height,
                            self.active_rect,
                        )
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    self.seq_cursor = next_pos;
                    self.flush_stage().await?;
                    self.send_command(spec.command).await?;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    let chunk = self.dma_stage_cap().min(512);
                    if chunk == 0 {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.stage[..chunk].fill(spec.fill_byte);
                    while remaining > 0 {
                        let n = remaining.min(chunk);
                        if self.active_cs == 1 {
                            self.spi2
                                .write_secondary(&self.stage[..n])
                                .await
                                .map_err(EpdError::Spi)?;
                        } else {
                            self.spi
                                .write(&self.stage[..n])
                                .await
                                .map_err(EpdError::Spi)?;
                        }
                        remaining -= n;
                    }
                }
                ExecAction::CsSelect(sel) => {
                    let cs = Self::validate_cs_select(sel, self.spi2.is_present())?;
                    self.flush_stage().await?;
                    self.active_cs = cs;
                    self.seq_cursor = next_pos;
                }
                ExecAction::ReadScratch => {
                    // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] (DriveSeqPinRef), not a
                    // command byte; fail closed until pin-selectable MISO sampling is wired.
                    return Err(FlexEpdError::UnsupportedEscape(
                        wire::DriveSeqEscape::ReadScratch as u8,
                    ));
                }
                ExecAction::WriteScratch {
                    command,
                    offset,
                    length,
                } => {
                    let off = usize::from(offset);
                    let len = usize::from(length);
                    self.seq_cursor = next_pos;
                    self.flush_stage().await?;
                    self.send_command(command).await?;
                    if len > 0 {
                        let mut tmp = [0u8; DRIVE_SEQ_SCRATCH_LEN];
                        tmp[..len].copy_from_slice(&self.scratch[off..off + len]);
                        self.send_data(&tmp[..len]).await?;
                    }
                }
            }
        }
    }

    fn reset_active_frame_state(&mut self) {
        self.stage_len = 0;
        self.active_cs = 0;
        self.scratch = [0u8; DRIVE_SEQ_SCRATCH_LEN];
        self.active_mode_in_stage = false;
        self.active_explicit_mode = false;
        self.active_is_partial = false;
        self.skip_old_plane = false;
        self.selected_mode = None;
        self.plane_remaining = 0;
    }

    async fn run_sleep_sequence(&mut self) {
        self.active_cs = 0;
        self.scratch = [0u8; DRIVE_SEQ_SCRATCH_LEN];
        self.active_mode_in_stage = false;
        let Some(panel) = self.find_panel() else {
            let _ = self.send_command(0x10).await;
            let _ = self.send_data(&[0x01]).await;
            let _ = self.rst.set_high();
            return;
        };
        self.busy_usable = panel.busy_usable;
        self.busy_idle_high = panel.busy_idle_high;
        self.busy_timeout_ms = panel.busy_timeout_ms;
        self.busy_fixed_delay_ms = panel.busy_fixed_delay_ms;
        self.active_mode_offset = panel.sleep_offset;
        self.active_mode_len = panel.sleep_len;
        self.seq_cursor = 0;
        let _ = self.step_until_image_or_end().await;
        let _ = self.rst.set_high();
    }
}

impl<SPI, DC, RST, BUSY, PWR, SPI2, P> DisplaySink
    for FlexDisplaySink<'_, SPI, DC, RST, BUSY, PWR, SPI2>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: PanelPowerGate,
    SPI2: SecondarySpi<SPI::Error>,
{
    type Error = FlexEpdError<SPI::Error, P>;

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.stage_len = 0;
        self.active_cs = 0;
        self.scratch = [0u8; DRIVE_SEQ_SCRATCH_LEN];
        self.active_mode_in_stage = false;
        let selected_mode = self.selected_mode.take();
        if let Some(panel) = self.find_panel() {
            self.busy_usable = panel.busy_usable;
            self.busy_idle_high = panel.busy_idle_high;
            self.busy_timeout_ms = panel.busy_timeout_ms;
            self.busy_fixed_delay_ms = panel.busy_fixed_delay_ms;
        } else {
            self.busy_usable = true;
            self.busy_idle_high = false;
            self.busy_timeout_ms = 30_000;
            self.busy_fixed_delay_ms = 0;
        }

        let mode_span = match selected_mode {
            Some(idx) => self
                .find_mode_span_by_index(idx)
                .ok_or(FlexEpdError::MissingMode)?,
            None => self
                .find_mode_span(
                    display.color_scheme,
                    if partial_rect.is_some() {
                        ModeTarget::Partial
                    } else {
                        ModeTarget::Full
                    },
                )
                .ok_or(FlexEpdError::MissingMode)?,
        };
        let resolved_rect = partial_rect.unwrap_or(PartialRect {
            x: 0,
            y: 0,
            w: display.width,
            h: display.height,
        });
        let prepared = self.prepare_and_validate_mode(mode_span, display, resolved_rect)?;
        let summary = prepared.summary;
        if let Some((seq_start, seq_len)) = prepared.staged_seq {
            self.active_mode_in_stage = true;
            self.active_mode_stage_start = seq_start;
            self.active_mode_len = seq_len;
            self.active_mode_offset = 0;
        } else {
            self.active_mode_in_stage = false;
            self.active_mode_offset = mode_span.offset;
            self.active_mode_len = mode_span.len;
        }
        self.active_lut_slots = mode_span.lut_slots;
        self.active_vsn1 = mode_span.vsn1;
        self.active_passes = mode_span.passes;
        self.current_pass = 0;
        self.active_explicit_mode = selected_mode.is_some();
        self.active_is_partial = partial_rect.is_some();
        self.seq_cursor = 0;
        self.active_display = display;
        self.active_rect = resolved_rect;
        self.plane_bytes = plane_bytes_for_mode(summary, display, partial_rect, mode_span)
            .ok_or(FlexEpdError::InvalidSequence)?;
        self.plane_remaining = self.plane_bytes;

        // Mark On before awaiting power_on() so cancellation during activation
        // is still cleaned up by abort() (`T13`).
        self.power_state = PanelPowerState::On;
        self.power_gate.power_on().await;
        let setup_res = async {
            self.dc.set_low().map_err(EpdError::Pin)?;
            self.rst.set_low().map_err(EpdError::Pin)?;
            Timer::after(Duration::from_millis(10)).await;
            self.rst.set_high().map_err(EpdError::Pin)?;
            Timer::after(Duration::from_millis(10)).await;
            self.wait_busy_idle().await?;

            let found_image = self.step_until_image_or_end().await?;
            if !found_image {
                return Err(FlexEpdError::InvalidSequence);
            }
            if self.skip_old_plane {
                let found_new = self.step_until_image_or_end().await?;
                if !found_new {
                    return Err(FlexEpdError::InvalidSequence);
                }
            }
            Ok(())
        }
        .await;
        if setup_res.is_err() {
            self.reset_active_frame_state();
            self.keep_awake = false;
            self.power_off_idle().await;
        }
        setup_res
    }

    async fn write_chunk(&mut self, _offset: usize, mut packed: &[u8]) -> Result<(), Self::Error> {
        while !packed.is_empty() {
            if self.plane_remaining == 0 {
                self.flush_stage().await?;
                let next_image = self.step_until_image_or_end().await?;
                if !next_image {
                    if self.current_pass + 1 < self.active_passes {
                        self.current_pass += 1;
                        self.seq_cursor = 0;
                        // Per opendisplay_structs.h: every sequence starts with CS 0 and zeroed scratch.
                        self.active_cs = 0;
                        self.scratch = [0u8; DRIVE_SEQ_SCRATCH_LEN];
                        if !self.step_until_image_or_end().await? {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                    } else {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                }
                self.plane_remaining = self.plane_bytes;
            }
            let take = packed.len().min(self.plane_remaining);
            self.write_staged_bytes(&packed[..take]).await?;
            self.plane_remaining -= take;
            packed = &packed[take..];
        }
        Ok(())
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        struct EpdRefreshGuard<'a>(Option<&'a crate::power::BoardTelemetry>);
        impl Drop for EpdRefreshGuard<'_> {
            fn drop(&mut self) {
                if let Some(tel) = self.0 {
                    tel.set_epd_refresh_active(false);
                }
            }
        }
        if let Some(tel) = self.telemetry {
            tel.set_epd_refresh_active(true);
        }
        let _refresh_guard = EpdRefreshGuard(self.telemetry);

        let res = async {
            self.flush_stage().await?;
            if self.plane_remaining != 0
                || self.current_pass.saturating_add(1) != self.active_passes
            {
                return Err(FlexEpdError::InvalidSequence);
            }
            if mode == RefreshMode::Fast && !self.active_explicit_mode && !self.active_is_partial {
                self.try_switch_to_fast_tail();
            }
            if self.step_until_image_or_end().await? {
                return Err(FlexEpdError::InvalidSequence);
            }
            if !self.keep_awake {
                self.run_sleep_sequence().await;
                self.power_off_idle().await;
            }
            Ok(())
        }
        .await;
        self.reset_active_frame_state();
        if res.is_err() {
            self.keep_awake = false;
            match self.power_state {
                PanelPowerState::Off => {}
                PanelPowerState::On => {
                    self.run_sleep_sequence().await;
                    self.power_off_idle().await;
                }
                PanelPowerState::ShuttingDown => {
                    self.power_off_idle().await;
                }
            }
        }
        res
    }

    async fn abort(&mut self) {
        self.reset_active_frame_state();
        self.keep_awake = false;
        // Cancellation-safe idempotent cleanup (`T13`): never issue sleep SPI
        // or reset toggles after pins are parked or power_off_idle() finished.
        match self.power_state {
            PanelPowerState::Off => {}
            PanelPowerState::On => {
                self.run_sleep_sequence().await;
                self.power_off_idle().await;
            }
            PanelPowerState::ShuttingDown => {
                self.power_off_idle().await;
            }
        }
    }

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.selected_mode = mode;
    }

    fn set_skip_old_plane(&mut self, skip: bool) {
        self.skip_old_plane = skip;
    }

    async fn preheat(&mut self) {
        self.power_state = PanelPowerState::On;
        self.power_gate.power_on().await;
    }

    fn set_keep_awake(&mut self, keep_awake: bool) {
        self.keep_awake = keep_awake;
    }

    fn set_temperature_c(&mut self, temp_c: i8) {
        self.temperature_c = temp_c;
    }

    fn validate_config_commit(&mut self, blob: &[u8]) -> bool {
        let Some(profile) = crate::DisplayProfile::from_blob(blob) else {
            return false;
        };
        let display = profile.display;
        let Some(mode_span) = Self::find_mode_span_in(blob, display.color_scheme, ModeTarget::Full)
        else {
            return false;
        };
        let full_rect = PartialRect {
            x: 0,
            y: 0,
            w: display.width,
            h: display.height,
        };
        let has_spi2 = self.spi2.is_present();
        let summary = if mode_span.compressed {
            let Ok((seq_start, seq_len)) = Self::decompress_mode_into_buf(
                self.inflater.as_deref_mut(),
                blob,
                mode_span,
                self.stage,
            ) else {
                return false;
            };
            let (lut_scratch, seq_area) = self.stage.split_at_mut(seq_start);
            match Self::validate_sequence_bytes(
                self.inflater.as_deref_mut(),
                blob,
                has_spi2,
                lut_scratch,
                &seq_area[..seq_len],
                mode_span,
                display,
                full_rect,
            ) {
                Ok(s) => s,
                Err(_) => return false,
            }
        } else {
            let Some(seq) = blob.get(mode_span.offset..mode_span.offset + mode_span.len) else {
                return false;
            };
            match Self::validate_sequence_bytes(
                self.inflater.as_deref_mut(),
                blob,
                has_spi2,
                self.stage,
                seq,
                mode_span,
                display,
                full_rect,
            ) {
                Ok(s) => s,
                Err(_) => return false,
            }
        };
        plane_bytes_for_mode(summary, display, None, mode_span).is_some()
    }

    fn validate_begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        let mode_span = match self.selected_mode {
            Some(idx) => self
                .find_mode_span_by_index(idx)
                .ok_or(FlexEpdError::MissingMode)?,
            None => self
                .find_mode_span(
                    display.color_scheme,
                    if partial_rect.is_some() {
                        ModeTarget::Partial
                    } else {
                        ModeTarget::Full
                    },
                )
                .ok_or(FlexEpdError::MissingMode)?,
        };
        let resolved_rect = partial_rect.unwrap_or(PartialRect {
            x: 0,
            y: 0,
            w: display.width,
            h: display.height,
        });
        let summary = self
            .prepare_and_validate_mode(mode_span, display, resolved_rect)?
            .summary;
        plane_bytes_for_mode(summary, display, partial_rect, mode_span)
            .ok_or(FlexEpdError::InvalidSequence)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
