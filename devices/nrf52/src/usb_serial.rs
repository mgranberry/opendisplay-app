//! Non-blocking USB CDC-ACM serial console for nRF52840.
//!
//! Uses `SoftwareVbusDetect` so it never conflicts with `nrf-mpsl`'s ownership of
//! `CLOCK_POWER`, and drops lines when no host terminal is attached so firmware
//! boot and BLE operation never block.

use core::fmt::Write as _;

use embassy_futures::join::join3;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::usb::Driver;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use embassy_usb::{Builder, Config};
use static_cell::StaticCell;

const LINE_CAP: usize = 220;
const QUEUE_DEPTH: usize = 16;

struct LogLine {
    buf: [u8; LINE_CAP],
    len: usize,
}

impl LogLine {
    const fn new() -> Self {
        Self {
            buf: [0; LINE_CAP],
            len: 0,
        }
    }
}

impl core::fmt::Write for LogLine {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let avail = LINE_CAP.saturating_sub(self.len);
        let n = bytes.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

static LOG_QUEUE: Channel<CriticalSectionRawMutex, LogLine, QUEUE_DEPTH> = Channel::new();

/// Enqueue a formatted line (CRLF-terminated) to the USB CDC-ACM console.
/// Never blocks; drops the line if the queue is full.
pub fn println(args: core::fmt::Arguments<'_>) {
    let mut line = LogLine::new();
    let _ = line.write_fmt(args);
    let _ = line.write_str("\r\n");
    let _ = LOG_QUEUE.try_send(line);
}

#[macro_export]
macro_rules! usb_println {
    ($($arg:tt)*) => {
        $crate::usb_serial::println(format_args!($($arg)*))
    };
}

/// Run the USB CDC-ACM device and drain queued log lines whenever a host terminal
/// is connected.
#[embassy_executor::task]
pub async fn usb_serial_task(driver: Driver<'static, &'static SoftwareVbusDetect>) -> ! {
    run_usb_serial(driver).await
}

pub async fn run_usb_serial(driver: Driver<'static, &'static SoftwareVbusDetect>) -> ! {
    let mut config = Config::new(0x2886, 0x0065);
    config.manufacturer = Some("OpenDisplay");
    config.product = Some("OD-nRF52 Console");
    config.serial_number = Some("ODNRF52");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
    static CDC_STATE: StaticCell<State<'static>> = StaticCell::new();

    let mut builder = Builder::new(
        driver,
        config,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 256]),
        &mut [],
        CONTROL_BUF.init([0; 64]),
    );
    let class = CdcAcmClass::new(&mut builder, CDC_STATE.init(State::new()), 64);
    let (mut tx, mut rx) = class.split();
    let mut usb = builder.build();

    let usb_fut = usb.run();
    let tx_fut = async {
        loop {
            tx.wait_connection().await;
            let _ = tx
                .write_packet(b"--- OD-nRF52 USB console ready ---\r\n")
                .await;
            loop {
                let line = LOG_QUEUE.receive().await;
                if !tx.dtr() {
                    // Wait for host reconnect before draining this line so nothing is lost.
                    tx.wait_connection().await;
                    let _ = tx
                        .write_packet(b"--- OD-nRF52 USB console ready ---\r\n")
                        .await;
                }
                let mut err = false;
                for chunk in line.buf[..line.len].chunks(64) {
                    if tx.write_packet(chunk).await.is_err() {
                        err = true;
                        break;
                    }
                }
                if err {
                    break;
                }
            }
        }
    };
    let rx_fut = async {
        let mut buf = [0u8; 64];
        loop {
            rx.wait_connection().await;
            if rx.line_coding().data_rate() == 1200 {
                od_nrf::power::enter_uf2_bootloader();
            }
            loop {
                match rx.read_packet(&mut buf).await {
                    Ok(n) => {
                        if rx.line_coding().data_rate() == 1200
                            || buf[..n].windows(4).any(|w| w == b"BOOT")
                        {
                            od_nrf::power::enter_uf2_bootloader();
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    };
    join3(usb_fut, tx_fut, rx_fut).await;
    unreachable!()
}
