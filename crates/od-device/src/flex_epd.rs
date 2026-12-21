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
use od_proto::generated::tlv_schema::{DisplayConfigRef, DisplayLut, DisplayMode, DisplayPanel};
use od_proto::generated::wire_constants as wire;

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
const MODE_FLAG_COMPRESSED_SEQ: u16 = 0x8000;
/// Maximum decompressed length of a compressed `DisplayMode` sequence (`seq_len & 0x8000`).
/// Decompressed in place into the tail of the caller-owned `stage` buffer with 0 B extra RAM.
pub const MODE_SEQUENCE_OUTPUT_MAX: usize = 1024;
/// Minimum DMA staging bytes left at the front of `stage` when its tail holds a decompressed mode.
const MIN_DMA_STAGE_WITH_COMPRESSED_SEQ: usize = 512;
const COLOR_SCHEME_INHERIT: u8 = 0xFF;
const LUT_SLOT_NONE: u8 = 0xFF;
const LUT_SLOT_ID_MASK: u8 = 0x0F;
const LUT_SLOT_FLAG_COMPRESSED: u8 = 0x80;
const PANEL_FLAG_BUSY_USABLE: u8 = 0x01;

const WINDOW_KIND_LITERAL: u8 = 0;
const WINDOW_KIND_GEOMETRY: u8 = 1;
const WINDOW_GEOM_SEL_MASK: u8 = 0x07;
const WINDOW_GEOM_DIV8: u8 = 0x08;
const WINDOW_GEOM_MIRROR: u8 = 0x10;
const WINDOW_GEOM_HI_BYTE: u8 = 0x20;
const WINDOW_GEOM_RESERVED_MASK: u8 = 0xC0;

const FILL_BPP_MASK: u8 = 0x03;
const FILL_RESERVED_MASK: u8 = 0x7C;
const FILL_FLAG_WINDOW: u8 = 0x80;

/// Logical pin IDs for `DriveSeqEscape::SetPin` (`0x00, 0x06, pin_id, state`).
const SET_PIN_ID_RST: u8 = 0x10;
const SET_PIN_ID_DC: u8 = 0x11;
const SET_PIN_STATE_LOW: u8 = 0;
const SET_PIN_STATE_HIGH: u8 = 1;
const SET_PIN_STATE_MAX: u8 = 2;

/// Drive sequence scratchpad capacity (`ReadScratch` / `WriteScratch`, matches `od-proto`).
const DRIVE_SEQ_SCRATCH_LEN: usize = 16;
/// Maximum command+arg pairs in `Subst` / `Window` escapes.
const DRIVE_SEQ_MAX_PAIRS: usize = 32;
/// `Subst` kind byte for literal byte value (`DriveSeqEscape::Subst`, `opendisplay_structs.h`).
const SUBST_KIND_LITERAL: u8 = 0;
/// `Subst` kind byte for signed integer panel temperature (°C) (`DriveSeqEscape::Subst`).
const SUBST_KIND_TEMPERATURE: u8 = 1;
/// `Subst` kind byte for active-pass LUT header byte (`val` = byte index, `0xFF` = VCOM slot byte 5).
const SUBST_KIND_LUT: u8 = 0xFF;
const SUBST_LUT_VCOM_OFFSET: usize = 5;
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

/// Compute per-`Image`-escape plane byte count without silent truncation.
const fn compute_plane_bytes(
    frame_bytes: usize,
    image_count: usize,
    is_differential_2plane: bool,
) -> Option<usize> {
    if frame_bytes == 0 || image_count == 0 {
        return None;
    }
    if is_differential_2plane {
        Some(frame_bytes)
    } else if frame_bytes.is_multiple_of(image_count) {
        Some(frame_bytes / image_count)
    } else {
        None
    }
}

struct ScanStep {
    next_pos: usize,
    is_image: bool,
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

#[derive(Clone, Copy)]
struct SequenceSummary {
    image_count: usize,
    has_window: bool,
}

impl SequenceSummary {
    // Config acceptance, transfer preflight and execution must agree on how
    // many bytes can be streamed into each image escape.
    fn plane_bytes(
        self,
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
        let differential = display.color_scheme == wire::ColorScheme::Mono as u8
            && self.image_count == 2
            && (partial_rect.is_some() || self.has_window || mode.is_fast_ext);
        compute_plane_bytes(region.frame_len()?, self.image_count, differential)
    }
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
        FlexDisplaySink {
            spi: self.spi,
            spi2: SecondSpi(spi2),
            active_cs: self.active_cs,
            dc: self.dc,
            rst: self.rst,
            busy: self.busy,
            power_gate: self.power_gate,
            stage: self.stage,
            stage_len: self.stage_len,
            config_blob: self.config_blob,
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
        let compressed = (mode.seq_len() & MODE_FLAG_COMPRESSED_SEQ) != 0;
        let seq_len = usize::from(mode.seq_len() & !MODE_FLAG_COMPRESSED_SEQ);
        let seq = mode.tail().get(..seq_len)?;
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
        let mut pos = 0usize;
        let mut after_image = None;
        while let Some(step) = Self::step_image_escape_scan(seq, pos).ok()? {
            if step.is_image {
                after_image = Some(step.next_pos);
            }
            pos = step.next_pos;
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
        config_blob: &[u8],
        lut_off: usize,
        lut_len: usize,
        out: &mut [u8],
    ) -> Result<usize, FlexEpdError<SPI::Error, P>> {
        let compressed = config_blob
            .get(lut_off..lut_off + lut_len)
            .ok_or(FlexEpdError::InvalidSequence)?;
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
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
        Self::decompress_mode_into_buf(self.config_blob, span, self.stage)
    }

    #[inline(never)]
    fn decompress_mode_into_buf(
        config_blob: &[u8],
        span: ModeSpan,
        stage: &mut [u8],
    ) -> Result<(usize, usize), FlexEpdError<SPI::Error, P>> {
        let seq_start =
            compressed_stage_partition(stage.len()).ok_or(FlexEpdError::InvalidSequence)?;
        let compressed = config_blob
            .get(span.offset..span.offset + span.len)
            .ok_or(FlexEpdError::InvalidSequence)?;
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
        let out_len = inflater
            .inflate_raw(compressed, &mut stage[seq_start..])
            .map_err(|_| FlexEpdError::InvalidSequence)?;
        Ok((seq_start, out_len))
    }

    fn step_image_escape_scan(
        seq: &[u8],
        pos: usize,
    ) -> Result<Option<ScanStep>, FlexEpdError<SPI::Error, P>> {
        if pos >= seq.len() {
            return Ok(None);
        }
        let step_len = usize::from(seq[pos]);
        if step_len != 0 {
            let next = pos
                .checked_add(1 + step_len)
                .ok_or(FlexEpdError::InvalidSequence)?;
            if next > seq.len() {
                return Err(FlexEpdError::InvalidSequence);
            }
            return Ok(Some(ScanStep {
                next_pos: next,
                is_image: false,
            }));
        }
        let esc = *seq.get(pos + 1).ok_or(FlexEpdError::InvalidSequence)?;
        let Ok(escape) = wire::DriveSeqEscape::try_from(u32::from(esc)) else {
            return Err(FlexEpdError::UnsupportedEscape(esc));
        };
        let (consumed, is_image) = match escape {
            wire::DriveSeqEscape::End => return Ok(None),
            wire::DriveSeqEscape::Busy | wire::DriveSeqEscape::Lut => (2, false),
            wire::DriveSeqEscape::Image => (2, true),
            wire::DriveSeqEscape::Subst => {
                let cnt = usize::from(*seq.get(pos + 2).ok_or(FlexEpdError::InvalidSequence)?);
                if cnt == 0 || cnt > DRIVE_SEQ_MAX_PAIRS {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (3 + cnt * 2, false)
            }
            wire::DriveSeqEscape::Delay => (4, false),
            wire::DriveSeqEscape::SetPin => {
                let state = *seq.get(pos + 3).ok_or(FlexEpdError::InvalidSequence)?;
                if state > SET_PIN_STATE_MAX {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (4, false)
            }
            wire::DriveSeqEscape::ImageSlice => (4, true),
            wire::DriveSeqEscape::CsSelect => {
                let sel = *seq.get(pos + 2).ok_or(FlexEpdError::InvalidSequence)?;
                if sel > 1 {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (3, false)
            }
            wire::DriveSeqEscape::ReadScratch => {
                let pin_ref = *seq.get(pos + 2).ok_or(FlexEpdError::InvalidSequence)?;
                wire::DriveSeqPinRef::try_from(u32::from(pin_ref))
                    .map_err(|_| FlexEpdError::InvalidSequence)?;
                let len = usize::from(*seq.get(pos + 3).ok_or(FlexEpdError::InvalidSequence)?);
                if len == 0 || len > DRIVE_SEQ_SCRATCH_LEN {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (4, false)
            }
            wire::DriveSeqEscape::WriteScratch => {
                let off = usize::from(*seq.get(pos + 3).ok_or(FlexEpdError::InvalidSequence)?);
                let len = usize::from(*seq.get(pos + 4).ok_or(FlexEpdError::InvalidSequence)?);
                if off.saturating_add(len) > DRIVE_SEQ_SCRATCH_LEN {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (5, false)
            }
            wire::DriveSeqEscape::LutSlice => (6, false),
            wire::DriveSeqEscape::Window => {
                let cnt = usize::from(*seq.get(pos + 2).ok_or(FlexEpdError::InvalidSequence)?);
                if cnt == 0 || cnt > DRIVE_SEQ_MAX_PAIRS {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (3 + cnt * 2, false)
            }
            wire::DriveSeqEscape::Fill => (5, false),
        };
        let next = pos
            .checked_add(consumed)
            .ok_or(FlexEpdError::InvalidSequence)?;
        if next > seq.len() {
            return Err(FlexEpdError::InvalidSequence);
        }
        Ok(Some(ScanStep {
            next_pos: next,
            is_image,
        }))
    }

    fn eval_window_pair(
        kind: u8,
        value: u8,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<u8, FlexEpdError<SPI::Error, P>> {
        if kind == WINDOW_KIND_LITERAL {
            return Ok(value);
        }
        if kind != WINDOW_KIND_GEOMETRY {
            return Err(FlexEpdError::InvalidSequence);
        }
        if (value & WINDOW_GEOM_RESERVED_MASK) != 0 {
            return Err(FlexEpdError::InvalidSequence);
        }
        let sel = value & WINDOW_GEOM_SEL_MASK;
        let div8 = (value & WINDOW_GEOM_DIV8) != 0;
        let mirror = (value & WINDOW_GEOM_MIRROR) != 0;
        let hi_byte = (value & WINDOW_GEOM_HI_BYTE) != 0;
        if mirror && sel >= 6 {
            return Err(FlexEpdError::InvalidSequence);
        }
        let mut coord: u16 = match sel {
            0 => rect.x,
            1 => rect.x.saturating_add(rect.w).saturating_sub(1),
            2 => rect.y,
            3 => rect.y.saturating_add(rect.h).saturating_sub(1),
            4 => display.width.saturating_sub(1),
            5 => display.height.saturating_sub(1),
            6 => rect.w,
            7 => rect.h,
            _ => unreachable!(),
        };
        if mirror {
            coord = if matches!(sel, 0 | 1 | 4) {
                display.width.saturating_sub(1).saturating_sub(coord)
            } else {
                display.height.saturating_sub(1).saturating_sub(coord)
            };
        }
        if div8 {
            coord >>= 3;
        }
        Ok(if hi_byte {
            (coord >> 8) as u8
        } else {
            (coord & 0xFF) as u8
        })
    }

    fn eval_fill_bytes(
        flags: u8,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<usize, FlexEpdError<SPI::Error, P>> {
        if (flags & FILL_RESERVED_MASK) != 0 {
            return Err(FlexEpdError::InvalidSequence);
        }
        let bpp: usize = match flags & FILL_BPP_MASK {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => return Err(FlexEpdError::InvalidSequence),
        };
        let (w, h) = if (flags & FILL_FLAG_WINDOW) != 0 {
            (usize::from(rect.w), usize::from(rect.h))
        } else {
            (usize::from(display.width), usize::from(display.height))
        };
        let row_bits = w.checked_mul(bpp).ok_or(FlexEpdError::InvalidSequence)?;
        let row_bytes = row_bits.div_ceil(8);
        row_bytes
            .checked_mul(h)
            .ok_or(FlexEpdError::InvalidSequence)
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

    fn validate_sequence_bytes(
        config_blob: &[u8],
        has_secondary_spi: bool,
        lut_scratch: &mut [u8],
        seq: &[u8],
        span: ModeSpan,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<SequenceSummary, FlexEpdError<SPI::Error, P>> {
        let mut pos = 0usize;
        let mut image_count = 0usize;
        let mut has_window = false;
        let mut expected_slice: Option<(u8, u8)> = None;
        while let Some(step) = Self::step_image_escape_scan(seq, pos)? {
            if seq[pos] == 0 {
                let esc = seq[pos + 1];
                let escape = wire::DriveSeqEscape::try_from(u32::from(esc))
                    .map_err(|_| FlexEpdError::UnsupportedEscape(esc))?;
                match escape {
                    wire::DriveSeqEscape::Image => {
                        if expected_slice.is_some() {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                    }
                    wire::DriveSeqEscape::ImageSlice => {
                        let part = seq[pos + 2];
                        let of = seq[pos + 3];
                        if of == 0 || part >= of {
                            return Err(FlexEpdError::InvalidSequence);
                        }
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
                    }
                    wire::DriveSeqEscape::SetPin => {
                        let pin_id = seq[pos + 2];
                        let state = seq[pos + 3];
                        if !matches!(pin_id, SET_PIN_ID_RST | SET_PIN_ID_DC)
                            || !matches!(state, SET_PIN_STATE_LOW | SET_PIN_STATE_HIGH)
                        {
                            return Err(FlexEpdError::UnsupportedEscape(
                                wire::DriveSeqEscape::SetPin as u8,
                            ));
                        }
                    }
                    wire::DriveSeqEscape::Lut => {
                        for &slot in &span.lut_slots[..usize::from(span.passes)] {
                            let (off, len, compressed) = Self::find_lut_span_in(config_blob, slot)?;
                            if compressed {
                                let _ = Self::decompress_lut_into_buf(
                                    config_blob,
                                    off,
                                    len,
                                    lut_scratch,
                                )?;
                            }
                        }
                    }
                    wire::DriveSeqEscape::LutSlice => {
                        let off = usize::from(u16::from_le_bytes([seq[pos + 2], seq[pos + 3]]));
                        let len = usize::from(u16::from_le_bytes([seq[pos + 4], seq[pos + 5]]));
                        let end = off.checked_add(len).ok_or(FlexEpdError::InvalidSequence)?;
                        for &slot in &span.lut_slots[..usize::from(span.passes)] {
                            let (lut_off, lut_len, compressed) =
                                Self::find_lut_span_in(config_blob, slot)?;
                            let raw_len = if compressed {
                                Self::decompress_lut_into_buf(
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
                    wire::DriveSeqEscape::Window => {
                        let count = usize::from(seq[pos + 2]);
                        if count == 0 || count > 32 {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        for idx in 0..count {
                            let kind = seq[pos + 3 + idx * 2];
                            let val = seq[pos + 4 + idx * 2];
                            let _ = Self::eval_window_pair(kind, val, display, rect)?;
                        }
                        has_window = true;
                    }
                    wire::DriveSeqEscape::Fill => {
                        let flags = seq[pos + 4];
                        let _ = Self::eval_fill_bytes(flags, display, rect)?;
                    }
                    wire::DriveSeqEscape::Subst => {
                        let count = usize::from(seq[pos + 2]);
                        if count == 0 || count > DRIVE_SEQ_MAX_PAIRS {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        for idx in 0..count {
                            let kind = seq[pos + 3 + idx * 2];
                            let val = seq[pos + 4 + idx * 2];
                            match kind {
                                SUBST_KIND_LITERAL | SUBST_KIND_TEMPERATURE => {}
                                SUBST_KIND_LUT => {
                                    let lut_idx = if val == 0xFF {
                                        SUBST_LUT_VCOM_OFFSET
                                    } else {
                                        usize::from(val)
                                    };
                                    for &slot in &span.lut_slots[..usize::from(span.passes)] {
                                        let (lut_off, lut_len, compressed) =
                                            Self::find_lut_span_in(config_blob, slot)?;
                                        let raw_len = if compressed {
                                            Self::decompress_lut_into_buf(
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
                                _ => return Err(FlexEpdError::InvalidSequence),
                            }
                        }
                    }
                    wire::DriveSeqEscape::CsSelect => {
                        let _ = Self::validate_cs_select(seq[pos + 2], has_secondary_spi)?;
                    }
                    wire::DriveSeqEscape::ReadScratch => {
                        // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] and requires pin-selectable
                        // MISO sampling, which FlexDisplaySink does not yet wire. Fail closed upfront.
                        return Err(FlexEpdError::UnsupportedEscape(
                            wire::DriveSeqEscape::ReadScratch as u8,
                        ));
                    }
                    wire::DriveSeqEscape::End
                    | wire::DriveSeqEscape::Busy
                    | wire::DriveSeqEscape::Delay
                    | wire::DriveSeqEscape::WriteScratch => {}
                }
            }
            if step.is_image {
                image_count += 1;
            }
            pos = step.next_pos;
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
        loop {
            let seq_len = self.active_mode_len;
            if self.seq_cursor >= seq_len {
                return Ok(false);
            }
            let seq = self.active_sequence();
            let step_len = usize::from(seq[self.seq_cursor]);
            if step_len != 0 {
                let start = self.seq_cursor + 1;
                let end = start + step_len;
                if end > seq_len {
                    return Err(FlexEpdError::InvalidSequence);
                }
                let cmd = seq[start];
                let data_start = start + 1;
                self.seq_cursor = end;
                self.send_command(cmd).await?;
                if data_start < end {
                    let mut tmp = [0u8; 128];
                    let mut pos = data_start;
                    while pos < end {
                        let n = (end - pos).min(tmp.len());
                        tmp[..n].copy_from_slice(&self.active_sequence()[pos..pos + n]);
                        self.send_data(&tmp[..n]).await?;
                        pos += n;
                    }
                }
                continue;
            }

            let esc = *seq
                .get(self.seq_cursor + 1)
                .ok_or(FlexEpdError::InvalidSequence)?;
            let Ok(escape) = wire::DriveSeqEscape::try_from(u32::from(esc)) else {
                return Err(FlexEpdError::UnsupportedEscape(esc));
            };
            match escape {
                wire::DriveSeqEscape::End => {
                    self.seq_cursor = seq_len;
                    return Ok(false);
                }
                wire::DriveSeqEscape::Busy => {
                    self.seq_cursor += 2;
                    self.wait_busy_idle().await?;
                }
                wire::DriveSeqEscape::Subst => {
                    let count = usize::from(
                        *seq.get(self.seq_cursor + 2)
                            .ok_or(FlexEpdError::InvalidSequence)?,
                    );
                    let needed = 3 + count * 2;
                    if self.seq_cursor + needed > seq_len
                        || count == 0
                        || count > DRIVE_SEQ_MAX_PAIRS
                    {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    let mut buf = [0u8; DRIVE_SEQ_MAX_PAIRS];
                    let mut pairs = [(0u8, 0u8); DRIVE_SEQ_MAX_PAIRS];
                    let mut needs_lut = false;
                    for idx in 0..count {
                        let kind = seq[self.seq_cursor + 3 + idx * 2];
                        let val = seq[self.seq_cursor + 4 + idx * 2];
                        pairs[idx] = (kind, val);
                        if kind == SUBST_KIND_LUT {
                            needs_lut = true;
                        }
                    }
                    self.seq_cursor += needed;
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
                    for idx in 0..count {
                        let (kind, val) = pairs[idx];
                        buf[idx] = match kind {
                            SUBST_KIND_LITERAL => val,
                            SUBST_KIND_TEMPERATURE => self.temperature_c as u8,
                            SUBST_KIND_LUT => {
                                let lut_idx = if val == 0xFF {
                                    SUBST_LUT_VCOM_OFFSET
                                } else {
                                    usize::from(val)
                                };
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
                            _ => return Err(FlexEpdError::InvalidSequence),
                        };
                    }
                    self.send_command(buf[0]).await?;
                    if count > 1 {
                        self.send_data(&buf[1..count]).await?;
                    }
                }
                wire::DriveSeqEscape::Image => {
                    self.seq_cursor += 2;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    return Ok(true);
                }
                wire::DriveSeqEscape::ImageSlice => {
                    self.seq_cursor += 4;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    return Ok(true);
                }
                wire::DriveSeqEscape::Delay => {
                    let lo = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let hi = *seq
                        .get(self.seq_cursor + 3)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    self.seq_cursor += 4;
                    let ms = u16::from_le_bytes([lo, hi]);
                    Timer::after(Duration::from_millis(u64::from(ms))).await;
                }
                wire::DriveSeqEscape::SetPin => {
                    let pin_id = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let state = *seq
                        .get(self.seq_cursor + 3)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    if state > SET_PIN_STATE_MAX {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.seq_cursor += 4;
                    self.flush_stage().await?;
                    match pin_id {
                        SET_PIN_ID_RST => match state {
                            SET_PIN_STATE_LOW => self.rst.set_low().map_err(EpdError::Pin)?,
                            SET_PIN_STATE_HIGH => self.rst.set_high().map_err(EpdError::Pin)?,
                            _ => {
                                return Err(FlexEpdError::UnsupportedEscape(
                                    wire::DriveSeqEscape::SetPin as u8,
                                ));
                            }
                        },
                        SET_PIN_ID_DC => match state {
                            SET_PIN_STATE_LOW => self.dc.set_low().map_err(EpdError::Pin)?,
                            SET_PIN_STATE_HIGH => self.dc.set_high().map_err(EpdError::Pin)?,
                            _ => {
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
                wire::DriveSeqEscape::Lut => {
                    self.seq_cursor += 2;
                    let (lut_off, lut_len, compressed) =
                        self.find_lut_span(self.active_lut_slot())?;
                    let vsn1 = self.active_vsn1_byte();
                    if compressed {
                        self.flush_stage().await?;
                        let cap = self.dma_stage_cap();
                        let raw_len = Self::decompress_lut_into_buf(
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
                wire::DriveSeqEscape::LutSlice => {
                    let off_lo = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let off_hi = *seq
                        .get(self.seq_cursor + 3)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let len_lo = *seq
                        .get(self.seq_cursor + 4)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let len_hi = *seq
                        .get(self.seq_cursor + 5)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    self.seq_cursor += 6;
                    let off = usize::from(u16::from_le_bytes([off_lo, off_hi]));
                    let slice_len = usize::from(u16::from_le_bytes([len_lo, len_hi]));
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
                wire::DriveSeqEscape::Window => {
                    let count = usize::from(
                        *seq.get(self.seq_cursor + 2)
                            .ok_or(FlexEpdError::InvalidSequence)?,
                    );
                    let needed = 3 + count * 2;
                    if self.seq_cursor + needed > seq_len || count == 0 || count > 32 {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    let mut buf = [0u8; 32];
                    for idx in 0..count {
                        let kind = seq[self.seq_cursor + 3 + idx * 2];
                        let val = seq[self.seq_cursor + 4 + idx * 2];
                        buf[idx] = Self::eval_window_pair(
                            kind,
                            val,
                            self.active_display,
                            self.active_rect,
                        )?;
                    }
                    self.seq_cursor += needed;
                    self.send_command(buf[0]).await?;
                    if count > 1 {
                        self.send_data(&buf[1..count]).await?;
                    }
                }
                wire::DriveSeqEscape::Fill => {
                    let cmd = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let fill_byte = *seq
                        .get(self.seq_cursor + 3)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let flags = *seq
                        .get(self.seq_cursor + 4)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let mut remaining =
                        Self::eval_fill_bytes(flags, self.active_display, self.active_rect)?;
                    self.seq_cursor += 5;
                    self.flush_stage().await?;
                    self.send_command(cmd).await?;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    let chunk = self.dma_stage_cap().min(512);
                    if chunk == 0 {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.stage[..chunk].fill(fill_byte);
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
                wire::DriveSeqEscape::CsSelect => {
                    let sel = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let cs = Self::validate_cs_select(sel, self.spi2.is_present())?;
                    self.flush_stage().await?;
                    self.active_cs = cs;
                    self.seq_cursor += 3;
                }
                wire::DriveSeqEscape::ReadScratch => {
                    // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] (DriveSeqPinRef), not a
                    // command byte; fail closed until pin-selectable MISO sampling is wired.
                    return Err(FlexEpdError::UnsupportedEscape(
                        wire::DriveSeqEscape::ReadScratch as u8,
                    ));
                }
                wire::DriveSeqEscape::WriteScratch => {
                    let cmd = *seq
                        .get(self.seq_cursor + 2)
                        .ok_or(FlexEpdError::InvalidSequence)?;
                    let off = usize::from(
                        *seq.get(self.seq_cursor + 3)
                            .ok_or(FlexEpdError::InvalidSequence)?,
                    );
                    let len = usize::from(
                        *seq.get(self.seq_cursor + 4)
                            .ok_or(FlexEpdError::InvalidSequence)?,
                    );
                    if off.saturating_add(len) > DRIVE_SEQ_SCRATCH_LEN {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.seq_cursor += 5;
                    self.flush_stage().await?;
                    self.send_command(cmd).await?;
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
        self.plane_bytes = summary
            .plane_bytes(display, partial_rect, mode_span)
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
            let Ok((seq_start, seq_len)) =
                Self::decompress_mode_into_buf(blob, mode_span, self.stage)
            else {
                return false;
            };
            let (lut_scratch, seq_area) = self.stage.split_at_mut(seq_start);
            match Self::validate_sequence_bytes(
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
                blob, has_spi2, self.stage, seq, mode_span, display, full_rect,
            ) {
                Ok(s) => s,
                Err(_) => return false,
            }
        };
        summary.plane_bytes(display, None, mode_span).is_some()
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
        summary
            .plane_bytes(display, partial_rect, mode_span)
            .ok_or(FlexEpdError::InvalidSequence)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    use embedded_hal::digital::ErrorType as DigitalErrorType;
    use embedded_hal_async::spi::{ErrorType as SpiErrorType, Operation};
    use od_proto::config::encode_config;

    use super::*;

    extern crate std;
    use std::vec::Vec;

    fn noop_waker() -> Waker {
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|data| RawWaker::new(data, &VTABLE), |_| {}, |_| {}, |_| {});
        unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
    }

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = core::pin::pin!(fut);
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        loop {
            match Pin::as_mut(&mut fut).poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => core::hint::spin_loop(),
            }
        }
    }

    #[derive(Default)]
    struct MockSpi {
        writes: Vec<Vec<u8>>,
    }

    impl SpiErrorType for MockSpi {
        type Error = core::convert::Infallible;
    }

    impl SpiDevice for MockSpi {
        async fn transaction(
            &mut self,
            operations: &mut [Operation<'_, u8>],
        ) -> Result<(), Self::Error> {
            for op in operations {
                if let Operation::Write(bytes) = op {
                    self.writes.push(bytes.to_vec());
                }
            }
            Ok(())
        }
    }

    struct MockPin;

    impl DigitalErrorType for MockPin {
        type Error = core::convert::Infallible;
    }

    impl OutputPin for MockPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl InputPin for MockPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(false)
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    impl Wait for MockPin {
        async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn build_ep426_flex_blob() -> Vec<u8> {
        let mut pkts = Vec::new();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts.push(pkt.number);
            pkts.push(pkt.id);
            pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(pkt.body);
        }
        let mut out = [0u8; 1024];
        let len = encode_config(&pkts, &mut out).unwrap();
        out[..len].to_vec()
    }

    #[test]
    fn t13_power_shutdown_and_preheat_cancellation_safe() {
        struct Gate {
            on: bool,
            pause_on: bool,
            pause_off: bool,
            off_calls: usize,
        }
        impl PanelPowerGate for Gate {
            fn switches_power_rail(&self) -> bool {
                true
            }
            async fn power_on(&mut self) {
                self.on = true;
                if self.pause_on {
                    self.pause_on = false;
                    core::future::pending::<()>().await;
                }
            }
            async fn power_off(&mut self) {
                self.off_calls += 1;
                if self.pause_off {
                    self.pause_off = false;
                    core::future::pending::<()>().await;
                }
                self.on = false;
            }
        }

        for pause_off in [false, true] {
            let mut stage = [0u8; 64];
            let mut sink = FlexDisplaySink::with_power_gate(
                MockSpi::default(),
                MockPin,
                MockPin,
                MockPin,
                Gate {
                    on: false,
                    pause_on: false,
                    pause_off,
                    off_calls: 0,
                },
                &mut stage,
                &[],
            );
            block_on_ready(sink.preheat());
            assert!(sink.power_gate.on);
            {
                let mut shutdown = core::pin::pin!(sink.power_off_idle());
                let w = noop_waker();
                assert_eq!(
                    shutdown
                        .as_mut()
                        .poll(&mut Context::from_waker(&w))
                        .is_pending(),
                    pause_off
                );
            }
            block_on_ready(sink.abort());
            assert!(
                !sink.power_gate.on,
                "rail still on after abort, pause_off={pause_off}"
            );
            assert!(sink.spi.writes.is_empty());
            if !pause_off {
                assert_eq!(sink.power_gate.off_calls, 1);
            }
        }

        // Cancellation during gate activation must still allow abort() to cut power.
        let mut stage = [0u8; 64];
        let mut sink = FlexDisplaySink::with_power_gate(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            Gate {
                on: false,
                pause_on: true,
                pause_off: false,
                off_calls: 0,
            },
            &mut stage,
            &[],
        );
        {
            let mut preheat = core::pin::pin!(sink.preheat());
            let w = noop_waker();
            assert!(preheat
                .as_mut()
                .poll(&mut Context::from_waker(&w))
                .is_pending());
        }
        assert!(sink.power_gate.on);
        block_on_ready(sink.abort());
        assert!(!sink.power_gate.on, "rail still on after cancelled preheat");
        assert_eq!(sink.power_gate.off_calls, 1);
    }

    #[test]
    fn always_powered_panel_releases_reset_while_idle() {
        struct ResetPin(bool);

        impl DigitalErrorType for ResetPin {
            type Error = core::convert::Infallible;
        }

        impl OutputPin for ResetPin {
            fn set_low(&mut self) -> Result<(), Self::Error> {
                self.0 = false;
                Ok(())
            }

            fn set_high(&mut self) -> Result<(), Self::Error> {
                self.0 = true;
                Ok(())
            }
        }

        let mut stage = [];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            ResetPin(false),
            MockPin,
            &mut stage,
            &[],
        );

        block_on_ready(sink.power_off_idle());

        assert!(sink.rst.0, "an always-powered panel must leave reset high");
    }

    #[test]
    fn flex_sink_executes_ep426_full_and_gray4_dual_plane_across_chunk_boundary() {
        let blob = build_ep426_flex_blob();
        let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];

        // 1. Test gray4 (96,000 B = 48,000 B Plane 0 + 48,000 B Plane 1) with a straddling chunk.
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &blob,
        );
        let gray4_disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Gray4 as u8,
            supports_partial: true,
        };
        block_on_ready(sink.begin_frame(gray4_disp, None)).unwrap();

        // Write 47,900 B (Plane 0), then a 200 B chunk straddling the 48,000 B boundary, then 47,900 B.
        let p0 = std::vec![0xAAu8; 47_900];
        let straddle = {
            let mut v = std::vec![0xAAu8; 100];
            v.extend_from_slice(&[0x55u8; 100]);
            v
        };
        let p1 = std::vec![0x55u8; 47_900];
        block_on_ready(sink.write_chunk(0, &p0)).unwrap();
        block_on_ready(sink.write_chunk(47_900, &straddle)).unwrap();
        block_on_ready(sink.write_chunk(48_100, &p1)).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

        let writes = &sink.spi.writes;
        // Verify 105-byte LUT (0x32) was sent.
        let lut_pos = writes
            .iter()
            .position(|w| w == &[0x32])
            .expect("0x32 LUT cmd");
        assert_eq!(writes[lut_pos + 1].len(), 105);

        // Verify 0x26 -> 48,000 B of 0xAA -> 0x24 -> 48,000 B of 0x55 -> 0x22 -> 0x20 -> 0x10 sleep.
        let cmd26 = writes
            .iter()
            .rposition(|w| w == &[0x26])
            .expect("0x26 plane 0");
        let cmd24 = writes
            .iter()
            .rposition(|w| w == &[0x24])
            .expect("0x24 plane 1");
        let cmd22 = writes
            .iter()
            .rposition(|w| w == &[0x22])
            .expect("0x22 update ctrl");
        assert!(cmd26 < cmd24 && cmd24 < cmd22);
        let plane0_bytes: usize = writes[cmd26 + 1..cmd24].iter().map(|w| w.len()).sum();
        let plane1_bytes: usize = writes[cmd24 + 1..cmd22].iter().map(|w| w.len()).sum();
        assert_eq!(plane0_bytes, 48_000);
        assert_eq!(plane1_bytes, 48_000);
        assert!(writes[cmd26 + 1..cmd24]
            .iter()
            .all(|w| w.iter().all(|&b| b == 0xAA)));
        assert!(writes[cmd24 + 1..cmd22]
            .iter()
            .all(|w| w.iter().all(|&b| b == 0x55)));
        assert_eq!(writes[cmd22 + 1], std::vec![0xC7]);
        assert!(writes[cmd22 + 2..].contains(&std::vec![0x20]));
        assert!(writes[cmd22 + 2..].contains(&std::vec![0x10]));
    }

    #[test]
    fn flex_sink_handles_full_x4_config_with_fixed_tlvs_and_partial_mode() {
        use od_proto::generated::tlv_schema::{
            BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
        };
        let mut pkts = Vec::new();
        let mut push_fixed = |id: u8, body: &[u8]| {
            pkts.push(0);
            pkts.push(id);
            pkts.extend_from_slice(body);
        };
        let sys = SystemConfig::zeroed();
        push_fixed(SystemConfig::<()>::ID, sys.as_bytes());
        let mfg = ManufacturerData::zeroed();
        push_fixed(ManufacturerData::<()>::ID, mfg.as_bytes());
        let pwr = PowerOption::zeroed();
        push_fixed(PowerOption::<()>::ID, pwr.as_bytes());
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Gray4 as u8);
        push_fixed(DisplayConfig::<()>::ID, disp.as_bytes());
        let bin = BinaryInputs::zeroed();
        push_fixed(BinaryInputs::<()>::ID, bin.as_bytes());

        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts.push(pkt.number);
            pkts.push(pkt.id);
            pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(pkt.body);
        }
        let mut out = [0u8; 1280];
        let len = encode_config(&pkts, &mut out).unwrap();
        let blob = &out[..len];

        let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            blob,
        );
        let gray4_disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Gray4 as u8,
            supports_partial: true,
        };
        block_on_ready(sink.begin_frame(gray4_disp, None)).unwrap();
    }

    #[test]
    fn flex_sink_1bpp_partial_uses_full_plane_bytes_per_image_escape() {
        let mut pkts = Vec::new();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts.push(pkt.number);
            pkts.push(pkt.id);
            pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(pkt.body);
        }
        let mut out = [0u8; 1024];
        let len = encode_config(&pkts, &mut out).unwrap();
        let blob = &out[..len];

        let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            blob,
        );
        let mono_disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let rect = PartialRect {
            x: 0,
            y: 0,
            w: 16,
            h: 8,
        };
        block_on_ready(sink.begin_frame(mono_disp, Some(rect))).unwrap();
        let old_plane = [0xAAu8; 16];
        let new_plane = [0x55u8; 16];
        block_on_ready(sink.write_chunk(0, &old_plane)).unwrap();
        block_on_ready(sink.write_chunk(16, &new_plane)).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Partial)).unwrap();

        let writes = &sink.spi.writes;
        let cmd26 = writes
            .iter()
            .rposition(|w| w == &[0x26])
            .expect("0x26 old plane");
        let cmd24 = writes
            .iter()
            .rposition(|w| w == &[0x24])
            .expect("0x24 new plane");
        let cmd22 = writes
            .iter()
            .rposition(|w| w == &[0x22])
            .expect("0x22 update ctrl");
        assert!(cmd26 < cmd24 && cmd24 < cmd22);
        assert_eq!(writes[cmd26 + 1], std::vec![0xAAu8; 16]);
        assert_eq!(writes[cmd24 + 1], std::vec![0x55u8; 16]);

        // Verify whole-panel Fill(0x26, 0xFF, 0x00) and Fill(0x24, 0xFF, 0x00) each wrote 48,000 B.
        let fill26 = writes
            .iter()
            .position(|w| w == &[0x26])
            .expect("first 0x26 fill");
        let fill24 = writes
            .iter()
            .position(|w| w == &[0x24])
            .expect("first 0x24 fill");
        assert!(fill26 < fill24 && fill24 < cmd26);
        let fill26_bytes: usize = writes[fill26 + 1..fill24].iter().map(|w| w.len()).sum();
        assert_eq!(fill26_bytes, 48_000);

        // Verify Window(0x44/0x4E/0x45/0x4F) bytes for rect=(0,0,16,8) on 800x480 mirrored X:
        // x0_mirrored = 799 (0x031F), x1_mirrored = 784 (0x0310), y0 = 0, y1 = 7.
        let win44 = writes[..cmd26]
            .iter()
            .rposition(|w| w == &[0x44])
            .expect("0x44 window");
        assert_eq!(writes[win44 + 1], std::vec![0x1F, 0x03, 0x10, 0x03]);
        let win4e = writes[..cmd26]
            .iter()
            .rposition(|w| w == &[0x4E])
            .expect("0x4E window");
        assert_eq!(writes[win4e + 1], std::vec![0x1F, 0x03]);
        let win45 = writes[..cmd26]
            .iter()
            .rposition(|w| w == &[0x45])
            .expect("0x45 window");
        assert_eq!(writes[win45 + 1], std::vec![0x00, 0x00, 0x07, 0x00]);
        let win4f = writes[..cmd26]
            .iter()
            .rposition(|w| w == &[0x4F])
            .expect("0x4F window");
        assert_eq!(writes[win4f + 1], std::vec![0x00, 0x00]);
    }

    #[test]
    fn flex_sink_executes_ep42b_lut_slice_div8_window_and_ep579_inherit_cascade() {
        // 1) EP42B_400x300 partial: exercises Window div8 (0x08/0x09) + LutSlice (0x0B).
        let mut pkts = Vec::new();
        for pkt in crate::generated::drive_presets::EP42B_400X300.packets {
            pkts.push(pkt.number);
            pkts.push(pkt.id);
            pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(pkt.body);
        }
        let mut out = [0u8; 2048];
        let len = encode_config(&pkts, &mut out).unwrap();
        let blob = &out[..len];

        let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            blob,
        );
        let ep42b_disp = DisplayConfiguration {
            width: 400,
            height: 300,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let rect = PartialRect {
            x: 0,
            y: 0,
            w: 400,
            h: 8,
        };
        block_on_ready(sink.begin_frame(ep42b_disp, Some(rect))).unwrap();
        // 400x8 1bpp = 400 B per plane (old + new = 800 B total).
        block_on_ready(sink.write_chunk(0, &[0x11u8; 400])).unwrap();
        block_on_ready(sink.write_chunk(400, &[0x22u8; 400])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Partial)).unwrap();

        let writes = &sink.spi.writes;
        let win44 = writes
            .iter()
            .rposition(|w| w == &[0x44])
            .expect("EP42B 0x44 div8 window");
        // x0/8 = 0, x1/8 = 399/8 = 49 (0x31).
        assert_eq!(writes[win44 + 1], std::vec![0x00, 0x31]);

        // 2) EP579_792x272 full: exercises color_scheme == 0xFF inheritance + 2-slice cascade (frame/2).
        let mut pkts2 = Vec::new();
        for pkt in crate::generated::drive_presets::EP579_792X272.packets {
            pkts2.push(pkt.number);
            pkts2.push(pkt.id);
            pkts2.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts2.extend_from_slice(pkt.body);
        }
        let len2 = encode_config(&pkts2, &mut out).unwrap();
        let blob2 = &out[..len2];

        let mut sink2 = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            blob2,
        );
        let ep579_disp = DisplayConfiguration {
            width: 792,
            height: 272,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let total = ep579_disp.frame_len().unwrap(); // 792*272/8 = 26,928 B
        block_on_ready(sink2.begin_frame(ep579_disp, None)).unwrap();
        block_on_ready(sink2.write_chunk(0, &std::vec![0x33u8; total / 2])).unwrap();
        block_on_ready(sink2.write_chunk(total / 2, &std::vec![0x44u8; total / 2])).unwrap();
        block_on_ready(sink2.refresh(RefreshMode::Full)).unwrap();

        // Requesting partial on a panel without a partial mode must return MissingMode
        // rather than silently falling back to the full-frame sequence.
        let rect2 = PartialRect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        };
        assert!(matches!(
            sink2.validate_begin_frame(ep579_disp, Some(rect2)),
            Err(FlexEpdError::MissingMode)
        ));
    }

    #[test]
    fn refresh_mode_fast_switches_to_fast_tail_and_validate_uses_passed_rect() {
        // 1) EP75_800x480_GEN2 defines mode 0 ("full") and mode 1 ("fast", which sends 0xE5 0x5A).
        let mut pkts = Vec::new();
        for pkt in crate::generated::drive_presets::EP75_800X480_GEN2.packets {
            pkts.push(pkt.number);
            pkts.push(pkt.id);
            pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(pkt.body);
        }
        let mut out = [0u8; 4096];
        let len = encode_config(&pkts, &mut out).unwrap();
        let blob = &out[..len];

        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let frame_bytes = disp.frame_len().unwrap();

        // validate_begin_frame before any begin_frame must validate Window/Fill
        // against the passed display + rect (not zeroed self.active_display).
        let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            blob,
        );
        let partial_rect = PartialRect {
            x: 0,
            y: 0,
            w: 80,
            h: 40,
        };
        assert!(sink.validate_begin_frame(disp, Some(partial_rect)).is_ok());

        // Full refresh must NOT send the fast-mode 0xE5 temp override command.
        block_on_ready(sink.begin_frame(disp, None)).unwrap();
        block_on_ready(sink.write_chunk(0, &std::vec![0xAAu8; frame_bytes])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();
        assert!(
            !sink.spi.writes.iter().any(|w| w == &[0xE5]),
            "Full refresh must not execute fast-mode tail"
        );

        // Fast refresh MUST switch to mode 1's post-Image tail (sends 0xE5 [0x5A]).
        sink.spi.writes.clear();
        block_on_ready(sink.begin_frame(disp, None)).unwrap();
        block_on_ready(sink.write_chunk(0, &std::vec![0x55u8; frame_bytes])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Fast)).unwrap();
        let e5_pos = sink
            .spi
            .writes
            .iter()
            .position(|w| w == &[0xE5])
            .expect("Fast refresh must switch to fast-mode tail (0xE5)");
        assert_eq!(sink.spi.writes[e5_pos + 1], std::vec![0x5A]);

        // Incompatible fast mode (same LUT slot 0xFF, but mutated pre-Image byte)
        // must NOT switch tails and must safely fall back to the full-mode tail.
        let mut bad_pkts = Vec::new();
        for pkt in crate::generated::drive_presets::EP75_800X480_GEN2.packets {
            bad_pkts.push(pkt.number);
            bad_pkts.push(pkt.id);
            bad_pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            let mut body = pkt.body.to_vec();
            if pkt.id == 0xAE && body[1] == 1 {
                // Mutate one pre-Image init byte in mode 1 ("fast") while keeping lut_slot == 0xFF.
                body[39] ^= 0xFF;
            }
            bad_pkts.extend_from_slice(&body);
        }
        let mut bad_out = [0u8; 4096];
        let bad_len = encode_config(&bad_pkts, &mut bad_out).unwrap();
        let mut bad_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &bad_out[..bad_len],
        );
        block_on_ready(bad_sink.begin_frame(disp, None)).unwrap();
        block_on_ready(bad_sink.write_chunk(0, &std::vec![0x55u8; frame_bytes])).unwrap();
        block_on_ready(bad_sink.refresh(RefreshMode::Fast)).unwrap();
        assert!(
            !bad_sink.spi.writes.iter().any(|w| w == &[0xE5]),
            "Incompatible fast-mode pre-Image layout must fall back to full tail"
        );
    }

    #[test]
    fn multi_pass_fast_tail_checks_all_pass_lut_slots() {
        use od_proto::config::encode_config;

        fn build_two_pass_config(fast_slots: [u8; 2]) -> ([u8; 512], usize) {
            let mut pkts = Vec::new();
            // Three 1-byte LUTs in slots 0, 1, 2 with distinct payload bytes 0xA1, 0xB2, 0xC3.
            for (slot, byte) in [(0u8, 0xA1u8), (1, 0xB2), (2, 0xC3)] {
                let crc = od_proto::config::crc16_ccitt_false(&[byte]).to_le_bytes();
                pkts.push(slot);
                pkts.push(DisplayLut::ID);
                pkts.extend_from_slice(&5u16.to_le_bytes());
                pkts.extend_from_slice(&[0x00, slot, crc[0], crc[1], byte]);
            }
            let lut_slice = wire::DriveSeqEscape::LutSlice as u8;
            // Shared 2-pass prefix: cmd 0x24 + Image, cmd 0x26 + Image.
            // Full tail: cmd 0x32 + LutSlice(off=0, len=1) + End.
            let full_seq: &[u8] = &[
                0x01, 0x24, 0x00, 0x03, 0x01, 0x26, 0x00, 0x03, 0x01, 0x32, 0x00, lut_slice, 0x00,
                0x00, 0x01, 0x00, 0x00, 0x00,
            ];
            // Fast tail: cmd 0xE5 + cmd 0x32 + LutSlice(off=0, len=1) + End.
            let fast_seq: &[u8] = &[
                0x01, 0x24, 0x00, 0x03, 0x01, 0x26, 0x00, 0x03, 0x01, 0xE5, 0x01, 0x32, 0x00,
                lut_slice, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ];
            let make_mode = |mode_idx: u8, name: &[u8], slots: [u8; 2], seq: &[u8]| -> Vec<u8> {
                let mut body = std::vec![0u8; 37];
                body[0] = 0; // instance 0
                body[1] = mode_idx;
                body[2..2 + name.len()].copy_from_slice(name);
                body[15] = 2; // passes = 2
                body[19..27].fill(0xFF);
                body[19] = slots[0];
                body[20] = slots[1];
                body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
                body.extend_from_slice(seq);
                body
            };
            for (idx, name, slots, seq) in [
                (0u8, &b"full"[..], [0u8, 1u8], full_seq),
                (1u8, &b"fast"[..], fast_slots, fast_seq),
            ] {
                let body = make_mode(idx, name, slots, seq);
                pkts.push(idx);
                pkts.push(0xAE);
                pkts.extend_from_slice(&(body.len() as u16).to_le_bytes());
                pkts.extend_from_slice(&body);
            }
            let mut out = [0u8; 512];
            let len = encode_config(&pkts, &mut out).unwrap();
            (out, len)
        }

        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut stage = [0u8; 64];

        // Case 1: full uses [0, 1], fast uses [1, 2]. After pass 1 -> pass 2, active_lut_slot()
        // is 1 == fast.lut_slots[0], so a naive fast.lut_slots[0] check would falsely match.
        // Full-table check must reject and fall back to "full" (no 0xE5).
        let (bad_cfg, bad_len) = build_two_pass_config([1, 2]);
        let mut bad_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &bad_cfg[..bad_len],
        );
        block_on_ready(bad_sink.begin_frame(disp, None)).unwrap();
        block_on_ready(bad_sink.write_chunk(0, &[0x11; 8])).unwrap();
        block_on_ready(bad_sink.write_chunk(8, &[0x22; 8])).unwrap();
        block_on_ready(bad_sink.refresh(RefreshMode::Fast)).unwrap();
        assert!(
            !bad_sink.spi.writes.iter().any(|w| w == &[0xE5]),
            "Mismatched multi-pass LUT table [0, 1] vs [1, 2] must not substitute fast tail"
        );
        assert!(bad_sink.spi.writes.iter().any(|w| w == &[0xB2]));

        // Case 2: identical multi-pass LUT table [0, 1] == [0, 1] (with slot 0 != slot 1)
        // must succeed and emit the fast tail (0xE5) plus pass-2 LUT byte 0xB2.
        let (ok_cfg, ok_len) = build_two_pass_config([0, 1]);
        let mut ok_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &ok_cfg[..ok_len],
        );
        block_on_ready(ok_sink.begin_frame(disp, None)).unwrap();
        block_on_ready(ok_sink.write_chunk(0, &[0x11; 8])).unwrap();
        block_on_ready(ok_sink.write_chunk(8, &[0x22; 8])).unwrap();
        block_on_ready(ok_sink.refresh(RefreshMode::Fast)).unwrap();
        assert!(
            ok_sink.spi.writes.iter().any(|w| w == &[0xE5]),
            "Identical multi-pass LUT table [0, 1] must substitute fast tail"
        );
        assert!(ok_sink.spi.writes.iter().any(|w| w == &[0xB2]));
    }

    #[test]
    fn dual_cs_resets_to_cs0_on_pass2_and_routes_secondary_spi_bytes() {
        // Two-pass mode ending on CS(1) (`0x00, 0x08, 0x01`): pass 2 must reset back to CS(0)
        // so its initial command goes to primary SPI, not spi2.
        let mut mode_body = Vec::new();
        mode_body.push(0); // instance_number
        mode_body.push(0); // mode_index
        let mut name = [0u8; 12];
        name[..4].copy_from_slice(b"full");
        mode_body.extend_from_slice(&name);
        mode_body.push(0); // color_scheme = Mono
        mode_body.push(2); // passes = 2
        mode_body.extend_from_slice(&[0u8; 3]); // flags/temp
        mode_body.extend_from_slice(&[0xFF; 8]); // lut_slots
        mode_body.extend_from_slice(&[0u8; 8]); // vsn1
        let seq: &[u8] = &[
            1, 0xA1, // primary cmd 0xA1
            1, 0x24, 0x00, 0x03, // Image on CS 0
            0x00, 0x08, 0x01, // CsSelect(1)
            1, 0xB2, // secondary cmd 0xB2 (stays on CS 1 at pass end)
            0x00, 0x00, // End
        ];
        mode_body.extend_from_slice(&(seq.len() as u16).to_le_bytes());
        mode_body.extend_from_slice(seq);

        let mut pkts = Vec::new();
        pkts.push(0);
        pkts.push(0xAE);
        pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(&mode_body);
        let mut cfg = [0u8; 256];
        let cfg_len = encode_config(&pkts, &mut cfg).unwrap();

        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut stage = [0u8; 64];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &cfg[..cfg_len],
        )
        .with_secondary_spi(MockSpi::default());

        block_on_ready(sink.begin_frame(disp, None)).unwrap();
        // Pass 1 (8 bytes) + Pass 2 (8 bytes)
        block_on_ready(sink.write_chunk(0, &[0x11; 8])).unwrap();
        block_on_ready(sink.write_chunk(8, &[0x22; 8])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

        // Both passes must have sent 0xA1 to primary SPI (proving CS reset to 0 on pass 2),
        // and both passes must have sent 0xB2 to secondary SPI2!
        let primary_a1 = sink.spi.writes.iter().filter(|w| *w == &[0xA1]).count();
        let secondary_a1 = sink.spi2.0.writes.iter().filter(|w| *w == &[0xA1]).count();
        let secondary_b2 = sink.spi2.0.writes.iter().filter(|w| *w == &[0xB2]).count();
        assert_eq!(primary_a1, 2);
        assert_eq!(secondary_a1, 0);
        assert_eq!(secondary_b2, 2);
    }

    #[test]
    fn subst_lut_vcom_and_vsn1_patch_and_lut_slot_filtering() {
        // LUT header: [0x10, 0x20, 0x30, 0x40 (patched by vsn1), 0x50, 0x66 (VCOM)].
        let lut_bytes = [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x66];
        let lut_crc = od_proto::config::crc16_ccitt_false(&lut_bytes);
        let make_lut = |inst: u8, slot_byte: u8| {
            let mut body = Vec::new();
            body.push(inst);
            body.push(slot_byte);
            body.extend_from_slice(&lut_crc.to_le_bytes());
            body.extend_from_slice(&lut_bytes);
            body
        };

        // Include an ignored LUT with reserved bits set (0x10 | 0x02) and non-zero instance (inst=1, slot=2),
        // plus the valid LUT (inst=0, slot=2).
        let bad_res_lut = make_lut(0, 0x12);
        let bad_inst_lut = make_lut(1, 0x02);
        let good_lut = make_lut(0, 0x02);

        let mut mode_body = Vec::new();
        mode_body.push(0); // instance
        mode_body.push(0); // mode_index
        let mut name = [0u8; 12];
        name[..4].copy_from_slice(b"full");
        mode_body.extend_from_slice(&name);
        mode_body.push(0); // Mono
        mode_body.push(1); // passes = 1
        mode_body.extend_from_slice(&[0u8; 3]);
        mode_body.extend_from_slice(&[2, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // lut_slots[0]=2
        mode_body.extend_from_slice(&[0x99, 0, 0, 0, 0, 0, 0, 0]); // vsn1[0] = 0x99
        let esc_subst = wire::DriveSeqEscape::Subst as u8;
        let esc_image = wire::DriveSeqEscape::Image as u8;
        let esc_end = wire::DriveSeqEscape::End as u8;
        let seq: &[u8] = &[
            0x00, esc_subst, 2, 0x00, 0x82, 0xFF,
            0xFF, // Subst: cmd 0x82 <- VCOM (LUT[5] = 0x66)
            0x00, esc_subst, 2, 0x00, 0x83, 0xFF,
            0x03, // Subst: cmd 0x83 <- LUT[3] patched with vsn1[0] = 0x99
            1, 0x24, 0x00, esc_image, // Image
            0x00, esc_end, // End
        ];
        mode_body.extend_from_slice(&(seq.len() as u16).to_le_bytes());
        mode_body.extend_from_slice(seq);

        let mut pkts = Vec::new();
        for (idx, (id, body)) in [
            (0xAEu8, mode_body),
            (0xAF, bad_res_lut),
            (0xAF, bad_inst_lut),
            (0xAF, good_lut),
        ]
        .into_iter()
        .enumerate()
        {
            pkts.push(idx as u8);
            pkts.push(id);
            pkts.extend_from_slice(&(body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(&body);
        }
        let mut cfg = [0u8; 512];
        let cfg_len = encode_config(&pkts, &mut cfg).unwrap();

        // Slot > 0x0F (e.g., 0xFE native load state or 0x12) must be rejected, not aliased.
        assert!(
            FlexDisplaySink::<MockSpi, MockPin, MockPin, MockPin>::find_lut_span_in(
                &cfg[..cfg_len],
                0xFE
            )
            .is_err()
        );
        assert!(
            FlexDisplaySink::<MockSpi, MockPin, MockPin, MockPin>::find_lut_span_in(
                &cfg[..cfg_len],
                0x12
            )
            .is_err()
        );

        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut stage = [0u8; 64];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &cfg[..cfg_len],
        );
        block_on_ready(sink.begin_frame(disp, None)).unwrap();
        block_on_ready(sink.write_chunk(0, &[0x55; 8])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

        // Verify cmd 0x82 received VCOM 0x66 and cmd 0x83 received vsn1-patched 0x99!
        let pos_82 = sink.spi.writes.iter().position(|w| w == &[0x82]).unwrap();
        assert_eq!(sink.spi.writes[pos_82 + 1], &[0x66]);
        let pos_83 = sink.spi.writes.iter().position(|w| w == &[0x83]).unwrap();
        assert_eq!(sink.spi.writes[pos_83 + 1], &[0x99]);

        // Also check Fill with empty stage returns InvalidSequence instead of panicking.
        let mut empty_stage = [];
        let mut fill_seq = Vec::new();
        fill_seq.extend_from_slice(&[
            0u8,
            wire::DriveSeqEscape::Fill as u8,
            0x24,
            0xFF,
            0x00,
            1,
            0x24,
            0x00,
            esc_image,
            0x00,
            esc_end,
        ]);
        let mut fmode = Vec::new();
        fmode.push(0);
        fmode.push(0);
        fmode.extend_from_slice(&name);
        fmode.push(0);
        fmode.push(1);
        fmode.extend_from_slice(&[0u8; 3]);
        fmode.extend_from_slice(&[0xFF; 8]);
        fmode.extend_from_slice(&[0u8; 8]);
        fmode.extend_from_slice(&(fill_seq.len() as u16).to_le_bytes());
        fmode.extend_from_slice(&fill_seq);
        let mut fpkts = std::vec![0u8, 0xAE];
        fpkts.extend_from_slice(&(fmode.len() as u16).to_le_bytes());
        fpkts.extend_from_slice(&fmode);
        let mut fcfg = [0u8; 256];
        let flen = encode_config(&fpkts, &mut fcfg).unwrap();
        let mut empty_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut empty_stage,
            &fcfg[..flen],
        );
        assert!(matches!(
            block_on_ready(empty_sink.begin_frame(disp, None)),
            Err(FlexEpdError::InvalidSequence)
        ));
    }

    #[test]
    fn compressed_mode_and_lut_execute_without_clobbering_stage_and_read_scratch_fails_closed() {
        fn raw_deflate_stored(data: &[u8]) -> Vec<u8> {
            let len = data.len() as u16;
            let nlen = !len;
            let mut out = Vec::with_capacity(5 + data.len());
            out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(data);
            out
        }

        // Compressed LUT (slot 1, LUT_SLOT_FLAG_COMPRESSED = 0x80):
        // bytes [0x11, 0x22, 0x33, 0x44 (vsn1 patch), 0x55, 0x77 (VCOM)]
        let raw_lut = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x77];
        let comp_lut = raw_deflate_stored(&raw_lut);
        let comp_lut_crc = od_proto::config::crc16_ccitt_false(&comp_lut);
        let mut lut_body = Vec::new();
        lut_body.push(0); // instance_number
        lut_body.push(LUT_SLOT_FLAG_COMPRESSED | 0x01);
        lut_body.extend_from_slice(&comp_lut_crc.to_le_bytes());
        lut_body.extend_from_slice(&comp_lut);

        let esc_subst = wire::DriveSeqEscape::Subst as u8;
        let esc_lut = wire::DriveSeqEscape::Lut as u8;
        let esc_lut_slice = wire::DriveSeqEscape::LutSlice as u8;
        let esc_image = wire::DriveSeqEscape::Image as u8;
        let esc_end = wire::DriveSeqEscape::End as u8;
        let raw_seq: &[u8] = &[
            0x00,
            esc_subst,
            2,
            0x00,
            0x82,
            0xFF,
            0xFF, // cmd 0x82 <- VCOM (0x77)
            1,
            0x32,
            0x00,
            esc_lut, // whole compressed LUT with vsn1[0]=0xAA at offset 3
            1,
            0x33,
            0x00,
            esc_lut_slice,
            2,
            0,
            3,
            0, // LUT[2..5] = [0x33, 0xAA, 0x55]
            1,
            0x24,
            0x00,
            esc_image, // Image (streams via front DMA stage)
            1,
            0x20, // Post-image refresh cmd (proves tail sequence wasn't clobbered)
            0x00,
            esc_end,
        ];
        let comp_seq = raw_deflate_stored(raw_seq);

        let mut mode_body = Vec::new();
        mode_body.push(0); // instance
        mode_body.push(0); // mode_index
        let mut name = [0u8; 12];
        name[..4].copy_from_slice(b"full");
        mode_body.extend_from_slice(&name);
        mode_body.push(0); // Mono
        mode_body.push(1); // passes = 1
        mode_body.extend_from_slice(&[0u8; 3]);
        mode_body.extend_from_slice(&[1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // slot 1
        mode_body.extend_from_slice(&[0xAA, 0, 0, 0, 0, 0, 0, 0]); // vsn1[0] = 0xAA
        let seq_len_wire = (comp_seq.len() as u16) | MODE_FLAG_COMPRESSED_SEQ;
        mode_body.extend_from_slice(&seq_len_wire.to_le_bytes());
        mode_body.extend_from_slice(&comp_seq);

        let mut pkts = Vec::new();
        pkts.push(0);
        pkts.push(0xAF);
        pkts.extend_from_slice(&(lut_body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(&lut_body);
        pkts.push(0);
        pkts.push(0xAE);
        pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(&mode_body);

        let mut cfg = [0u8; 256];
        let cfg_len = encode_config(&pkts, &mut cfg).unwrap();
        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut stage = [0u8; MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &cfg[..cfg_len],
        );

        block_on_ready(sink.begin_frame(disp, None)).unwrap();
        block_on_ready(sink.write_chunk(0, &[0xCC; 8])).unwrap();
        block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

        let pos_82 = sink.spi.writes.iter().position(|w| w == &[0x82]).unwrap();
        assert_eq!(sink.spi.writes[pos_82 + 1], &[0x77]);
        let pos_32 = sink.spi.writes.iter().position(|w| w == &[0x32]).unwrap();
        assert_eq!(
            sink.spi.writes[pos_32 + 1],
            &[0x11, 0x22, 0x33, 0xAA, 0x55, 0x77]
        );
        let pos_33 = sink.spi.writes.iter().position(|w| w == &[0x33]).unwrap();
        assert_eq!(sink.spi.writes[pos_33 + 1], &[0x33, 0xAA, 0x55]);
        assert!(sink.spi.writes.iter().any(|w| w == &[0x20]));

        // ReadScratch must fail closed upfront with UnsupportedEscape(9) without emitting SPI bytes.
        let rs_seq: &[u8] = &[
            0x00,
            wire::DriveSeqEscape::ReadScratch as u8,
            wire::DriveSeqPinRef::Dc as u8,
            2,
            1,
            0x24,
            0x00,
            esc_image,
            0x00,
            esc_end,
        ];
        let mut rs_mode = Vec::new();
        rs_mode.push(0);
        rs_mode.push(0);
        rs_mode.extend_from_slice(&name);
        rs_mode.push(0);
        rs_mode.push(1);
        rs_mode.extend_from_slice(&[0u8; 3]);
        rs_mode.extend_from_slice(&[0xFF; 8]);
        rs_mode.extend_from_slice(&[0u8; 8]);
        rs_mode.extend_from_slice(&(rs_seq.len() as u16).to_le_bytes());
        rs_mode.extend_from_slice(rs_seq);
        let mut rs_pkts = std::vec![0u8, 0xAE];
        rs_pkts.extend_from_slice(&(rs_mode.len() as u16).to_le_bytes());
        rs_pkts.extend_from_slice(&rs_mode);
        let mut rs_cfg = [0u8; 256];
        let rs_len = encode_config(&rs_pkts, &mut rs_cfg).unwrap();
        let mut rs_stage = [0u8; 64];
        let mut rs_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut rs_stage,
            &rs_cfg[..rs_len],
        );
        assert!(matches!(
            rs_sink.validate_begin_frame(disp, None),
            Err(FlexEpdError::UnsupportedEscape(9))
        ));
        assert!(rs_sink.spi.writes.is_empty());
    }

    #[test]
    fn refresh_rejects_truncated_multi_pass_and_truncated_multi_plane_transfers() {
        let esc_image = wire::DriveSeqEscape::Image as u8;
        let esc_image_slice = wire::DriveSeqEscape::ImageSlice as u8;
        let esc_cs = wire::DriveSeqEscape::CsSelect as u8;
        let esc_end = wire::DriveSeqEscape::End as u8;
        let mut name = [0u8; 12];
        name[..4].copy_from_slice(b"full");
        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };

        // Case 1: 2-pass mode truncated right at the end of pass 1 (plane_remaining == 0, current_pass == 0).
        let pass_seq: &[u8] = &[1, 0x24, 0x00, esc_image, 1, 0x20, 0x00, esc_end];
        let mut mode1 = Vec::new();
        mode1.push(0);
        mode1.push(0);
        mode1.extend_from_slice(&name);
        mode1.push(0); // Mono
        mode1.push(2); // passes = 2
        mode1.extend_from_slice(&[0u8; 3]);
        mode1.extend_from_slice(&[0xFF; 8]);
        mode1.extend_from_slice(&[0u8; 8]);
        mode1.extend_from_slice(&(pass_seq.len() as u16).to_le_bytes());
        mode1.extend_from_slice(pass_seq);
        let mut pkts1 = std::vec![0u8, 0xAE];
        pkts1.extend_from_slice(&(mode1.len() as u16).to_le_bytes());
        pkts1.extend_from_slice(&mode1);
        let mut cfg1 = [0u8; 256];
        let len1 = encode_config(&pkts1, &mut cfg1).unwrap();
        let mut stage1 = [0u8; 64];
        let mut sink1 = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage1,
            &cfg1[..len1],
        );
        block_on_ready(sink1.begin_frame(disp, None)).unwrap();
        // Write only pass 1 (8 bytes of 16 total), then call refresh().
        block_on_ready(sink1.write_chunk(0, &[0xAA; 8])).unwrap();
        assert!(matches!(
            block_on_ready(sink1.refresh(RefreshMode::Full)),
            Err(FlexEpdError::InvalidSequence)
        ));
        assert!(!sink1.spi.writes.iter().any(|w| w == &[0x20]));

        // Case 2: 2-slice dual-CS mode truncated right after slice 0 (plane_remaining == 0,
        // current_pass + 1 == active_passes, but ImageSlice(1/2) has not been streamed).
        let slice_seq: &[u8] = &[
            1,
            0x24,
            0x00,
            esc_image_slice,
            0,
            2,
            0x00,
            esc_cs,
            1,
            1,
            0x24,
            0x00,
            esc_image_slice,
            1,
            2,
            1,
            0x20, // post-slice-1 refresh cmd must NOT fire when slice 1 is missing
            0x00,
            esc_end,
        ];
        let mut mode2 = Vec::new();
        mode2.push(0);
        mode2.push(0);
        mode2.extend_from_slice(&name);
        mode2.push(0); // Mono
        mode2.push(1); // passes = 1
        mode2.extend_from_slice(&[0u8; 3]);
        mode2.extend_from_slice(&[0xFF; 8]);
        mode2.extend_from_slice(&[0u8; 8]);
        mode2.extend_from_slice(&(slice_seq.len() as u16).to_le_bytes());
        mode2.extend_from_slice(slice_seq);
        let mut pkts2 = std::vec![0u8, 0xAE];
        pkts2.extend_from_slice(&(mode2.len() as u16).to_le_bytes());
        pkts2.extend_from_slice(&mode2);
        let mut cfg2 = [0u8; 256];
        let len2 = encode_config(&pkts2, &mut cfg2).unwrap();
        let mut stage2 = [0u8; 64];
        let mut sink2 = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage2,
            &cfg2[..len2],
        )
        .with_secondary_spi(MockSpi::default());
        block_on_ready(sink2.begin_frame(disp, None)).unwrap();
        // Write only slice 0 (4 bytes of 8 total), then call refresh().
        block_on_ready(sink2.write_chunk(0, &[0xBB; 4])).unwrap();
        assert!(matches!(
            block_on_ready(sink2.refresh(RefreshMode::Full)),
            Err(FlexEpdError::InvalidSequence)
        ));
        assert!(!sink2.spi2.0.writes.iter().any(|w| w == &[0x20]));
    }

    #[test]
    fn validate_config_commit_enforces_mode_cs_lut_and_fallback() {
        use od_proto::config::FlexBuilder;
        use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

        fn build_cfg(mode_name: Option<&[u8]>, lut_slot: u8, seq: &[u8]) -> ([u8; 256], usize) {
            let mut pkts = Vec::new();
            let mut sys = SystemConfig::zeroed();
            sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
            let mut disp = DisplayConfig::zeroed();
            disp.set_pixel_width(8);
            disp.set_pixel_height(8);
            disp.set_color_scheme(wire::ColorScheme::Mono as u8);

            let mut tmp = [0u8; 256];
            let base_len = {
                let mut b = FlexBuilder::new(&mut tmp).unwrap();
                b.push(&sys).unwrap();
                b.push(&disp).unwrap();
                b.finish().unwrap().len()
            };
            // Copy raw TLV records (between 3-byte FlexEnvelope header and 2-byte CRC).
            pkts.extend_from_slice(&tmp[3..base_len - 2]);

            if let Some(name) = mode_name {
                let mut mode = Vec::new();
                mode.push(0); // instance_number
                mode.push(0); // flags
                let mut padded_name = [0u8; 12];
                let n = name.len().min(12);
                padded_name[..n].copy_from_slice(&name[..n]);
                mode.extend_from_slice(&padded_name);
                mode.push(wire::ColorScheme::Mono as u8);
                mode.push(1); // passes = 1
                mode.extend_from_slice(&[lut_slot, 0, 0]);
                mode.extend_from_slice(&[0xFF; 8]); // vsn1
                mode.extend_from_slice(&[0u8; 8]); // reserved
                mode.extend_from_slice(&(seq.len() as u16).to_le_bytes());
                mode.extend_from_slice(seq);
                pkts.extend_from_slice(&[0u8, 0xAE]);
                pkts.extend_from_slice(&(mode.len() as u16).to_le_bytes());
                pkts.extend_from_slice(&mode);
            }

            let mut out = [0u8; 256];
            let len = encode_config(&pkts, &mut out).unwrap();
            (out, len)
        }

        let mut stage = [0u8; 64];
        let mut single_cs = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &[],
        );

        let img_seq = [
            0x00,
            wire::DriveSeqEscape::Image as u8,
            0x00,
            wire::DriveSeqEscape::End as u8,
        ];
        // 1. Geometry-only config (no DisplayMode) is rejected.
        let (no_mode, no_mode_len) = build_cfg(None, 0, &[]);
        assert!(!single_cs.validate_config_commit(&no_mode[..no_mode_len]));
        assert!(single_cs.spi.writes.is_empty());

        // 2. Valid full-refresh mode passes without touching SPI.
        let (valid, valid_len) = build_cfg(Some(b"full"), 0, &img_seq);
        assert!(single_cs.validate_config_commit(&valid[..valid_len]));
        assert!(single_cs.spi.writes.is_empty());

        // 3. Valid fast full-refresh fallback passes when no non-fast mode exists.
        let (fast_fb, fast_fb_len) = build_cfg(Some(b"fast"), 0, &img_seq);
        assert!(single_cs.validate_config_commit(&fast_fb[..fast_fb_len]));
        assert!(single_cs.spi.writes.is_empty());

        // 4. CsSelect(1) fails on single-CS sink and passes on dual-CS sink.
        let cs1_seq = [
            0x00,
            wire::DriveSeqEscape::CsSelect as u8,
            1,
            0x00,
            wire::DriveSeqEscape::Image as u8,
            0x00,
            wire::DriveSeqEscape::End as u8,
        ];
        let (cs1, cs1_len) = build_cfg(Some(b"full"), 0, &cs1_seq);
        assert!(!single_cs.validate_config_commit(&cs1[..cs1_len]));
        assert!(single_cs.spi.writes.is_empty());

        let mut stage2 = [0u8; 64];
        let mut dual_cs = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage2,
            &[],
        )
        .with_secondary_spi(MockSpi::default());
        assert!(dual_cs.validate_config_commit(&cs1[..cs1_len]));
        assert!(dual_cs.spi.writes.is_empty() && dual_cs.spi2.0.writes.is_empty());

        // 5. Missing LUT referenced by DriveSeqEscape::Lut is rejected.
        let lut_seq = [
            0x00,
            wire::DriveSeqEscape::Lut as u8,
            0x00,
            wire::DriveSeqEscape::Image as u8,
            0x00,
            wire::DriveSeqEscape::End as u8,
        ];
        let (missing_lut, missing_lut_len) = build_cfg(Some(b"full"), 3, &lut_seq);
        assert!(!dual_cs.validate_config_commit(&missing_lut[..missing_lut_len]));

        // 6. Zero-image sequence is rejected.
        let zero_img = [0x00, wire::DriveSeqEscape::End as u8];
        let (no_img, no_img_len) = build_cfg(Some(b"full"), 0, &zero_img);
        assert!(!dual_cs.validate_config_commit(&no_img[..no_img_len]));
    }

    #[test]
    fn set_pin_image_slice_and_fast_tail_preflight_fail_closed() {
        use od_proto::config::FlexBuilder;
        use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

        fn encode_mode(name: &[u8], seq: &[u8]) -> Vec<u8> {
            let mut mode = Vec::new();
            mode.push(0); // instance_number
            mode.push(0); // flags
            let mut padded = [0u8; 12];
            let n = name.len().min(12);
            padded[..n].copy_from_slice(&name[..n]);
            mode.extend_from_slice(&padded);
            mode.push(wire::ColorScheme::Mono as u8);
            mode.push(1); // passes = 1
            mode.extend_from_slice(&[0u8; 3]); // lut_slots
            mode.extend_from_slice(&[0xFF; 8]); // vsn1
            mode.extend_from_slice(&[0u8; 8]); // reserved
            mode.extend_from_slice(&(seq.len() as u16).to_le_bytes());
            mode.extend_from_slice(seq);
            let mut rec = std::vec![0u8, 0xAE];
            rec.extend_from_slice(&(mode.len() as u16).to_le_bytes());
            rec.extend_from_slice(&mode);
            rec
        }

        fn build_cfg(modes: &[(&[u8], &[u8])]) -> ([u8; 512], usize) {
            let mut sys = SystemConfig::zeroed();
            sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
            let mut disp = DisplayConfig::zeroed();
            disp.set_pixel_width(8);
            disp.set_pixel_height(8);
            disp.set_color_scheme(wire::ColorScheme::Mono as u8);
            let mut tmp = [0u8; 256];
            let base_len = {
                let mut b = FlexBuilder::new(&mut tmp).unwrap();
                b.push(&sys).unwrap();
                b.push(&disp).unwrap();
                b.finish().unwrap().len()
            };
            let mut pkts = Vec::new();
            pkts.extend_from_slice(&tmp[3..base_len - 2]);
            for &(name, seq) in modes {
                pkts.extend_from_slice(&encode_mode(name, seq));
            }
            let mut out = [0u8; 512];
            let len = encode_config(&pkts, &mut out).unwrap();
            (out, len)
        }

        let esc_set_pin = wire::DriveSeqEscape::SetPin as u8;
        let esc_img = wire::DriveSeqEscape::Image as u8;
        let esc_slice = wire::DriveSeqEscape::ImageSlice as u8;
        let esc_cs = wire::DriveSeqEscape::CsSelect as u8;
        let esc_end = wire::DriveSeqEscape::End as u8;

        let mut stage = [0u8; 64];
        let mut sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &[],
        );

        // 1. SET_PIN: AUX1 high and DC release-to-input (level 2) rejected; RST/DC low/high accepted.
        let aux_seq = [0x00, esc_set_pin, 0x00, 0x01, 0x00, esc_img, 0x00, esc_end];
        let (cfg, len) = build_cfg(&[(b"full", &aux_seq)]);
        assert!(!sink.validate_config_commit(&cfg[..len]));
        let dc_rel_seq = [0x00, esc_set_pin, 0x11, 0x02, 0x00, esc_img, 0x00, esc_end];
        let (cfg, len) = build_cfg(&[(b"full", &dc_rel_seq)]);
        assert!(!sink.validate_config_commit(&cfg[..len]));
        let ok_pin_seq = [
            0x00,
            esc_set_pin,
            0x10,
            0x00,
            0x00,
            esc_set_pin,
            0x11,
            0x01,
            0x00,
            esc_img,
            0x00,
            esc_end,
        ];
        let (cfg, len) = build_cfg(&[(b"full", &ok_pin_seq)]);
        assert!(sink.validate_config_commit(&cfg[..len]));
        assert!(sink.spi.writes.is_empty());

        // 2. IMAGE_SLICE: out-of-order, duplicate, mismatched denom, incomplete rejected; 0/2 then 1/2 accepted.
        let bad_slices: &[&[u8]] = &[
            &[0, esc_slice, 1, 2, 0, esc_slice, 0, 2, 0, esc_end],
            &[0, esc_slice, 0, 2, 0, esc_slice, 0, 2, 0, esc_end],
            &[0, esc_slice, 0, 2, 0, esc_slice, 1, 3, 0, esc_end],
            &[0, esc_slice, 0, 2, 0, esc_end],
        ];
        for seq in bad_slices {
            let (cfg, len) = build_cfg(&[(b"full", seq)]);
            assert!(!sink.validate_config_commit(&cfg[..len]));
        }
        let good_slice = [0, esc_slice, 0, 2, 0, esc_slice, 1, 2, 0, esc_end];
        let (cfg, len) = build_cfg(&[(b"full", &good_slice)]);
        assert!(sink.validate_config_commit(&cfg[..len]));

        // Three ordered slices are structurally valid, but the 8-byte frame
        // cannot be divided into three equal parts.
        let thirds = [
            0, esc_slice, 0, 3, 0, esc_slice, 1, 3, 0, esc_slice, 2, 3, 0, esc_end,
        ];
        let (cfg, len) = build_cfg(&[(b"full", &thirds)]);
        let candidate = &cfg[..len];
        let display = crate::DisplayProfile::validate_for_commit(candidate, 48_000)
            .unwrap()
            .display;
        assert!(!sink.validate_config_commit(candidate));
        let mut scratch = [0u8; 64];
        let mut probe = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut scratch,
            candidate,
        );
        assert!(probe.validate_begin_frame(display, None).is_err());
        assert!(block_on_ready(probe.begin_frame(display, None)).is_err());
        assert!(probe.spi.writes.is_empty());

        // 3. try_switch_to_fast_tail retains validated full tail when fast tail contains CsSelect(1) on single-CS sink.
        let full_seq = [1, 0x10, 0, esc_img, 1, 0x20, 0, esc_end];
        let bad_fast_seq = [1, 0x10, 0, esc_img, 0, esc_cs, 1, 1, 0x22, 0, esc_end];
        let (cfg, len) = build_cfg(&[(b"full", &full_seq), (b"fast", &bad_fast_seq)]);
        let disp = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut stage2 = [0u8; 64];
        let mut sink2 = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage2,
            &cfg[..len],
        );
        block_on_ready(sink2.begin_frame(disp, None)).unwrap();
        block_on_ready(sink2.write_chunk(0, &[0x5A; 8])).unwrap();
        block_on_ready(sink2.refresh(RefreshMode::Fast)).unwrap();
        // Executed full tail (0x20), never fast tail (0x22).
        assert!(sink2.spi.writes.iter().any(|w| w == &[0x20]));
        assert!(!sink2.spi.writes.iter().any(|w| w == &[0x22]));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use embedded_hal::digital::ErrorType as DigitalErrorType;
    use embedded_hal_async::spi::{ErrorType as SpiErrorType, Operation};

    struct DummySpi;
    impl SpiErrorType for DummySpi {
        type Error = embedded_hal::spi::ErrorKind;
    }
    impl SpiDevice for DummySpi {
        async fn transaction(&mut self, _: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    struct DummyPin;
    impl DigitalErrorType for DummyPin {
        type Error = embedded_hal::digital::ErrorKind;
    }
    impl OutputPin for DummyPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }
    impl InputPin for DummyPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(false)
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }
    impl Wait for DummyPin {
        async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[kani::proof]
    fn flex_sequence_scanner_handles_arbitrary_bytecode_without_panic() {
        let seq: [u8; 8] = kani::any();
        let len: usize = kani::any();
        let pos: usize = kani::any();
        kani::assume(len <= seq.len());
        kani::assume(pos <= len);
        let res = FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::step_image_escape_scan(
            &seq[..len],
            pos,
        );
        if pos == len {
            assert!(matches!(res, Ok(None)));
        } else if let Ok(Some(step)) = res {
            // Inductive progress & bounds invariant: every step strictly advances within seq[..len].
            assert!(step.next_pos > pos && step.next_pos <= len);
        }
    }

    #[kani::proof]
    fn flex_window_pair_eval_never_overflows() {
        let kind: u8 = kani::any();
        let value: u8 = kani::any();
        let display = DisplayConfiguration {
            width: kani::any(),
            height: kani::any(),
            color_scheme: kani::any(),
            supports_partial: kani::any(),
        };
        let rect = PartialRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };
        let res = FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::eval_window_pair(
            kind, value, display, rect,
        );
        if kind > 1 {
            assert!(res.is_err());
        } else if kind == 0 {
            assert_eq!(res, Ok(value));
        } else {
            let reserved = (value & 0xC0) != 0;
            let invalid_mirror = (value & 0x10) != 0 && (value & 0x07) >= 6;
            if reserved || invalid_mirror {
                assert!(res.is_err());
            } else {
                assert!(res.is_ok());
            }
        }
        kani::cover!(kind == 1 && (value & 0xC0) != 0);
        kani::cover!(kind == 1 && (value & 0x10) != 0 && (value & 0x07) >= 6);
        kani::cover!(kind == 1 && value == 0x30 && display.width == 800 && rect.x == 0);
    }

    #[kani::proof]
    fn flex_fill_bytes_checks_flags_and_bounds() {
        let flags: u8 = kani::any();
        let display = DisplayConfiguration {
            width: kani::any(),
            height: kani::any(),
            color_scheme: 0,
            supports_partial: true,
        };
        let rect = PartialRect {
            x: 0,
            y: 0,
            w: kani::any(),
            h: kani::any(),
        };
        let res = FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::eval_fill_bytes(
            flags, display, rect,
        );
        let invalid = (flags & 0x7C) != 0 || (flags & 0x03) == 3;
        if invalid {
            assert!(res.is_err());
        } else {
            let bpp: usize = match flags & 0x03 {
                0 => 1,
                1 => 2,
                2 => 4,
                _ => unreachable!(),
            };
            let (w, h) = if (flags & 0x80) != 0 {
                (usize::from(rect.w), usize::from(rect.h))
            } else {
                (usize::from(display.width), usize::from(display.height))
            };
            let expected = w
                .checked_mul(bpp)
                .map(|bits| bits.div_ceil(8))
                .and_then(|row| row.checked_mul(h));
            match expected {
                Some(n) => assert_eq!(res, Ok(n)),
                None => assert!(res.is_err()),
            }
        }
        kani::cover!(invalid);
        kani::cover!(flags == 0x00 && display.width == 800 && display.height == 480);
        kani::cover!(flags == 0x80 && rect.w == 16 && rect.h == 8);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn prove_find_post_image_offset_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 6);
        let raw: [u8; 6] = kani::any();
        let seq = &raw[..len];
        let res =
            FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::find_post_image_offset(seq);
        if let Some(pos) = res {
            assert!(pos >= 2);
            assert!(pos <= len);
        }
        kani::cover!(res.is_some());
        kani::cover!(res.is_none());
    }

    #[kani::proof]
    fn prove_active_lut_slot_clamps_safely() {
        let mut stage = [0u8; 4];
        let mut sink =
            FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
        let slots: [u8; 8] = kani::any();
        let pass: u8 = kani::any();
        sink.active_lut_slots = slots;
        sink.current_pass = pass;
        let got = sink.active_lut_slot();
        if pass < 8 {
            assert_eq!(got, slots[usize::from(pass)]);
        } else {
            assert_eq!(got, slots[7]);
        }
        kani::cover!(pass == 0);
        kani::cover!(pass == 7);
        kani::cover!(pass >= 8);
    }

    #[kani::proof]
    fn prove_frame_len_monotonic_for_in_bounds_rect() {
        let width: u16 = kani::any();
        let height: u16 = kani::any();
        let color_scheme: u8 = kani::any();
        let x: u16 = kani::any();
        let y: u16 = kani::any();
        let w: u16 = kani::any();
        let h: u16 = kani::any();
        // Inductive width/height domain (0..=128) covers all byte-rounding residues
        // (mod 8) and keeps CBMC well under 1s.
        kani::assume(width <= 128 && height <= 128);
        kani::assume(w > 0 && h > 0);
        kani::assume(x.checked_add(w).is_some_and(|e| e <= width));
        kani::assume(y.checked_add(h).is_some_and(|e| e <= height));

        let full = DisplayConfiguration {
            width,
            height,
            color_scheme,
            supports_partial: true,
        };
        let sub = DisplayConfiguration {
            width: w,
            height: h,
            color_scheme,
            supports_partial: true,
        };
        if let Some(full_len) = full.frame_len() {
            let sub_len = sub.frame_len().expect("in-bounds rect must not overflow");
            assert!(sub_len > 0);
            assert!(sub_len <= full_len);
            kani::cover!(color_scheme == 0);
            kani::cover!(color_scheme == 8);
            kani::cover!(color_scheme == 10);
            kani::cover!(color_scheme == 100);
        } else {
            kani::cover!(true);
        }
    }

    /// Prove that when a compressed `DisplayMode` sequence occupies the top
    /// [`MODE_SEQUENCE_OUTPUT_MAX`] bytes of `stage`, `FlexDisplaySink::dma_stage_cap()`
    /// and `plan_staged_write` stay strictly disjoint from `[seq_start..stage.len())`.
    #[kani::proof]
    fn prove_compressed_stage_partition_never_aliases_mode_sequence() {
        const TOTAL_STAGE_LEN: usize = MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ;
        let mut stage = [0u8; TOTAL_STAGE_LEN];
        let mut sink =
            FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
        let seq_start = compressed_stage_partition(TOTAL_STAGE_LEN)
            .expect("minimum compressed stage length must partition");
        sink.active_mode_in_stage = true;
        sink.active_mode_stage_start = seq_start;
        let cap = sink.dma_stage_cap();
        assert_eq!(cap, seq_start);
        assert_eq!(cap, MIN_DMA_STAGE_WITH_COMPRESSED_SEQ);
        assert_eq!(seq_start + MODE_SEQUENCE_OUTPUT_MAX, TOTAL_STAGE_LEN);

        // One byte shorter must be rejected by compressed_stage_partition.
        assert_eq!(compressed_stage_partition(TOTAL_STAGE_LEN - 1), None);

        let stage_used: usize = kani::any();
        let incoming: usize = kani::any();
        kani::assume(stage_used <= cap);
        kani::assume(incoming <= 4096);

        let plan = plan_staged_write(stage_used, cap, DIRECT_WRITE_MIN_LEN, incoming);
        let post_flush_used = if plan.flush_staged_first {
            0
        } else {
            stage_used
        };
        if !plan.write_packed_direct {
            let new_end = post_flush_used + incoming;
            assert!(new_end <= seq_start);
        }
        kani::cover!(plan.flush_staged_first);
        kani::cover!(plan.write_packed_direct);
        kani::cover!(!plan.write_packed_direct && !plan.flush_staged_first);
    }

    /// Prove upfront `CsSelect` validation across single-CS and dual-CS sinks using
    /// independent wire literals (`0x08` = CsSelect, `0x00` = End), plus safe clamping
    /// of `active_vsn1_byte()` for arbitrary pass indices.
    #[kani::proof]
    fn prove_cs_select_validation_and_vsn1_clamping() {
        const WIRE_ESC_CS_SELECT: u8 = 0x08;
        const WIRE_ESC_END: u8 = 0x00;

        let has_secondary_spi: bool = kani::any();
        let sel: u8 = kani::any();
        let res = FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::validate_cs_select(
            sel,
            has_secondary_spi,
        );
        match (sel, has_secondary_spi) {
            (0, _) => assert_eq!(res, Ok(0)),
            (1, true) => assert_eq!(res, Ok(1)),
            (1, false) => assert_eq!(
                res,
                Err(FlexEpdError::UnsupportedEscape(WIRE_ESC_CS_SELECT))
            ),
            _ => assert_eq!(res, Err(FlexEpdError::InvalidSequence)),
        }

        let seq = [0x00, WIRE_ESC_CS_SELECT, sel, 0x00, WIRE_ESC_END];
        let scan =
            FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::step_image_escape_scan(
                &seq, 0,
            );
        if sel <= 1 {
            assert!(matches!(scan, Ok(Some(step)) if step.next_pos == 3 && !step.is_image));
        } else {
            assert!(matches!(scan, Err(FlexEpdError::InvalidSequence)));
        }

        let mut stage = [0u8; 4];
        let mut sink =
            FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
        let vsn1: [u8; 8] = kani::any();
        let pass: u8 = kani::any();
        sink.active_vsn1 = vsn1;
        sink.current_pass = pass;
        let got = sink.active_vsn1_byte();
        let expected_idx = if pass < 8 { usize::from(pass) } else { 7 };
        assert_eq!(got, vsn1[expected_idx]);
        kani::cover!(sel == 0);
        kani::cover!(sel == 1 && has_secondary_spi);
        kani::cover!(sel == 1 && !has_secondary_spi);
        kani::cover!(sel > 1);
    }
}
