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
                if buf[..n].windows(4).any(|w| w == b"DIAG") {
                    dump_diag();
                }
                if buf[..n].windows(5).any(|w| w == b"CLAIM") {
                    crate::app::CLAIM_WINDOW.open();
                    crate::usb_println!(
                        "sec2: claim mode opened ({}s) via USB console",
                        crate::app::CLAIM_WINDOW.remaining_s()
                    );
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
                #[cfg(feature = "thread")]
                feed_usb_thread_line(&buf[..n]);
            }
        }
    };
    select(detached, join3(usb_fut, tx_fut, rx_fut)).await;
    // Embassy requires disable after cancellation of run(), including mid-setup.
    usb.disable().await;
}

/// Dump read-only NVIC, RADIO, EGU0, and (when Thread is enabled) RTC2 + 802154
/// state to the USB console for post-mortem diagnosis without SWD.
fn dump_diag() {
    use cortex_m::peripheral::NVIC;
    use embassy_nrf::interrupt::InterruptExt;
    use embassy_nrf::{interrupt, pac};

    let nvic = unsafe { &*cortex_m::peripheral::NVIC::PTR };
    let iser0 = nvic.iser[0].read();
    let iser1 = nvic.iser[1].read();
    let ispr0 = nvic.ispr[0].read();
    let ispr1 = nvic.ispr[1].read();
    // `primask::read().is_active()` means interrupts are *enabled* (PRIMASK bit 0 == 0).
    let primask_masked = u8::from(cortex_m::register::primask::read().is_inactive());
    let basepri = cortex_m::register::basepri::read();
    crate::usb_println!(
        "diag: nvic iser={:#010x}/{:#010x} ispr={:#010x}/{:#010x} primask={} basepri={:#x}",
        iser0,
        iser1,
        ispr0,
        ispr1,
        primask_masked,
        basepri,
    );

    let prio = |irq: embassy_nrf::interrupt::Interrupt| -> u8 { irq.get_priority() as u8 };
    crate::usb_println!(
        "diag: prio radio={} swi0={} clk={} qspi={} rtc1={} rtc2={}",
        prio(interrupt::RADIO),
        prio(interrupt::EGU0_SWI0),
        prio(interrupt::CLOCK_POWER),
        prio(interrupt::QSPI),
        prio(interrupt::RTC1),
        prio(interrupt::RTC2),
    );

    let radio_state = pac::RADIO.state().read().state().to_bits();
    let radio_inten = pac::RADIO.intenset().read().0;
    let egu0 = pac::EGU0;
    let egu_inten = egu0.intenset().read().0;
    let egu_ev0 = egu0.events_triggered(0).read();
    let egu_ev1 = egu0.events_triggered(1).read();
    let egu_ev2 = egu0.events_triggered(2).read();
    let egu_ev3 = egu0.events_triggered(3).read();
    crate::usb_println!(
        "diag: radio state={} inten={:#x} egu0 inten={:#x} ev={},{},{},{}",
        radio_state,
        radio_inten,
        egu_inten,
        egu_ev0,
        egu_ev1,
        egu_ev2,
        egu_ev3,
    );
    crate::usb_println!("diag: {}", od_nrf::power::audit_idle_peripherals());

    #[cfg(feature = "thread")]
    {
        let rtc2 = pac::RTC2;
        let cnt = rtc2.counter().read().counter();
        let inten = rtc2.intenset().read().0;
        let cc0 = rtc2.cc(0).read().compare();
        let cc1 = rtc2.cc(1).read().compare();
        let ev0 = rtc2.events_compare(0).read();
        let ev1 = rtc2.events_compare(1).read();
        crate::usb_println!(
            "diag: rtc2 cnt={} inten={:#x} cc0={} cc1={} ev={},{}",
            cnt,
            inten,
            cc0,
            cc1,
            ev0,
            ev1,
        );
        let st = nrf_802154::rx_stats();
        crate::usb_println!(
            "diag: 802154 rx={} drop={} q={} busy={} rx_e={} tx_e={} tx_s={} tx_d={}",
            st.received,
            st.dropped,
            st.queue_len,
            st.status,
            st.rx_enter,
            st.tx_enter,
            st.tx_sched,
            st.tx_done,
        );
        let wd = nrf_802154::tx_watchdog_stats();
        crate::usb_println!(
            "diag: wdog={} ble_overlap={} cancel_busy={} rx_refused={}",
            wd.aborted,
            wd.ble_overlap,
            wd.cancel_busy,
            wd.rx_refused,
        );
    }
    let _ = NVIC::is_enabled(interrupt::EGU0_SWI0);
}

/// Line-buffered USB-serial bring-up parser for `THREAD <HEX_DATASET>\n` (`OD-137`).
/// Keeps the 544-byte line accumulator in static BSS rather than on the USB task stack.
#[cfg(feature = "thread")]
fn feed_usb_thread_line(chunk: &[u8]) {
    const MAX_LINE: usize = 544;
    struct LineAcc {
        buf: [u8; MAX_LINE],
        len: usize,
        overflow: bool,
    }
    static LINE_ACC: embassy_sync::blocking_mutex::Mutex<
        CriticalSectionRawMutex,
        core::cell::RefCell<LineAcc>,
    > = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(LineAcc {
        buf: [0; MAX_LINE],
        len: 0,
        overflow: false,
    }));

    for &b in chunk {
        if b == b'\r' || b == b'\n' {
            let mut decoded = [0u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN];
            let parsed_len = LINE_ACC.lock(|cell| {
                let mut acc = cell.borrow_mut();
                let res = if !acc.overflow && acc.len > 7 && &acc.buf[..7] == b"THREAD " {
                    match od_device_net::thread_config::parse_thread_dataset_hex(
                        &acc.buf[7..acc.len],
                        &mut decoded,
                    ) {
                        Ok(n) => Some(Ok(n)),
                        Err(e) => Some(Err(e)),
                    }
                } else {
                    None
                };
                acc.len = 0;
                acc.overflow = false;
                res
            });
            match parsed_len {
                Some(Ok(n)) => {
                    if crate::app::request_usb_thread_dataset(&decoded[..n]) {
                        crate::usb_println!("thread: queued {}B dataset from USB console", n);
                    }
                }
                Some(Err(err)) => {
                    crate::usb_println!("thread: invalid THREAD hex dataset: {:?}", err);
                }
                None => {}
            }
        } else {
            LINE_ACC.lock(|cell| {
                let mut acc = cell.borrow_mut();
                if acc.len < MAX_LINE {
                    let idx = acc.len;
                    acc.buf[idx] = b;
                    acc.len += 1;
                } else {
                    acc.overflow = true;
                }
            });
        }
    }
}
