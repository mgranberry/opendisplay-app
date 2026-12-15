//! Hardware-agnostic async EPD panel drivers (`embedded-hal-async`).

use embassy_time::{with_timeout, Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

/// Settle delay (ms) before sampling `BUSY` after issuing a panel command (e.g., `0x12` SWRESET/Refresh,
/// `0x20` Master Activation, `0x04` Power On) so `BUSY` has time to assert before we check for idle.
pub const BUSY_ASSERT_SETTLE_MS: u64 = 1;

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// Coalesce small BLE chunks into 4 KiB (`4096 B`) bursts to match `dma_tx_buf!(4096)` 1:1
/// and amortize DMA descriptor + CS setup overhead on ESP32 and nRF52.
pub const WRITE_STAGE_LEN: usize = 4096;
/// Chunks at or above 1 KiB (e.g. streaming gunzip output) bypass staging zero-copy.
pub(crate) const DIRECT_WRITE_MIN_LEN: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagedWritePlan {
    pub(crate) flush_staged_first: bool,
    pub(crate) write_packed_direct: bool,
}

pub(crate) fn plan_staged_write(
    stage_len: usize,
    stage_cap: usize,
    direct_min: usize,
    packed_len: usize,
) -> StagedWritePlan {
    if packed_len == 0 {
        return StagedWritePlan {
            flush_staged_first: false,
            write_packed_direct: false,
        };
    }
    let direct_threshold = direct_min.min(stage_cap);
    if stage_cap == 0 || packed_len >= direct_threshold {
        return StagedWritePlan {
            // Preserve strict FIFO byte order: flush any staged prefix before bypassing stage.
            flush_staged_first: stage_len > 0,
            write_packed_direct: true,
        };
    }
    StagedWritePlan {
        flush_staged_first: stage_len.saturating_add(packed_len) > stage_cap,
        write_packed_direct: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpdError<S, P> {
    Spi(S),
    Pin(P),
    BusyTimeout,
}

/// Streaming zero-framebuffer `SSD1677` (`0x0027` `EP426_800x480`) display sink
/// over a shared async `embedded_hal_async::spi::SpiDevice` (works with ESP32 `SpiDma`
/// and nRF52 `Spim` EasyDMA).
pub struct Ssd1677Sink<'a, SPI, DC, RST, BUSY> {
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    stage: &'a mut [u8],
    stage_len: usize,
}

impl<'a, SPI, DC, RST, BUSY, P> Ssd1677Sink<'a, SPI, DC, RST, BUSY>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    pub fn new(spi: SPI, dc: DC, rst: RST, busy: BUSY, stage: &'a mut [u8]) -> Self {
        Self {
            spi,
            dc,
            rst,
            busy,
            stage,
            stage_len: 0,
        }
    }

    async fn send_command(&mut self, cmd: u8) -> Result<(), EpdError<SPI::Error, P>> {
        self.dc.set_low().map_err(EpdError::Pin)?;
        self.spi.write(&[cmd]).await.map_err(EpdError::Spi)
    }

    async fn send_data(&mut self, data: &[u8]) -> Result<(), EpdError<SPI::Error, P>> {
        self.dc.set_high().map_err(EpdError::Pin)?;
        self.spi.write(data).await.map_err(EpdError::Spi)
    }

    async fn send_cmd_data(&mut self, cmd: u8, data: &[u8]) -> Result<(), EpdError<SPI::Error, P>> {
        self.send_command(cmd).await?;
        if !data.is_empty() {
            self.send_data(data).await?;
        }
        Ok(())
    }

    async fn wait_busy_low(&mut self) -> Result<(), EpdError<SPI::Error, P>> {
        // Allow the panel controller time to assert BUSY after SPI commands before sampling idle.
        Timer::after(Duration::from_millis(BUSY_ASSERT_SETTLE_MS)).await;
        if self.busy.is_low().map_err(EpdError::Pin)? {
            return Ok(());
        }
        match with_timeout(BUSY_TIMEOUT, self.busy.wait_for_low()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(EpdError::BusyTimeout),
        }
    }

    async fn enter_deep_sleep(&mut self) {
        // Deep Sleep Mode 1 (0x01) retains SSD1677 internal RAM across sleeps for fast/partial updates.
        let _ = self.send_cmd_data(0x10, &[0x01]).await;
        // Keep RST HIGH so SSD1677 does not wake in deep sleep.
        let _ = self.rst.set_high();
    }

    async fn set_window_and_cursor(
        &mut self,
        panel_width: u16,
        rect: PartialRect,
    ) -> Result<(), EpdError<SPI::Error, P>> {
        let max_x = panel_width.saturating_sub(1);
        let x_start = max_x.saturating_sub(rect.x);
        let x_end = max_x.saturating_sub(rect.x.saturating_add(rect.w).saturating_sub(1));
        let y_start = rect.y;
        let y_end = rect.y.saturating_add(rect.h).saturating_sub(1);

        let xs = x_start.to_le_bytes();
        let xe = x_end.to_le_bytes();
        let ys = y_start.to_le_bytes();
        let ye = y_end.to_le_bytes();

        self.send_cmd_data(0x44, &[xs[0], xs[1], xe[0], xe[1]])
            .await?;
        self.send_cmd_data(0x4E, &xs).await?;
        self.send_cmd_data(0x45, &[ys[0], ys[1], ye[0], ye[1]])
            .await?;
        self.send_cmd_data(0x4F, &ys).await
    }

    async fn flush_stage(&mut self) -> Result<(), EpdError<SPI::Error, P>> {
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
}

impl<SPI, DC, RST, BUSY, P> DisplaySink for Ssd1677Sink<'_, SPI, DC, RST, BUSY>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    type Error = EpdError<SPI::Error, P>;

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.stage_len = 0;
        self.rst.set_low().map_err(EpdError::Pin)?;
        Timer::after(Duration::from_millis(10)).await;
        self.rst.set_high().map_err(EpdError::Pin)?;
        Timer::after(Duration::from_millis(10)).await;
        self.wait_busy_low().await?;

        // Exact glass-verified 0x0027 (EP426_800x480) init sequence.
        self.send_command(0x12).await?;
        self.wait_busy_low().await?;
        self.send_cmd_data(0x18, &[0x80]).await?;
        self.send_cmd_data(0x0C, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80])
            .await?;
        let gate_end = display.height.saturating_sub(1).to_le_bytes();
        self.send_cmd_data(0x01, &[gate_end[0], gate_end[1], 0x02])
            .await?;
        let border = if partial_rect.is_some() { 0x80 } else { 0x01 };
        self.send_cmd_data(0x3C, &[border]).await?;
        self.send_cmd_data(0x11, &[0x02]).await?;
        let rect = partial_rect.unwrap_or(PartialRect {
            x: 0,
            y: 0,
            w: display.width,
            h: display.height,
        });
        self.set_window_and_cursor(display.width, rect).await?;
        self.wait_busy_low().await?;

        // Enter BW RAM write mode (0x24) and leave DC HIGH for chunk streaming.
        self.send_command(0x24).await?;
        self.dc.set_high().map_err(EpdError::Pin)?;
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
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
        let end = self.stage_len + packed.len();
        self.stage[self.stage_len..end].copy_from_slice(packed);
        self.stage_len = end;
        Ok(())
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        self.flush_stage().await?;
        match mode {
            RefreshMode::Full => {
                self.send_cmd_data(0x22, &[0xF7]).await?;
                self.send_command(0x20).await?;
            }
            RefreshMode::Fast => {
                self.send_cmd_data(0x1A, &[0x5A, 0x00]).await?;
                self.send_cmd_data(0x22, &[0x91]).await?;
                self.send_command(0x20).await?;
                self.wait_busy_low().await?;
                self.send_cmd_data(0x22, &[0xC7]).await?;
                self.send_command(0x20).await?;
            }
            RefreshMode::Partial => {
                self.send_cmd_data(0x22, &[0xFF]).await?;
                self.send_command(0x20).await?;
            }
        }
        let res = self.wait_busy_low().await;
        self.enter_deep_sleep().await;
        res
    }

    async fn abort(&mut self) {
        self.stage_len = 0;
        self.enter_deep_sleep().await;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::convert::Infallible;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use embedded_hal_async::spi::{ErrorType, Operation};
    use std::vec::Vec;

    use super::*;

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    struct MockPin;

    impl embedded_hal::digital::ErrorType for MockPin {
        type Error = Infallible;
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

    #[derive(Default)]
    struct MockSpi {
        writes: Vec<Vec<u8>>,
    }

    impl ErrorType for MockSpi {
        type Error = Infallible;
    }

    impl SpiDevice for MockSpi {
        async fn transaction(
            &mut self,
            operations: &mut [Operation<'_, u8>],
        ) -> Result<(), Self::Error> {
            let mut batch = Vec::new();
            for op in operations {
                if let Operation::Write(bytes) = op {
                    batch.extend_from_slice(bytes);
                }
            }
            if !batch.is_empty() {
                self.writes.push(batch);
            }
            Ok(())
        }
    }

    #[test]
    fn coalesces_small_chunks_into_packet_aligned_bursts() {
        let mut stage = [0u8; WRITE_STAGE_LEN];
        let mut sink = Ssd1677Sink::new(MockSpi::default(), MockPin, MockPin, MockPin, &mut stage);
        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: false,
        };
        block_on(sink.begin_frame(disp, None)).unwrap();
        sink.spi.writes.clear();

        let chunk = [0x5Au8; 240];
        for _ in 0..200 {
            block_on(sink.write_chunk(0, &chunk)).unwrap();
        }
        // 200 * 240 = 48,000 bytes; 17 chunks = 4,080 <= 4,096, so 11 flushes before refresh,
        // plus 1 final flush (13 * 240 = 3,120 B) in refresh().
        assert_eq!(sink.spi.writes.len(), 11);
        for w in &sink.spi.writes {
            assert_eq!(w.len(), 4080);
        }

        block_on(sink.refresh(RefreshMode::Full)).unwrap();
        // refresh(Full) flushes the final 3,120 B chunk, then sends 0x22, 0xF7, 0x20, 0x10, 0x01.
        assert_eq!(sink.spi.writes[11].len(), 3120);
        let total_pixel_bytes: usize = sink.spi.writes[..12].iter().map(Vec::len).sum();
        assert_eq!(total_pixel_bytes, 48_000);
    }

    #[test]
    fn large_chunks_bypass_staging_and_abort_drops_staged() {
        let mut stage = [0u8; WRITE_STAGE_LEN];
        let mut sink = Ssd1677Sink::new(MockSpi::default(), MockPin, MockPin, MockPin, &mut stage);
        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: false,
        };
        block_on(sink.begin_frame(disp, None)).unwrap();
        sink.spi.writes.clear();

        let big = [0xA5u8; 2560];
        block_on(sink.write_chunk(0, &big)).unwrap();
        assert_eq!(sink.spi.writes.len(), 1);
        assert_eq!(sink.spi.writes[0].len(), 2560);

        block_on(sink.write_chunk(2560, &[0x11; 100])).unwrap();
        assert_eq!(sink.stage_len, 100);
        block_on(sink.abort());
        assert_eq!(sink.stage_len, 0);
    }

    #[test]
    fn fast_and_partial_refresh_emit_expected_ssd1677_sequences() {
        let mut stage = [0u8; WRITE_STAGE_LEN];
        let mut sink = Ssd1677Sink::new(MockSpi::default(), MockPin, MockPin, MockPin, &mut stage);
        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: true,
        };

        // Fast full refresh sequence.
        block_on(sink.begin_frame(disp, None)).unwrap();
        sink.spi.writes.clear();
        block_on(sink.refresh(RefreshMode::Fast)).unwrap();
        assert_eq!(
            sink.spi.writes,
            std::vec![
                std::vec![0x1A],
                std::vec![0x5A, 0x00],
                std::vec![0x22],
                std::vec![0x91],
                std::vec![0x20],
                std::vec![0x22],
                std::vec![0xC7],
                std::vec![0x20],
                std::vec![0x10],
                std::vec![0x01],
            ]
        );

        // Partial update window (x=8, y=16, w=16, h=8) -> x_start=791 (0x0317), x_end=776 (0x0308).
        sink.spi.writes.clear();
        let rect = PartialRect {
            x: 8,
            y: 16,
            w: 16,
            h: 8,
        };
        block_on(sink.begin_frame(disp, Some(rect))).unwrap();
        assert!(sink
            .spi
            .writes
            .windows(2)
            .any(|w| w == [std::vec![0x3C], std::vec![0x80]]));
        assert!(sink
            .spi
            .writes
            .windows(2)
            .any(|w| w == [std::vec![0x44], std::vec![0x17, 0x03, 0x08, 0x03]]));
        assert!(sink
            .spi
            .writes
            .windows(2)
            .any(|w| w == [std::vec![0x45], std::vec![0x10, 0x00, 0x17, 0x00]]));

        sink.spi.writes.clear();
        block_on(sink.refresh(RefreshMode::Partial)).unwrap();
        assert_eq!(
            sink.spi.writes,
            std::vec![
                std::vec![0x22],
                std::vec![0xFF],
                std::vec![0x20],
                std::vec![0x10],
                std::vec![0x01],
            ]
        );
    }

    #[test]
    fn write_chunk_preserves_fifo_order_when_large_chunk_follows_staged_prefix() {
        let mut stage = [0u8; WRITE_STAGE_LEN];
        let mut sink = Ssd1677Sink::new(MockSpi::default(), MockPin, MockPin, MockPin, &mut stage);
        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: false,
        };
        block_on(sink.begin_frame(disp, None)).unwrap();
        sink.spi.writes.clear();

        // Stage a < DIRECT_WRITE_MIN_LEN prefix, then send a >= DIRECT_WRITE_MIN_LEN chunk
        // where 400 + 1500 <= WRITE_STAGE_LEN, followed by another small tail chunk.
        block_on(sink.write_chunk(0, &[0x11; 400])).unwrap();
        block_on(sink.write_chunk(400, &[0x22; 1500])).unwrap();
        block_on(sink.write_chunk(1900, &[0x33; 300])).unwrap();
        block_on(sink.refresh(RefreshMode::Full)).unwrap();

        // Pixel writes occur before the refresh command sequence (0x22, 0xF7, 0x20, 0x10, 0x01).
        let pixel_writes = &sink.spi.writes[..sink.spi.writes.len() - 5];
        let mut got = Vec::new();
        for w in pixel_writes {
            got.extend_from_slice(w);
        }
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0x11; 400]);
        expected.extend_from_slice(&[0x22; 1500]);
        expected.extend_from_slice(&[0x33; 300]);
        assert_eq!(got, expected);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn staged_write_inductive_fifo_and_bounds() {
        let stage_cap: usize = kani::any();
        kani::assume(stage_cap <= 8);
        let direct_min: usize = kani::any();
        kani::assume(direct_min <= 8);
        let old_stage_len: usize = kani::any();
        kani::assume(old_stage_len <= stage_cap);
        let packed_len: usize = kani::any();
        kani::assume(packed_len <= 8);

        let old_stage: [u8; 8] = kani::any();
        let packed: [u8; 8] = kani::any();

        let mut stage = old_stage;
        let mut stage_len = old_stage_len;
        let mut emitted = [0u8; 16];
        let mut emitted_len = 0usize;

        let plan = plan_staged_write(stage_len, stage_cap, direct_min, packed_len);
        if stage_len > 0 && packed_len > 0 && packed_len >= direct_min.min(stage_cap) {
            assert!(plan.flush_staged_first);
        }

        if plan.flush_staged_first {
            emitted[emitted_len..emitted_len + stage_len].copy_from_slice(&stage[..stage_len]);
            emitted_len += stage_len;
            stage_len = 0;
        }
        if plan.write_packed_direct {
            emitted[emitted_len..emitted_len + packed_len].copy_from_slice(&packed[..packed_len]);
            emitted_len += packed_len;
        } else if packed_len > 0 {
            let end = stage_len + packed_len;
            assert!(end <= stage_cap);
            stage[stage_len..end].copy_from_slice(&packed[..packed_len]);
            stage_len = end;
        }

        assert!(stage_len <= stage_cap);
        assert_eq!(emitted_len + stage_len, old_stage_len + packed_len);

        // Verify emitted ++ stage == old_stage ++ packed byte-for-byte.
        let mut combined = [0u8; 16];
        combined[..emitted_len].copy_from_slice(&emitted[..emitted_len]);
        combined[emitted_len..emitted_len + stage_len].copy_from_slice(&stage[..stage_len]);

        let mut expected = [0u8; 16];
        expected[..old_stage_len].copy_from_slice(&old_stage[..old_stage_len]);
        expected[old_stage_len..old_stage_len + packed_len].copy_from_slice(&packed[..packed_len]);

        let mut idx = 0usize;
        while idx < old_stage_len + packed_len {
            assert_eq!(combined[idx], expected[idx]);
            idx += 1;
        }
    }

    #[kani::proof]
    fn staged_write_production_constants_no_overflow() {
        let stage_len: usize = kani::any();
        kani::assume(stage_len <= WRITE_STAGE_LEN);
        let packed_len: usize = kani::any();
        kani::assume(packed_len <= 8192);

        let plan = plan_staged_write(stage_len, WRITE_STAGE_LEN, DIRECT_WRITE_MIN_LEN, packed_len);
        if plan.write_packed_direct {
            if stage_len > 0 {
                assert!(plan.flush_staged_first);
            }
        } else if packed_len > 0 {
            let base = if plan.flush_staged_first {
                0
            } else {
                stage_len
            };
            assert!(base + packed_len <= WRITE_STAGE_LEN);
        }
    }
}
