//! Hardware-agnostic async EPD panel drivers (`embedded-hal-async`).

use embassy_time::{with_timeout, Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::{DisplayConfiguration, DisplaySink};

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpdError<S, P> {
    Spi(S),
    Pin(P),
    BusyTimeout,
}

/// Streaming zero-framebuffer `SSD1677` (`0x0027` `EP426_800x480`) display sink
/// over a shared async `embedded_hal_async::spi::SpiDevice` (works with ESP32 `SpiDma`
/// and nRF52 `Spim` EasyDMA).
pub struct Ssd1677Sink<SPI, DC, RST, BUSY> {
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
}

impl<SPI, DC, RST, BUSY, P> Ssd1677Sink<SPI, DC, RST, BUSY>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    pub fn new(spi: SPI, dc: DC, rst: RST, busy: BUSY) -> Self {
        Self { spi, dc, rst, busy }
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
}

impl<SPI, DC, RST, BUSY, P> DisplaySink for Ssd1677Sink<SPI, DC, RST, BUSY>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    type Error = EpdError<SPI::Error, P>;

    async fn begin_frame(&mut self, _display: DisplayConfiguration) -> Result<(), Self::Error> {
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
        self.dc.set_high().map_err(EpdError::Pin)?;
        self.spi.write(packed).await.map_err(EpdError::Spi)
    }

    async fn refresh(&mut self) -> Result<(), Self::Error> {
        self.send_cmd_data(0x22, &[0xF7]).await?;
        self.send_command(0x20).await?;
        let res = self.wait_busy_low().await;
        self.enter_deep_sleep().await;
        res
    }

    async fn abort(&mut self) {
        self.enter_deep_sleep().await;
    }
}
