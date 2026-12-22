//! OpenThread IPv6 TCP + UDPv6 + reliable telemetry push session runner.

use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::select::{select, select4, Either, Either4};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpEndpoint, Stack};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::discovery::OPENDISPLAY_TCP_PORT;
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{serve_tcp_connection, UdpSession, UdpStep, UDP_PEER_TIMEOUT_MS};
use od_device_net::telemetry_push::{
    decode_device_telemetry_control, encode_telemetry_subscribe, TelemetryDeviceControl,
    TelemetryPushConfig, TelemetryPushState, TELEMETRY_PUSH_FRAME_LEN, TELEMETRY_SUBSCRIBE_LEN,
};
use od_proto::generated::wire_constants as wire;
use openthread::OpenThread;
use static_cell::StaticCell;

use super::{THREAD_TCP_PIPE_LIMITS, THREAD_UDP_PIPE_LIMITS};

const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const UDP_RX_BUF_LEN: usize = 4096;
const UDP_TX_BUF_LEN: usize = 512;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 640;
const UDP_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const THREAD_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

#[repr(align(4))]
struct ThreadServerBuffers {
    tcp_rx: [u8; TCP_RX_BUF_LEN],
    tcp_tx: [u8; TCP_TX_BUF_LEN],
    udp_rx: [u8; UDP_RX_BUF_LEN],
    udp_tx: [u8; UDP_TX_BUF_LEN],
    rx_buf: [u8; FRAME_RX_BUF_LEN],
    chunk_buf: [u8; CHUNK_BUF_LEN],
    config_scratch: [u8; 4096],
}

fn init_server_buffers() -> &'static mut ThreadServerBuffers {
    static SERVER_BUFS: StaticCell<ThreadServerBuffers> = StaticCell::new();
    let slot = SERVER_BUFS.uninit();
    // SAFETY: `ThreadServerBuffers` contains only `[u8; N]` arrays,
    // which are valid for all-zero bit patterns; zeroing in place keeps
    // ~28 KiB off `app::run`'s async future and stack frame.
    unsafe {
        slot.as_mut_ptr().write_bytes(0, 1);
        slot.assume_init_mut()
    }
}

pub(super) struct SessionLoopConfig<'a> {
    pub idle_ms: u16,
    pub active_ms: u16,
    pub enable_udp: bool,
    pub ready_flag: Option<&'a AtomicBool>,
    pub udp_service_bound: &'a AtomicBool,
    pub srp_udp_bound_sig: &'a Signal<CriticalSectionRawMutex, ()>,
    pub device_mac: [u8; 6],
}

fn set_radio_sleepy(ot: &OpenThread<'_>, idle_ms: u16) {
    crate::app::TELEMETRY.set_ip_transfer_active(false);
    let _ = ot.set_link_mode(false, false, false);
    let _ = ot.set_poll_period(u32::from(idle_ms));
}

fn set_radio_active(ot: &OpenThread<'_>, active_ms: u16) {
    crate::app::TELEMETRY.set_ip_transfer_active(true);
    let _ = ot.set_link_mode(true, false, false);
    let _ = ot.set_poll_period(u32::from(active_ms));
}

/// Handles a telemetry control datagram (`Subscribe`, `Unsubscribe`, `Ack`).
/// Returns `true` if the datagram was consumed (not a normal OpenDisplay frame).
async fn try_handle_telemetry_control(
    ot: &OpenThread<'_>,
    udp_sock: &UdpSocket<'_>,
    peer: IpEndpoint,
    payload: &[u8],
    idle_ms: u16,
    udp_busy: bool,
    telemetry_push: &mut TelemetryPushState<IpEndpoint>,
) -> bool {
    match decode_device_telemetry_control(payload) {
        Ok(Some(TelemetryDeviceControl::Subscribe)) => {
            telemetry_push.set_subscriber(Some(peer));
            let mut ack = [0u8; TELEMETRY_SUBSCRIBE_LEN];
            if let Ok(n) = encode_telemetry_subscribe(true, &mut ack) {
                let _ = embassy_time::with_timeout(
                    UDP_SEND_TIMEOUT,
                    udp_sock.send_to(&ack[..n], peer),
                )
                .await;
            }
            true
        }
        Ok(Some(TelemetryDeviceControl::Unsubscribe)) => {
            telemetry_push.set_subscriber(None);
            let mut ack = [0u8; TELEMETRY_SUBSCRIBE_LEN];
            if let Ok(n) = encode_telemetry_subscribe(false, &mut ack) {
                let _ = embassy_time::with_timeout(
                    UDP_SEND_TIMEOUT,
                    udp_sock.send_to(&ack[..n], peer),
                )
                .await;
            }
            if !udp_busy {
                set_radio_sleepy(ot, idle_ms);
            }
            true
        }
        Ok(Some(TelemetryDeviceControl::Ack { seq })) => {
            if telemetry_push.on_ack(peer, seq) && !udp_busy {
                set_radio_sleepy(ot, idle_ms);
            }
            true
        }
        Err(_) => true,
        Ok(None) => false,
    }
}

/// Runs the OpenThread TCPv6 + UDPv6 + telemetry push server loop.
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
    let mut udp_rx_meta = [PacketMetadata::EMPTY; 8];
    let mut udp_tx_meta = [PacketMetadata::EMPTY; 4];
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

    let mut udp_sock = UdpSocket::new(
        stack,
        &mut udp_rx_meta,
        &mut bufs.udp_rx,
        &mut udp_tx_meta,
        &mut bufs.udp_tx,
    );
    let mut udp_bound = false;
    if cfg.enable_udp {
        match udp_sock.bind(OPENDISPLAY_TCP_PORT) {
            Ok(()) => {
                udp_bound = true;
                cfg.udp_service_bound.store(true, Ordering::Release);
                cfg.srp_udp_bound_sig.signal(());
            }
            Err(err) => {
                cfg.udp_service_bound.store(false, Ordering::Release);
                crate::usb_println!("thread: udp bind failed: {:?}", err);
                if cfg.ready_flag.is_some() {
                    od_nrf::power::reboot();
                }
            }
        }
    } else {
        cfg.udp_service_bound.store(false, Ordering::Release);
    }

    let mut ready_published = false;
    let mut udp_session: UdpSession<IpEndpoint> =
        UdpSession::new(UDP_PEER_TIMEOUT_MS, THREAD_UDP_PIPE_LIMITS);
    let mut udp_deadline: Option<Instant> = None;
    let mut telemetry_push: TelemetryPushState<IpEndpoint> =
        TelemetryPushState::new(TelemetryPushConfig::default());
    static UDP_CFG_WRITER: StaticCell<ConfigWriteReassembler> = StaticCell::new();
    let udp_cfg_writer = UDP_CFG_WRITER.init_with(ConfigWriteReassembler::new);

    loop {
        let mut tcp_sock = TcpSocket::new(stack, &mut bufs.tcp_rx, &mut bufs.tcp_tx);
        tcp_sock.set_timeout(Some(Duration::from_secs(30)));

        // Poll TCP accept once before publishing trial readiness so immediate
        // embassy-net listen errors (`InvalidState` / `InvalidPort`) fail closed
        // instead of confirming a broken TCP-only listener (`T7`).
        let event = {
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
                Either4::First(Err(err))
            } else {
                if !ready_published && stack.config_v6().is_some() {
                    ready_published = true;
                    if let Some(flag) = cfg.ready_flag {
                        flag.store(true, Ordering::Release);
                    }
                }
                let udp_recv_fut = async {
                    if udp_bound {
                        udp_sock.recv_from(&mut bufs.rx_buf).await
                    } else {
                        core::future::pending().await
                    }
                };
                let udp_timeout_fut = async {
                    match udp_deadline {
                        Some(deadline) => Timer::at(deadline).await,
                        None => core::future::pending().await,
                    }
                };
                let telemetry_fut = async {
                    if !udp_bound {
                        core::future::pending::<Either<bool, ()>>().await
                    } else {
                        let retry_fut = async {
                            match telemetry_push.next_deadline_ms() {
                                Some(due_ms) => Timer::at(Instant::from_millis(due_ms)).await,
                                None => core::future::pending().await,
                            }
                        };
                        select(crate::app::wait_telemetry_event(), retry_fut).await
                    }
                };
                let accept_res_fut = async {
                    match immediate_accept {
                        Some(res) => res,
                        None => accept_fut.as_mut().await,
                    }
                };
                select4(accept_res_fut, udp_recv_fut, udp_timeout_fut, telemetry_fut).await
            }
        };

        match event {
            Either4::First(Ok(())) => {
                let now = Instant::now().as_millis();
                if udp_session
                    .poll_expire(now, device, sink, control, ota_sink, udp_cfg_writer)
                    .await
                {
                    udp_deadline = None;
                    set_radio_sleepy(ot, cfg.idle_ms);
                }
                // Reject competing TCP accepts while a live UDP session owns
                // the device (`T3`) — never preempt active uploads/OTA/config writes.
                if udp_session.is_busy() {
                    crate::usb_println!("thread: tcp accept rejected (udp busy)");
                    tcp_sock.close();
                    continue;
                }
                crate::usb_println!("thread: tcp accept");
                udp_cfg_writer.reset();
                let _ = device.set_pipe_limits(THREAD_TCP_PIPE_LIMITS);
                set_radio_active(ot, cfg.active_ms);
                let res = serve_tcp_connection(
                    &mut tcp_sock,
                    device,
                    sink,
                    control,
                    ota_sink,
                    &mut cadence,
                    &mut bufs.rx_buf,
                    &mut bufs.chunk_buf,
                    &mut bufs.config_scratch,
                    || Instant::now().as_millis(),
                )
                .await;
                if res.is_err() {
                    defmt::warn!("thread: tcp session ended with error");
                }
                tcp_sock.close();
                set_radio_sleepy(ot, cfg.idle_ms);
            }
            Either4::First(Err(err)) => {
                defmt::warn!("thread: tcp accept err={:?}", err);
                Timer::after_millis(200).await;
            }
            Either4::Second(Ok((len, meta))) => {
                let now_inst = Instant::now();
                let now = now_inst.as_millis();
                let peer = meta.endpoint;
                if try_handle_telemetry_control(
                    ot,
                    &udp_sock,
                    peer,
                    &bufs.rx_buf[..len],
                    cfg.idle_ms,
                    udp_session.is_busy(),
                    &mut telemetry_push,
                )
                .await
                {
                    continue;
                }
                set_radio_active(ot, cfg.active_ms);
                let step = udp_session
                    .handle_datagram(
                        peer,
                        &bufs.rx_buf[..len],
                        now,
                        device,
                        sink,
                        control,
                        ota_sink,
                        udp_cfg_writer,
                        &mut cadence,
                        &mut bufs.chunk_buf,
                        &mut bufs.config_scratch,
                        || Instant::now().as_millis(),
                        async |reply| {
                            embassy_time::with_timeout(
                                UDP_SEND_TIMEOUT,
                                udp_sock.send_to(reply, peer),
                            )
                            .await
                            .map_err(|_| StreamFrameError::Io(()))?
                            .map_err(|_| StreamFrameError::Io(()))
                        },
                    )
                    .await;
                match step {
                    UdpStep::Busy => {
                        crate::app::TELEMETRY.set_ip_transfer_active(udp_session.is_busy());
                    }
                    UdpStep::Active => {
                        udp_deadline = Some(now_inst + Duration::from_millis(UDP_PEER_TIMEOUT_MS));
                    }
                    UdpStep::Idle => {
                        udp_deadline = None;
                        set_radio_sleepy(ot, cfg.idle_ms);
                    }
                    UdpStep::Reboot => {
                        Timer::after_millis(150).await;
                        control.reboot();
                    }
                }
            }
            Either4::Second(Err(_)) => Timer::after_millis(50).await,
            Either4::Third(()) => {
                udp_session
                    .expire_now(
                        Instant::now().as_millis(),
                        device,
                        sink,
                        control,
                        ota_sink,
                        udp_cfg_writer,
                    )
                    .await;
                udp_deadline = None;
                set_radio_sleepy(ot, cfg.idle_ms);
                defmt::warn!("thread: udp session expired, restored sleepy mode");
            }
            Either4::Fourth(ev) => {
                let now = Instant::now().as_millis();
                if let Either::First(button_edge) = ev {
                    let snap = crate::app::TELEMETRY.snapshot();
                    let msd = crate::app::current_msd_bytes().unwrap_or([0u8; 14]);
                    let _ = telemetry_push.on_telemetry_sample(
                        now,
                        button_edge,
                        snap.battery_mv,
                        snap.temperature_half_c as i8,
                        msd,
                    );
                }
                let mut push_buf = [0u8; TELEMETRY_PUSH_FRAME_LEN];
                if let Some((dst, n)) = telemetry_push.poll_tx(now, cfg.device_mac, &mut push_buf) {
                    let _ = ot.set_poll_period(u32::from(cfg.active_ms));
                    let _ = embassy_time::with_timeout(
                        UDP_SEND_TIMEOUT,
                        udp_sock.send_to(&push_buf[..n], dst),
                    )
                    .await;
                } else if !telemetry_push.has_in_flight() && !udp_session.is_busy() {
                    set_radio_sleepy(ot, cfg.idle_ms);
                }
            }
        }
    }
}
