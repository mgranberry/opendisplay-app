//! Non-blocking USB CDC-ACM serial console for nRF52840.
//!
//! Uses `SoftwareVbusDetect` so it never conflicts with `nrf-mpsl`'s ownership of
//! `CLOCK_POWER`, and drops lines when no host terminal is attached so firmware
//! boot and BLE operation never block.

use core::fmt::Write as _;

use embassy_futures::join::join3;
use embassy_futures::select::select;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::usb::Driver;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use embassy_usb::{Builder, Config};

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

/// Run one attachment. Rebuild endpoint and CDC state on each new connection.
/// The caller keeps the oscillator leased until the bus has been disabled.
pub async fn run_usb_serial(
    driver: Driver<'_, &SoftwareVbusDetect>,
    detached: impl core::future::Future<Output = ()>,
) {
    let mut config = Config::new(0x2886, 0x0065);
    config.manufacturer = Some("OpenDisplay");
    config.product = Some("OD-nRF52 Console");
    config.serial_number = Some("ODNRF52");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    let mut config_desc = [0; 256];
    let mut bos_desc = [0; 256];
    let mut control_buf = [0; 64];
    let mut state = State::new();

    let mut builder = Builder::new(
        driver,
        config,
        &mut config_desc,
        &mut bos_desc,
        &mut [],
        &mut control_buf,
    );
    let class = CdcAcmClass::new(&mut builder, &mut state, 64);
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
            while let Ok(n) = rx.read_packet(&mut buf).await {
                if rx.line_coding().data_rate() == 1200 || buf[..n].windows(4).any(|w| w == b"BOOT")
                {
                    od_nrf::power::enter_uf2_bootloader();
                }
                if buf[..n].windows(5).any(|w| w == b"RESET") {
                    od_nrf::power::reboot();
                }
                #[cfg(feature = "thread")]
                if buf[..n].windows(5).any(|w| w == b"STATS") {
                    let st = nrf_802154::rx_stats();
                    crate::usb_println!(
                        "802154: rx={} drop={} q={} busy={} rx_e={} tx_e={} tx_s={} tx_d={}",
                        st.received,
                        st.dropped,
                        st.queue_len,
                        st.status,
                        st.rx_enter,
                        st.tx_enter,
                        st.tx_sched,
                        st.tx_done,
                    );
                }
            }
        }
    };
    select(detached, join3(usb_fut, tx_fut, rx_fut)).await;
    // Embassy requires disable after cancellation of run(), including mid-setup.
    usb.disable().await;
}
