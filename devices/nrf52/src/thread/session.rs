//! OpenThread IPv6 TCP session runner.

use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_time::{Duration, Instant, Timer};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::{DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig, RadioEnergyController};
use od_device_net::discovery::OPENDISPLAY_TCP_PORT;
use od_device_net::session::{serve_tcp_connection_with_energy, DEFAULT_TCP_IDLE_TIMEOUT_MS};
use od_proto::generated::wire_constants as wire;
use openthread::OpenThread;
use static_cell::StaticCell;

use super::{apply_sleepy_mode, THREAD_TCP_PIPE_LIMITS};

const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 640;
const THREAD_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

#[repr(align(4))]
struct ThreadServerBuffers {
    tcp_rx: [u8; TCP_RX_BUF_LEN],
    tcp_tx: [u8; TCP_TX_BUF_LEN],
    rx_buf: [u8; FRAME_RX_BUF_LEN],
    chunk_buf: [u8; CHUNK_BUF_LEN],
    config_scratch: [u8; 4096],
}

fn init_server_buffers() -> &'static mut ThreadServerBuffers {
    static SERVER_BUFS: StaticCell<ThreadServerBuffers> = StaticCell::new();
    let slot = SERVER_BUFS.uninit();
    // SAFETY: `ThreadServerBuffers` contains only `[u8; N]` arrays,
    // which are valid for all-zero bit patterns; zeroing in place keeps
    // ~14 KiB off `app::run`'s async future and stack frame.
    unsafe {
        slot.as_mut_ptr().write_bytes(0, 1);
        slot.assume_init_mut()
    }
}

pub(super) struct SessionLoopConfig<'a> {
    pub idle_ms: u16,
    pub active_ms: u16,
    pub ready_flag: Option<&'a AtomicBool>,
    pub sleep_lock: &'a od_device::power::SleepLock,
}

fn set_radio_sleepy(ot: &OpenThread<'_>, idle_ms: u16) {
    crate::app::TELEMETRY.set_ip_transfer_active(false);
    let allow_csl =
        !matches!(ot.device_role(), openthread::DeviceRole::Child) || ot.is_csl_supported();
    let _ = apply_sleepy_mode(ot, idle_ms, allow_csl);
}

fn set_radio_active(ot: &OpenThread<'_>, active_ms: u16) {
    crate::app::TELEMETRY.set_ip_transfer_active(true);
    let _ = ot.set_csl_period(0);
    let _ = ot.set_link_mode(true, false, false);
    let _ = ot.set_poll_period(u32::from(active_ms));
}

/// RAII wakelock that holds the Thread radio in high-energy active RX mode
/// while alive and unconditionally restores sleepy/CSL mode on drop.
#[must_use]
struct ThreadHighEnergyGuard<'a, 'ot> {
    ot: &'a OpenThread<'ot>,
    idle_ms: u16,
}

impl<'a, 'ot> ThreadHighEnergyGuard<'a, 'ot> {
    fn acquire(ot: &'a OpenThread<'ot>, active_ms: u16, idle_ms: u16) -> Self {
        set_radio_active(ot, active_ms);
        Self { ot, idle_ms }
    }
}

impl Drop for ThreadHighEnergyGuard<'_, '_> {
    fn drop(&mut self) {
        set_radio_sleepy(self.ot, self.idle_ms);
    }
}

struct ThreadRadioEnergy<'a, 'ot> {
    ot: &'a OpenThread<'ot>,
    active_ms: u16,
    idle_ms: u16,
    guard: Option<ThreadHighEnergyGuard<'a, 'ot>>,
}

impl<'a, 'ot> ThreadRadioEnergy<'a, 'ot> {
    const fn new(ot: &'a OpenThread<'ot>, active_ms: u16, idle_ms: u16) -> Self {
        Self {
            ot,
            active_ms,
            idle_ms,
            guard: None,
        }
    }
}

impl RadioEnergyController for ThreadRadioEnergy<'_, '_> {
    fn set_high_energy(&mut self, active: bool) {
        if active {
            if self.guard.is_none() {
                self.guard = Some(ThreadHighEnergyGuard::acquire(
                    self.ot,
                    self.active_ms,
                    self.idle_ms,
                ));
            }
        } else {
            self.guard = None;
        }
    }
}

/// Runs the OpenThread TCPv6 server loop.
pub(super) async fn run_session_loop<
    const CAPACITY: usize,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
>(
    ot: &OpenThread<'_>,
    stack: Stack<'_>,
    cfg: SessionLoopConfig<'_>,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
) -> ! {
    let bufs = init_server_buffers();
    let mut cadence = RadioCadence::new(RadioCadenceConfig {
        idle_poll_ms: u32::from(cfg.idle_ms),
        active_poll_ms: u32::from(cfg.active_ms),
        grace_ms: 2_000,
    });

    if cfg.ready_flag.is_some() {
        if embassy_time::with_timeout(THREAD_STARTUP_TIMEOUT, stack.wait_config_up())
            .await
            .is_err()
        {
            crate::usb_println!("thread: IPv6 startup timed out; rebooting for rollback");
            od_nrf::power::reboot();
        }
    } else {
        // Dual-mode BLE+Thread: never reboot BLE if the Thread border router is absent.
        stack.wait_config_up().await;
    }

    let mut ready_published = false;

    loop {
        let mut tcp_sock = TcpSocket::new(stack, &mut bufs.tcp_rx, &mut bufs.tcp_tx);
        tcp_sock.set_timeout(Some(Duration::from_secs(30)));
        tcp_sock.set_keep_alive(Some(Duration::from_secs(10)));

        // Poll TCP accept once before publishing trial readiness so immediate
        // embassy-net listen errors (`InvalidState` / `InvalidPort`) fail closed
        // instead of confirming a broken TCP listener (`T7`).
        let accept_res = {
            let mut accept_fut = core::pin::pin!(tcp_sock.accept(OPENDISPLAY_TCP_PORT));
            let immediate_accept =
                poll_fn(
                    |cx| match core::future::Future::poll(accept_fut.as_mut(), cx) {
                        core::task::Poll::Ready(res) => core::task::Poll::Ready(Some(res)),
                        core::task::Poll::Pending => core::task::Poll::Ready(None),
                    },
                )
                .await;
            if let Some(Err(err)) = immediate_accept {
                if !ready_published && cfg.ready_flag.is_some() {
                    crate::usb_println!("thread: tcp listen failed: {:?}; rebooting", err);
                    od_nrf::power::reboot();
                }
                Err(err)
            } else {
                if !ready_published && stack.config_v6().is_some() {
                    ready_published = true;
                    if let Some(flag) = cfg.ready_flag {
                        flag.store(true, Ordering::Release);
                    }
                }
                match immediate_accept {
                    Some(res) => res,
                    None => accept_fut.as_mut().await,
                }
            }
        };

        match accept_res {
            Ok(()) => {
                crate::usb_println!("thread: tcp accept");
                let Ok(sleep_guard) = cfg.sleep_lock.acquire_linear_no_deep_sleep() else {
                    tcp_sock.close();
                    Timer::after_millis(200).await;
                    continue;
                };
                let _ = device.set_pipe_limits(THREAD_TCP_PIPE_LIMITS);
                let mut radio_energy = ThreadRadioEnergy::new(ot, cfg.active_ms, cfg.idle_ms);
                let res = serve_tcp_connection_with_energy(
                    &mut tcp_sock,
                    device,
                    sink,
                    control,
                    ota_sink,
                    &mut cadence,
                    &mut radio_energy,
                    Some(DEFAULT_TCP_IDLE_TIMEOUT_MS),
                    &mut bufs.rx_buf,
                    &mut bufs.chunk_buf,
                    &mut bufs.config_scratch,
                    || Instant::now().as_millis(),
                    async |deadline_ms| Timer::at(Instant::from_millis(deadline_ms)).await,
                )
                .await;
                if res.is_err() {
                    defmt::warn!("thread: tcp session ended with error");
                }
                tcp_sock.close();
                drop(radio_energy);
                sleep_guard.release();
            }
            Err(err) => {
                defmt::warn!("thread: tcp accept err={:?}", err);
                Timer::after_millis(200).await;
            }
        }
    }
}
