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
use od_proto::generated::tlv_schema::{DisplayLut, DisplayMode, DisplayPanel};
use od_proto::generated::wire_constants as wire;

use crate::epd::{plan_staged_write, EpdError, DIRECT_WRITE_MIN_LEN};
use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

const MIN_BUSY_TIMEOUT_MS: u64 = 1_000;
const MODE_FLAG_UNCOMPRESSED_SEQ: u16 = 0x8000;

struct ScanStep {
    next_pos: usize,
    is_image: bool,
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

/// Hardware-agnostic Flex-sequence display sink over `embedded-hal-async`.
///
/// Reads `DisplayPanel` (`0xB1`), `DisplayMode` (`0xAE`), and `DisplayLut` (`0xAF`)
/// directly from `config_blob` in place (zero heap, zero duplicate config buffer).
pub struct FlexDisplaySink<'a, SPI, DC, RST, BUSY> {
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    stage: &'a mut [u8],
    stage_len: usize,
    config_blob: &'a [u8],
    active_mode_offset: usize,
    active_mode_len: usize,
    seq_cursor: usize,
    plane_bytes: usize,
    plane_remaining: usize,
    active_rect: PartialRect,
    active_display: DisplayConfiguration,
    busy_idle_high: bool,
    busy_timeout_ms: u64,
    selected_mode: Option<u8>,
}

impl<'a, SPI, DC, RST, BUSY, P> FlexDisplaySink<'a, SPI, DC, RST, BUSY>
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
        Self {
            spi,
            dc,
            rst,
            busy,
            stage,
            stage_len: 0,
            config_blob,
            active_mode_offset: 0,
            active_mode_len: 0,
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
            busy_idle_high: false,
            busy_timeout_ms: 30_000,
            selected_mode: None,
        }
    }

    /// Update the active Flex config slice (e.g. after a runtime config commit).
    pub fn set_config_blob(&mut self, config_blob: &'a [u8]) {
        self.config_blob = config_blob;
    }

    async fn send_command(&mut self, cmd: u8) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.dc.set_low().map_err(EpdError::Pin)?;
        self.spi.write(&[cmd]).await.map_err(EpdError::Spi)?;
        Ok(())
    }

    async fn send_data(&mut self, data: &[u8]) -> Result<(), FlexEpdError<SPI::Error, P>> {
        self.dc.set_high().map_err(EpdError::Pin)?;
        self.spi.write(data).await.map_err(EpdError::Spi)?;
        Ok(())
    }

    async fn wait_busy_idle(&mut self) -> Result<(), FlexEpdError<SPI::Error, P>> {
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
            self.spi
                .write(&self.stage[..self.stage_len])
                .await
                .map_err(EpdError::Spi)?;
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
            self.stage.len(),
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

    fn find_panel(&self) -> Option<(bool, u64, usize, usize)> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let panel = env.tlvs().get::<DisplayPanel<'_>>().ok().flatten()?;
        let sleep_seq = panel.sleep_sequence();
        let base_ptr = self.config_blob.as_ptr() as usize;
        let offset = (sleep_seq.as_ptr() as usize).checked_sub(base_ptr)?;
        Some((
            panel.busy_idle_level() != 0,
            u64::from(panel.busy_timeout_ms()),
            offset,
            sleep_seq.len(),
        ))
    }

    fn find_mode_span(&self, color_scheme: u8, want_partial: bool) -> Option<(usize, usize)> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let base_ptr = self.config_blob.as_ptr() as usize;
        let mut fallback: Option<(usize, usize)> = None;
        for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
            let Ok((_, mode)) = item else { continue };
            if mode.color_scheme() != color_scheme {
                continue;
            }
            if mode.seq_len() & MODE_FLAG_UNCOMPRESSED_SEQ != 0 {
                continue;
            }
            let seq_len = usize::from(mode.seq_len());
            let Some(seq) = mode.tail().get(..seq_len) else {
                continue;
            };
            let offset = (seq.as_ptr() as usize).checked_sub(base_ptr)?;
            let span = (offset, seq.len());
            let is_partial_name = mode.mode_name().starts_with(b"partial");
            if want_partial == is_partial_name {
                return Some(span);
            }
            if fallback.is_none() {
                fallback = Some(span);
            }
        }
        fallback
    }

    fn find_mode_span_by_index(&self, mode_index: u8) -> Option<(usize, usize)> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let base_ptr = self.config_blob.as_ptr() as usize;
        for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
            let Ok((_, mode)) = item else { continue };
            if mode.mode_index() != mode_index {
                continue;
            }
            if mode.seq_len() & MODE_FLAG_UNCOMPRESSED_SEQ != 0 {
                continue;
            }
            let seq_len = usize::from(mode.seq_len());
            let Some(seq) = mode.tail().get(..seq_len) else {
                continue;
            };
            let offset = (seq.as_ptr() as usize).checked_sub(base_ptr)?;
            return Some((offset, seq.len()));
        }
        None
    }

    fn find_lut_span(&self, slot: u8) -> Option<(usize, usize)> {
        let env = FlexEnvelope::parse(self.config_blob).ok()?;
        let base_ptr = self.config_blob.as_ptr() as usize;
        for item in env.tlvs().iter_of::<DisplayLut<'_>>() {
            let Ok((_, lut)) = item else { continue };
            if lut.lut_slot() == slot {
                let tail = lut.tail();
                let offset = (tail.as_ptr() as usize).checked_sub(base_ptr)?;
                return Some((offset, tail.len()));
            }
        }
        None
    }

    fn active_sequence(&self) -> &[u8] {
        self.config_blob
            .get(self.active_mode_offset..self.active_mode_offset + self.active_mode_len)
            .unwrap_or(&[])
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
            wire::DriveSeqEscape::Delay | wire::DriveSeqEscape::SetPin => (4, false),
            wire::DriveSeqEscape::ImageSlice => (4, true),
            wire::DriveSeqEscape::LutSlice => (6, false),
            wire::DriveSeqEscape::Window => {
                let cnt = *seq.get(pos + 2).ok_or(FlexEpdError::InvalidSequence)?;
                (3 + usize::from(cnt) * 2, false)
            }
            wire::DriveSeqEscape::Fill => (5, false),
            _ => return Err(FlexEpdError::UnsupportedEscape(esc)),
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

    fn count_image_escapes(seq: &[u8]) -> Result<usize, FlexEpdError<SPI::Error, P>> {
        let mut pos = 0usize;
        let mut count = 0usize;
        while let Some(step) = Self::step_image_escape_scan(seq, pos)? {
            if step.is_image {
                count += 1;
            }
            pos = step.next_pos;
        }
        Ok(count)
    }

    fn eval_window_pair(
        kind: u8,
        value: u8,
        display: DisplayConfiguration,
        rect: PartialRect,
    ) -> Result<u8, FlexEpdError<SPI::Error, P>> {
        if kind == 0 {
            return Ok(value);
        }
        if kind != 1 {
            return Err(FlexEpdError::InvalidSequence);
        }
        let sel = value & 0x07;
        let hi_byte = (value & 0x08) != 0;
        let mirror = (value & 0x10) != 0;
        let end_minus_1 = (value & 0x20) != 0;
        let mut coord: u16 = match sel {
            0 => rect.x,
            1 => rect.x.saturating_add(rect.w),
            2 => rect.y,
            3 => rect.y.saturating_add(rect.h),
            4 => rect.w,
            5 => rect.h,
            6 => display.width,
            7 => display.height,
            _ => unreachable!(),
        };
        if end_minus_1 {
            coord = coord.saturating_sub(1);
        }
        if mirror && sel < 6 {
            coord = if matches!(sel, 0 | 1 | 4) {
                display.width.saturating_sub(1).saturating_sub(coord)
            } else {
                display.height.saturating_sub(1).saturating_sub(coord)
            };
        }
        Ok(if hi_byte {
            (coord >> 8) as u8
        } else {
            (coord & 0xFF) as u8
        })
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
                wire::DriveSeqEscape::Lut => {
                    self.seq_cursor += 2;
                    if let Some((lut_off, lut_len)) = self.find_lut_span(0) {
                        let mut tmp = [0u8; 128];
                        let mut pos = 0;
                        while pos < lut_len {
                            let n = (lut_len - pos).min(tmp.len());
                            tmp[..n].copy_from_slice(
                                &self.config_blob[lut_off + pos..lut_off + pos + n],
                            );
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
                    self.seq_cursor += 5;
                    self.send_command(cmd).await?;
                    self.dc.set_high().map_err(EpdError::Pin)?;
                    let mut remaining = self.plane_bytes;
                    let chunk = self.stage.len().clamp(1, 512);
                    self.stage[..chunk].fill(fill_byte);
                    while remaining > 0 {
                        let n = remaining.min(chunk);
                        self.spi
                            .write(&self.stage[..n])
                            .await
                            .map_err(EpdError::Spi)?;
                        remaining -= n;
                    }
                }
                _ => return Err(FlexEpdError::UnsupportedEscape(esc)),
            }
        }
    }

    async fn run_sleep_sequence(&mut self) {
        let Some((busy_idle, busy_to, offset, len)) = self.find_panel() else {
            let _ = self.send_command(0x10).await;
            let _ = self.send_data(&[0x01]).await;
            let _ = self.rst.set_high();
            return;
        };
        self.busy_idle_high = busy_idle;
        self.busy_timeout_ms = busy_to;
        let mut pos = 0usize;
        while pos < len {
            let slice = &self.config_blob[offset..offset + len];
            let step_len = usize::from(slice[pos]);
            if step_len == 0 {
                let esc = slice.get(pos + 1).copied().unwrap_or(0);
                if esc == wire::DriveSeqEscape::End as u8 {
                    break;
                }
                if esc == wire::DriveSeqEscape::Busy as u8 {
                    pos += 2;
                    let _ = self.wait_busy_idle().await;
                    continue;
                }
                if esc == wire::DriveSeqEscape::Delay as u8 && pos + 3 < len {
                    let ms = u16::from_le_bytes([slice[pos + 2], slice[pos + 3]]);
                    pos += 4;
                    Timer::after(Duration::from_millis(u64::from(ms))).await;
                    continue;
                }
                break;
            }
            let end = pos + 1 + step_len;
            if end > len {
                break;
            }
            let cmd = slice[pos + 1];
            let mut tmp = [0u8; 32];
            let data_len = (end - (pos + 2)).min(tmp.len());
            tmp[..data_len].copy_from_slice(&slice[pos + 2..pos + 2 + data_len]);
            pos = end;
            if self.send_command(cmd).await.is_err() {
                break;
            }
            if data_len > 0 && self.send_data(&tmp[..data_len]).await.is_err() {
                break;
            }
        }
        let _ = self.rst.set_high();
    }
}

impl<SPI, DC, RST, BUSY, P> DisplaySink for FlexDisplaySink<'_, SPI, DC, RST, BUSY>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    type Error = FlexEpdError<SPI::Error, P>;

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.stage_len = 0;
        let (busy_idle, busy_to, _, _) = self.find_panel().unwrap_or((false, 30_000, 0, 0));
        self.busy_idle_high = busy_idle;
        self.busy_timeout_ms = busy_to;

        let (mode_offset, mode_len) = match self.selected_mode {
            Some(idx) => self
                .find_mode_span_by_index(idx)
                .ok_or(FlexEpdError::MissingMode)?,
            None => self
                .find_mode_span(display.color_scheme, partial_rect.is_some())
                .ok_or(FlexEpdError::MissingMode)?,
        };
        self.active_mode_offset = mode_offset;
        self.active_mode_len = mode_len;
        self.seq_cursor = 0;
        self.active_display = display;
        self.active_rect = partial_rect.unwrap_or(PartialRect {
            x: 0,
            y: 0,
            w: display.width,
            h: display.height,
        });

        let image_count = Self::count_image_escapes(self.active_sequence())?.max(1);
        let frame_bytes = if let Some(rect) = partial_rect {
            let rect_disp = DisplayConfiguration {
                width: rect.w,
                height: rect.h,
                color_scheme: display.color_scheme,
                supports_partial: display.supports_partial,
            };
            rect_disp.frame_len().ok_or(FlexEpdError::InvalidSequence)?
        } else {
            display.frame_len().ok_or(FlexEpdError::InvalidSequence)?
        };
        self.plane_bytes = if partial_rect.is_some()
            && display.color_scheme == wire::ColorScheme::Mono as u8
            && image_count == 2
        {
            frame_bytes
        } else {
            frame_bytes / image_count
        };
        self.plane_remaining = self.plane_bytes;

        self.rst.set_low().map_err(EpdError::Pin)?;
        Timer::after(Duration::from_millis(10)).await;
        self.rst.set_high().map_err(EpdError::Pin)?;
        Timer::after(Duration::from_millis(10)).await;
        self.wait_busy_idle().await?;

        let found_image = self.step_until_image_or_end().await?;
        if !found_image {
            return Err(FlexEpdError::InvalidSequence);
        }
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, mut packed: &[u8]) -> Result<(), Self::Error> {
        while !packed.is_empty() {
            if self.plane_remaining == 0 {
                self.flush_stage().await?;
                let next_image = self.step_until_image_or_end().await?;
                if !next_image {
                    return Err(FlexEpdError::InvalidSequence);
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

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        self.flush_stage().await?;
        while self.step_until_image_or_end().await? {}
        self.run_sleep_sequence().await;
        self.selected_mode = None;
        Ok(())
    }

    async fn abort(&mut self) {
        self.stage_len = 0;
        self.selected_mode = None;
        self.run_sleep_sequence().await;
    }

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.selected_mode = mode;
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
            assert!(res.is_ok());
        }
    }
}
