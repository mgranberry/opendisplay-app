//! Hardware-agnostic async EPD panel drivers (`embedded-hal-async`).

use embassy_time::{with_timeout, Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::{DisplayConfiguration, DisplaySink};

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// Coalesce small BLE chunks into ~2.5 KiB (10 x 241 B Pipe packets, 64 B aligned)
/// bursts to amortize DMA descriptor + CS setup overhead on ESP32 and nRF52.
pub const WRITE_STAGE_LEN: usize = 2560;
/// Chunks at or above 1 KiB (e.g. streaming gunzip output) bypass staging zero-copy.
const DIRECT_WRITE_MIN_LEN: usize = 1024;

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
        if self.busy.is_low().map_err(EpdError::Pin)? {
            return Ok(());
        }
        match with_timeout(BUSY_TIMEOUT, self.busy.wait_for_low()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(EpdError::BusyTimeout),
        }
    }

    async fn enter_deep_sleep(&mut self) {
        let _ = self.send_cmd_data(0x10, &[0x03]).await;
        // Keep RST HIGH so SSD1677 does not wake in deep sleep.
        let _ = self.rst.set_high();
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

    async fn begin_frame(&mut self, _display: DisplayConfiguration) -> Result<(), Self::Error> {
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
        self.send_cmd_data(0x01, &[0xDF, 0x01, 0x02]).await?;
        self.send_cmd_data(0x3C, &[0x01]).await?;
        self.send_cmd_data(0x11, &[0x02]).await?;
        self.send_cmd_data(0x44, &[0x1F, 0x03, 0x00, 0x00]).await?;
        self.send_cmd_data(0x4E, &[0x1F, 0x03]).await?;
        self.send_cmd_data(0x45, &[0x00, 0x00, 0xDF, 0x01]).await?;
        self.send_cmd_data(0x4F, &[0x00, 0x00]).await?;
        self.wait_busy_low().await?;

        // Enter BW RAM write mode (0x24) and leave DC HIGH for chunk streaming.
        self.send_command(0x24).await?;
        self.dc.set_high().map_err(EpdError::Pin)?;
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        if packed.is_empty() {
            return Ok(());
        }
        let cap = self.stage.len();
        let direct_min = DIRECT_WRITE_MIN_LEN.min(cap);
        if self.stage_len == 0 && (cap == 0 || packed.len() >= direct_min) {
            return self.send_data(packed).await;
        }
        if self.stage_len + packed.len() > cap {
            self.flush_stage().await?;
        }
        if cap == 0 || packed.len() >= direct_min {
            return self.send_data(packed).await;
        }
        let end = self.stage_len + packed.len();
        self.stage[self.stage_len..end].copy_from_slice(packed);
        self.stage_len = end;
        Ok(())
    }

    async fn refresh(&mut self) -> Result<(), Self::Error> {
        self.flush_stage().await?;
        self.send_cmd_data(0x22, &[0xF7]).await?;
        self.send_command(0x20).await?;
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
        };
        block_on(sink.begin_frame(disp)).unwrap();
        sink.spi.writes.clear();

        let chunk = [0x5Au8; 240];
        for _ in 0..200 {
            block_on(sink.write_chunk(0, &chunk)).unwrap();
        }
        // 200 * 240 = 48,000 bytes; 10 chunks = 2,400 <= 2,560, so 19 flushes before refresh,
        // plus 1 final flush in refresh().
        assert_eq!(sink.spi.writes.len(), 19);
        for w in &sink.spi.writes {
            assert_eq!(w.len(), 2400);
        }

        block_on(sink.refresh()).unwrap();
        // refresh() flushes the final 2,400 B chunk, then sends 0x22, 0xF7, 0x20, 0x10, 0x03.
        assert_eq!(sink.spi.writes[19].len(), 2400);
        let total_pixel_bytes: usize = sink.spi.writes[..20].iter().map(Vec::len).sum();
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
        };
        block_on(sink.begin_frame(disp)).unwrap();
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
}
