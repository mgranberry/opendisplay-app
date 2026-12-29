//! Generic Flex-bytecode async EPD driver (`OD-93`).
//!
//! Executes `DisplayPanel` (`0xB1`), `DisplayMode` (`0xAE`), and `DisplayLut` (`0xAF`)
//! sequences directly out of the active Flex config buffer with ~64 bytes of
//! state overhead, zero heap allocation, and 4 KiB DMA write coalescing.

use embassy_time::{with_timeout, Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;
mod sequence;
mod types;
#[cfg(kani)]
use od_proto::drive_modes::sequence::{FlexSeqCursor, FlexSeqStep};
#[cfg(test)]
use od_proto::generated::tlv_schema::DisplayLut;
#[cfg(test)]
use sequence::LUT_SLOT_FLAG_COMPRESSED;
use sequence::{ExecAction, LUT_VSN1_PATCH_OFFSET};
#[cfg(kani)]
use types::compressed_stage_partition;
#[cfg(any(test, kani))]
use types::MIN_DMA_STAGE_WITH_COMPRESSED_SEQ;
use types::{
    plane_bytes_for_mode, validate_partial_rect, ModeSpan, ModeTarget, PanelInfo, PanelPowerState,
    PreparedMode,
};
pub use types::{
    AlwaysOnPowerGate, FlexEpdError, NoSecondarySpi, OptionalSecondSpi, PanelPowerGate, SecondSpi,
    SecondarySpi,
};

use od_proto::drive_modes::sequence::{
    FillSpec, SetPinState, SubstItem, DRIVE_SEQ_MAX_PAIRS, DRIVE_SEQ_SCRATCH_LEN,
};
pub use od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX;
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;

use crate::epd::{plan_staged_write, EpdError, BUSY_ASSERT_SETTLE_MS, DIRECT_WRITE_MIN_LEN};
use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

const MIN_BUSY_TIMEOUT_MS: u32 = 1_000;
/// Settle delay (ms) after enabling a switched panel power rail on cold boot before pre-driving signals
/// (matches `Firmware_Unified` `OD_PANEL_RAIL_SETTLE_MS`).
pub const PANEL_RAIL_SETTLE_MS: u64 = 800;
/// Settle delay (ms) after re-enabling a switched panel power rail for a refresh.
pub const PANEL_RAIL_WAKE_SETTLE_MS: u64 = 100;
/// Settle delay (ms) after pre-driving idle `CS`/`DC`/`RST` levels before the first `RST` toggle
/// (matches `Firmware_Unified` `OD_PANEL_PIN_SETTLE_MS`).
pub const PANEL_PIN_SETTLE_MS: u64 = 100;
const LUT_SLOT_NONE: u8 = 0xFF;
/// Default ambient temperature (°C) used by `Subst` when caller has not supplied one.
const DEFAULT_SUBST_TEMP_C: i8 = 25;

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
    busy_timeout_ms: u32,
    busy_fixed_delay_ms: u32,
    active_lut_slots: [u8; 8],
    active_vsn1: [u8; 8],
    active_passes: u8,
    current_pass: u8,
    pass_image_count: u16,
    planes_remaining_in_pass: u16,
    selected_mode: Option<u8>,
    active_explicit_mode: bool,
    active_is_partial: bool,
    skip_old_plane: bool,
    scratch: [u8; DRIVE_SEQ_SCRATCH_LEN],
    temperature_c: i8,
    keep_awake: bool,
    power_state: PanelPowerState,
    power_lease: od_proto::obligations::LeaseSlot<PanelPowerLease>,
    refresh_lease: od_proto::obligations::LeaseSlot<EpdRefreshGuard>,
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
            pass_image_count: 0,
            planes_remaining_in_pass: 0,
            selected_mode: None,
            active_explicit_mode: false,
            active_is_partial: false,
            skip_old_plane: false,
            scratch: [0u8; DRIVE_SEQ_SCRATCH_LEN],
            temperature_c: DEFAULT_SUBST_TEMP_C,
            keep_awake: false,
            power_state: PanelPowerState::Off,
            power_lease: od_proto::obligations::LeaseSlot::empty(),
            refresh_lease: od_proto::obligations::LeaseSlot::empty(),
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
            pass_image_count: self.pass_image_count,
            planes_remaining_in_pass: self.planes_remaining_in_pass,
            selected_mode: self.selected_mode,
            active_explicit_mode: self.active_explicit_mode,
            active_is_partial: self.active_is_partial,
            skip_old_plane: self.skip_old_plane,
            scratch: self.scratch,
            temperature_c: self.temperature_c,
            keep_awake: self.keep_awake,
            power_state: self.power_state,
            power_lease: self.power_lease,
            refresh_lease: self.refresh_lease,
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
        if let Some(lease) = self.power_lease.take() {
            lease.park();
        }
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
            Timer::after(Duration::from_millis(u64::from(self.busy_fixed_delay_ms))).await;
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
        let timeout =
            Duration::from_millis(u64::from(self.busy_timeout_ms.max(MIN_BUSY_TIMEOUT_MS)));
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

    async fn spi_write_stage_range(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.dc.set_high().map_err(EpdError::Pin)?;
        if self.active_cs == 1 {
            self.spi2
                .write_secondary(&self.stage[start..end])
                .await
                .map_err(EpdError::Spi)?;
        } else {
            self.spi
                .write(&self.stage[start..end])
                .await
                .map_err(EpdError::Spi)?;
        }
        Ok(())
    }

    async fn flush_stage(&mut self) -> Result<(), FlexEpdError<SPI::Error, P>> {
        if self.stage_len > 0 {
            let len = self.stage_len;
            self.spi_write_stage_range(0, len).await?;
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
        sequence::find_panel_in(self.config_blob)
    }

    fn active_lut_slot(&self) -> u8 {
        self.active_lut_slots[usize::from(self.current_pass).min(self.active_lut_slots.len() - 1)]
    }

    fn active_vsn1_byte(&self) -> u8 {
        self.active_vsn1[usize::from(self.current_pass).min(self.active_vsn1.len() - 1)]
    }

    fn find_mode_span(&self, color_scheme: u8, target: ModeTarget) -> Option<ModeSpan> {
        sequence::find_mode_span_in(self.config_blob, color_scheme, target)
    }

    /// Switch the remaining refresh tail to the matching `"fast"` Flex mode
    /// when `RefreshMode::Fast` is requested on a full-frame Direct/Pipe write
    /// and the config provides a verified compatible `"fast"` mode (same pass
    /// count, LUT slot, and byte-for-byte identical pre-`Image` + `Image` prefix).
    fn try_switch_to_fast_tail(&mut self) {
        if self.active_mode_in_stage {
            return;
        }
        let Some((fast_offset, fast_len, fast_post_image)) = sequence::select_fast_tail_in(
            self.inflater.as_deref_mut(),
            self.config_blob,
            self.spi2.is_present(),
            self.stage,
            self.active_mode_offset,
            self.active_mode_len,
            self.seq_cursor,
            self.active_passes,
            &self.active_lut_slots,
            &self.active_vsn1,
            self.active_display,
            self.active_rect,
        ) else {
            return;
        };
        self.active_mode_offset = fast_offset;
        self.active_mode_len = fast_len;
        self.seq_cursor = fast_post_image;
    }

    fn resolve_mode_span(
        &self,
        selected_mode: Option<u8>,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<ModeSpan, FlexEpdError<SPI::Error, P>> {
        let span = match selected_mode {
            Some(idx) => sequence::find_mode_span_by_index_in(self.config_blob, idx),
            None => {
                let target = if partial_rect.is_some() {
                    ModeTarget::Partial
                } else {
                    ModeTarget::Full
                };
                self.find_mode_span(display.color_scheme, target)
            }
        };
        span.ok_or(FlexEpdError::MissingMode)
    }

    #[cfg(test)]
    fn find_lut_span_in(
        config_blob: &[u8],
        slot: u8,
    ) -> Result<(usize, usize, bool), FlexEpdError<SPI::Error, P>> {
        sequence::find_lut_span_in(config_blob, slot).map_err(Into::into)
    }

    fn find_lut_span(&self, slot: u8) -> Result<(usize, usize, bool), FlexEpdError<SPI::Error, P>> {
        sequence::find_lut_span_in(self.config_blob, slot).map_err(Into::into)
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

    fn validate_cs_select(
        sel: u8,
        has_secondary_spi: bool,
    ) -> Result<u8, FlexEpdError<SPI::Error, P>> {
        sequence::validate_cs_select(sel, has_secondary_spi).map_err(Into::into)
    }

    fn prepare_and_validate_mode(
        &mut self,
        span: ModeSpan,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<PreparedMode, FlexEpdError<SPI::Error, P>> {
        sequence::prepare_and_validate_mode_in(
            self.inflater.as_deref_mut(),
            self.config_blob,
            self.spi2.is_present(),
            self.stage,
            span,
            display,
            rect,
        )
        .map_err(Into::into)
    }

    async fn exec_command_data(
        &mut self,
        cmd: u8,
        data_start: usize,
        data_end: usize,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.send_command(cmd).await?;
        let mut pos = data_start;
        if pos >= data_end {
            return Ok(());
        }
        let mut tmp = [0u8; 128];
        while pos < data_end {
            let n = (data_end - pos).min(tmp.len());
            tmp[..n].copy_from_slice(&self.active_sequence()[pos..pos + n]);
            self.send_data(&tmp[..n]).await?;
            pos += n;
        }
        Ok(())
    }

    async fn exec_subst(
        &mut self,
        items: &[SubstItem; DRIVE_SEQ_MAX_PAIRS],
        count: usize,
        needs_lut: bool,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        let vsn1 = self.active_vsn1_byte();
        let mut lut_in_stage_len: Option<usize> = None;
        let mut lut_raw_span: Option<(usize, usize)> = None;
        if needs_lut {
            let (lut_off, lut_len, compressed) = self.find_lut_span(self.active_lut_slot())?;
            if compressed {
                self.flush_stage().await?;
                let cap = self.dma_stage_cap();
                let n = sequence::decompress_lut_into_buf(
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
        let lut_slice = if let Some(n) = lut_in_stage_len {
            Some(&self.stage[..n])
        } else {
            lut_raw_span.map(|(off, len)| &self.config_blob[off..off + len])
        };
        let mut buf = [0u8; DRIVE_SEQ_MAX_PAIRS];
        sequence::resolve_subst_bytes(items, count, self.temperature_c, vsn1, lut_slice, &mut buf)?;
        self.send_command(buf[0]).await?;
        if count > 1 {
            self.send_data(&buf[1..count]).await?;
        }
        Ok(())
    }

    async fn exec_set_pin(
        &mut self,
        pin_id: u8,
        state: SetPinState,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.flush_stage().await?;
        let unsupported = || FlexEpdError::UnsupportedEscape(wire::DriveSeqEscape::SetPin as u8);
        match (wire::DriveSeqPinRef::from_wire(u32::from(pin_id)), state) {
            (Some(wire::DriveSeqPinRef::Reset), SetPinState::Low) => {
                self.rst.set_low().map_err(EpdError::Pin)?;
            }
            (Some(wire::DriveSeqPinRef::Reset), SetPinState::High) => {
                self.rst.set_high().map_err(EpdError::Pin)?;
            }
            (Some(wire::DriveSeqPinRef::Dc), SetPinState::Low) => {
                self.dc.set_low().map_err(EpdError::Pin)?;
            }
            (Some(wire::DriveSeqPinRef::Dc), SetPinState::High) => {
                self.dc.set_high().map_err(EpdError::Pin)?;
            }
            _ => return Err(unsupported()),
        }
        Ok(())
    }

    async fn exec_lut(
        &mut self,
        slice: Option<(u16, u16)>,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        let (lut_off, lut_len, compressed) = self.find_lut_span(self.active_lut_slot())?;
        let vsn1 = self.active_vsn1_byte();
        let checked_slice = match slice {
            None => None,
            Some((offset, length)) => {
                let off = usize::from(offset);
                let len = usize::from(length);
                let end = off.checked_add(len).ok_or(FlexEpdError::InvalidSequence)?;
                Some((off, len, end))
            }
        };
        if compressed {
            self.flush_stage().await?;
            let cap = self.dma_stage_cap();
            let raw_len = sequence::decompress_lut_into_buf(
                self.inflater.as_deref_mut(),
                self.config_blob,
                lut_off,
                lut_len,
                &mut self.stage[..cap],
            )?;
            let (start, end) = match checked_slice {
                None => (0, raw_len),
                Some((off, _, end)) => {
                    if end > raw_len {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    (off, end)
                }
            };
            if vsn1 != 0 && LUT_VSN1_PATCH_OFFSET < raw_len {
                self.stage[LUT_VSN1_PATCH_OFFSET] = vsn1;
            }
            if start < end {
                self.spi_write_stage_range(start, end).await?;
            }
            return Ok(());
        }
        let (off, slice_len) = match checked_slice {
            None => (0, lut_len),
            Some((off, len, end)) => {
                if end > lut_len {
                    return Err(FlexEpdError::InvalidSequence);
                }
                (off, len)
            }
        };
        let mut tmp = [0u8; 128];
        let mut pos = 0;
        while pos < slice_len {
            let n = (slice_len - pos).min(tmp.len());
            let abs_pos = off + pos;
            tmp[..n].copy_from_slice(&self.config_blob[lut_off + abs_pos..lut_off + abs_pos + n]);
            if vsn1 != 0 && LUT_VSN1_PATCH_OFFSET >= abs_pos && LUT_VSN1_PATCH_OFFSET < abs_pos + n
            {
                tmp[LUT_VSN1_PATCH_OFFSET - abs_pos] = vsn1;
            }
            self.send_data(&tmp[..n]).await?;
            pos += n;
        }
        Ok(())
    }

    async fn exec_fill(&mut self, spec: FillSpec) -> Result<(), FlexEpdError<SPI::Error, P>> {
        let mut remaining = spec
            .byte_count(
                self.active_display.width,
                self.active_display.height,
                self.active_rect,
            )
            .ok_or(FlexEpdError::InvalidSequence)?;
        self.flush_stage().await?;
        self.send_command(spec.command).await?;
        if remaining == 0 {
            return Ok(());
        }
        let chunk = self.dma_stage_cap().min(512);
        if chunk == 0 {
            return Err(FlexEpdError::InvalidSequence);
        }
        self.stage[..chunk].fill(spec.fill_byte);
        while remaining > 0 {
            let n = remaining.min(chunk);
            self.spi_write_stage_range(0, n).await?;
            remaining -= n;
        }
        Ok(())
    }

    async fn exec_write_scratch(
        &mut self,
        command: u8,
        offset: u8,
        length: u8,
    ) -> Result<(), FlexEpdError<SPI::Error, P>> {
        let off = usize::from(offset);
        let len = usize::from(length);
        self.flush_stage().await?;
        self.send_command(command).await?;
        if len > 0 {
            let mut tmp = [0u8; DRIVE_SEQ_SCRATCH_LEN];
            tmp[..len].copy_from_slice(&self.scratch[off..off + len]);
            self.send_data(&tmp[..len]).await?;
        }
        Ok(())
    }

    async fn step_until_image_or_end(&mut self) -> Result<bool, FlexEpdError<SPI::Error, P>> {
        loop {
            let (action, next_pos) = sequence::decode_next_action(
                self.active_sequence(),
                self.seq_cursor,
                self.active_display,
                self.active_rect,
            )?;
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
                    self.exec_command_data(cmd, data_start, data_end).await?;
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
                    self.exec_subst(&items, count, needs_lut).await?;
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
                    self.exec_set_pin(pin_id, state).await?;
                }
                ExecAction::Lut => {
                    self.seq_cursor = next_pos;
                    self.exec_lut(None).await?;
                }
                ExecAction::LutSlice { offset, length } => {
                    self.seq_cursor = next_pos;
                    self.exec_lut(Some((offset, length))).await?;
                }
                ExecAction::Window { buf, count } => {
                    self.seq_cursor = next_pos;
                    self.send_command(buf[0]).await?;
                    if count > 1 {
                        self.send_data(&buf[1..count]).await?;
                    }
                }
                ExecAction::Fill(spec) => {
                    self.seq_cursor = next_pos;
                    self.exec_fill(spec).await?;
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
                    self.seq_cursor = next_pos;
                    self.exec_write_scratch(command, offset, length).await?;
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
        self.pass_image_count = 0;
        self.planes_remaining_in_pass = 0;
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
        self.active_mode_offset = usize::from(panel.sleep_offset);
        self.active_mode_len = usize::from(panel.sleep_len);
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
        let skip_old_plane = core::mem::take(&mut self.skip_old_plane);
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

        let (resolved_rect, is_sub_rect) =
            validate_partial_rect(display, partial_rect).ok_or(FlexEpdError::InvalidSequence)?;
        let mode_span = self.resolve_mode_span(selected_mode, display, partial_rect)?;
        let prepared = self.prepare_and_validate_mode(mode_span, display, resolved_rect)?;
        let summary = prepared.summary;
        if is_sub_rect && !summary.has_window {
            return Err(FlexEpdError::InvalidSequence);
        }
        if skip_old_plane && (summary.image_count < 2 || mode_span.passes != 1) {
            return Err(FlexEpdError::InvalidSequence);
        }
        let pass_image_count =
            u16::try_from(summary.image_count).map_err(|_| FlexEpdError::InvalidSequence)?;
        let plane_bytes = plane_bytes_for_mode(summary, display, partial_rect, mode_span)
            .ok_or(FlexEpdError::InvalidSequence)?;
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
        self.pass_image_count = pass_image_count;
        self.planes_remaining_in_pass =
            pass_image_count.saturating_sub(if skip_old_plane { 2 } else { 1 });
        self.active_explicit_mode = selected_mode.is_some();
        self.active_is_partial = partial_rect.is_some();
        self.seq_cursor = 0;
        self.active_display = display;
        self.active_rect = resolved_rect;
        self.plane_bytes = plane_bytes;
        self.plane_remaining = plane_bytes;

        // Mark On before awaiting power_on() so cancellation during activation
        // is still cleaned up by abort() (`T13`).
        if !self.power_lease.is_occupied() {
            let _ = self.power_lease.install(PanelPowerLease::acquire());
        }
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
            if skip_old_plane {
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
                if self.planes_remaining_in_pass == 0
                    && self.current_pass.saturating_add(1) >= self.active_passes
                {
                    return Err(FlexEpdError::InvalidSequence);
                }
                self.flush_stage().await?;
                if self.planes_remaining_in_pass > 0 {
                    if !self.step_until_image_or_end().await? {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.planes_remaining_in_pass -= 1;
                } else {
                    if self.step_until_image_or_end().await? {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.current_pass += 1;
                    self.seq_cursor = 0;
                    // Per opendisplay_structs.h: every sequence starts with CS 0 and zeroed scratch.
                    self.active_cs = 0;
                    self.scratch = [0u8; DRIVE_SEQ_SCRATCH_LEN];
                    if !self.step_until_image_or_end().await? {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                    self.planes_remaining_in_pass = self.pass_image_count.saturating_sub(1);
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
        if !self.refresh_lease.is_occupied() {
            let _ = self
                .refresh_lease
                .install(EpdRefreshGuard::begin(self.telemetry));
        }

        let res = async {
            self.flush_stage().await?;
            if self.plane_remaining != 0
                || self.planes_remaining_in_pass != 0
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
        if let Some(guard) = self.refresh_lease.take() {
            guard.complete(self.telemetry);
        }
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
        if let Some(guard) = self.refresh_lease.take() {
            guard.complete(self.telemetry);
        }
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
        if !self.power_lease.is_occupied() {
            let _ = self.power_lease.install(PanelPowerLease::acquire());
        }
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
        sequence::validate_config_commit_in(
            blob,
            self.spi2.is_present(),
            self.inflater.as_deref_mut(),
            self.stage,
        )
    }

    fn validate_begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        let (resolved_rect, is_sub_rect) =
            validate_partial_rect(display, partial_rect).ok_or(FlexEpdError::InvalidSequence)?;
        let mode_span = self.resolve_mode_span(self.selected_mode, display, partial_rect)?;
        let summary = self
            .prepare_and_validate_mode(mode_span, display, resolved_rect)?
            .summary;
        if is_sub_rect && !summary.has_window {
            return Err(FlexEpdError::InvalidSequence);
        }
        if self.skip_old_plane && (summary.image_count < 2 || mode_span.passes != 1) {
            return Err(FlexEpdError::InvalidSequence);
        }
        let _ = u16::try_from(summary.image_count).map_err(|_| FlexEpdError::InvalidSequence)?;
        plane_bytes_for_mode(summary, display, partial_rect, mode_span)
            .ok_or(FlexEpdError::InvalidSequence)?;
        Ok(())
    }
}

/// Linear obligation token representing an energized [`PanelPowerGate`] rail.
///
/// Must be explicitly parked via [`Self::park`] once the panel power rail has
/// been turned off. In test, debug, and Kani builds, dropping an unparked lease
/// panics (`0 B` release overhead).
///
/// ```compile_fail
/// use od_device::flex_epd::PanelPowerLease;
/// let lease = PanelPowerLease::acquire();
/// let _copy = lease.clone();
/// ```
///
/// ```compile_fail
/// use od_device::flex_epd::PanelPowerLease;
/// let lease = PanelPowerLease::acquire();
/// lease.park();
/// lease.park();
/// ```
///
/// ```
/// use od_device::flex_epd::PanelPowerLease;
/// let lease = PanelPowerLease::acquire();
/// lease.park();
/// ```
#[must_use = "PanelPowerLease must be explicitly retired via park()"]
pub struct PanelPowerLease {
    _priv: (),
    #[cfg(any(test, debug_assertions, kani))]
    disarmed: bool,
}

impl PanelPowerLease {
    /// Acquire a linear obligation token for an energized panel power rail.
    pub const fn acquire() -> Self {
        Self {
            _priv: (),
            #[cfg(any(test, debug_assertions, kani))]
            disarmed: false,
        }
    }

    /// Explicitly retire the obligation once the panel power rail is parked off.
    pub fn park(mut self) {
        let _ = &mut self;
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl Drop for PanelPowerLease {
    fn drop(&mut self) {
        assert!(
            self.disarmed,
            "PanelPowerLease dropped without calling park()"
        );
    }
}

/// Linear obligation guard for an active EPD refresh cycle.
///
/// Must be explicitly retired via [`Self::complete`]. In test, debug, and Kani
/// builds, dropping an uncompleted guard panics (`0 B` release overhead).
///
/// ```compile_fail
/// use od_device::flex_epd::EpdRefreshGuard;
/// let guard = EpdRefreshGuard::begin(None);
/// let _copy = guard.clone();
/// ```
///
/// ```compile_fail
/// use od_device::flex_epd::EpdRefreshGuard;
/// let guard = EpdRefreshGuard::begin(None);
/// guard.complete(None);
/// guard.complete(None);
/// ```
///
/// ```
/// use od_device::flex_epd::EpdRefreshGuard;
/// let guard = EpdRefreshGuard::begin(None);
/// guard.complete(None);
/// ```
#[must_use = "EpdRefreshGuard must be explicitly retired via complete()"]
pub struct EpdRefreshGuard {
    _priv: (),
    #[cfg(any(test, debug_assertions, kani))]
    disarmed: bool,
}

impl EpdRefreshGuard {
    /// Begin an EPD refresh obligation, marking telemetry active if present.
    pub fn begin(telemetry: Option<&crate::power::BoardTelemetry>) -> Self {
        if let Some(tel) = telemetry {
            tel.set_epd_refresh_active(true);
        }
        Self {
            _priv: (),
            #[cfg(any(test, debug_assertions, kani))]
            disarmed: false,
        }
    }

    /// Explicitly complete the EPD refresh obligation and clear telemetry.
    pub fn complete(mut self, telemetry: Option<&crate::power::BoardTelemetry>) {
        let _ = &mut self;
        if let Some(tel) = telemetry {
            tel.set_epd_refresh_active(false);
        }
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl Drop for EpdRefreshGuard {
    fn drop(&mut self) {
        assert!(
            self.disarmed,
            "EpdRefreshGuard dropped without calling complete()"
        );
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
