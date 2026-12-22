//! ESP32-C3 Wi-Fi STA (`esp-radio` + `embassy-net` DHCPv4) + mDNS discovery
//! (`_opendisplay._tcp.local`) bridging into [`od_device_net`] (`OD-158`).

use core::cell::Cell;
use core::net::Ipv4Addr;

use embassy_futures::join::join3;
use embassy_futures::select::{select3, select4, Either3, Either4};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{Config as NetConfig, IpEndpoint, StackResources};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config as WifiConfigMode, ControllerConfig, Interface,
    PowerSaveMode, WifiController,
};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::discovery::{NetDeviceIdentity, OPENDISPLAY_TCP_PORT};
use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
use od_device_net::framing::StreamFrameError;
use od_device_net::mdns::{
    encode_mdns_service_announcement, is_relevant_mdns_query, MDNS_MULTICAST_V4, MDNS_PORT,
};
use od_device_net::session::{
    serve_tcp_connection, UdpSession, UdpStep, DEFAULT_TCP_PIPE_LIMITS, UDP_PEER_TIMEOUT_MS,
};
pub use od_device_net::wifi_config::{extract_wifi_config, WifiCredentials};
use od_device_net::wifi_power::{WifiPowerConfig, WifiPowerPolicy, WifiPowerState};
use od_proto::generated::wire_constants as wire;
use static_cell::StaticCell;

const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const UDP_RX_BUF_LEN: usize = 2048;
const UDP_TX_BUF_LEN: usize = 512;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 256;
const MDNS_BUF_LEN: usize = 512;
const UDP_SEND_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run_wifi_server<
    const CAPACITY: usize,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
>(
    wifi_periph: esp_hal::peripherals::WIFI<'static>,
    creds: WifiCredentials,
    ble_mac: [u8; 6],
    display: DisplayConfiguration,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
) -> ! {
    let power_cfg = WifiPowerConfig::default();
    let mut controller = match WifiController::new(wifi_periph, ControllerConfig::default()) {
        Ok(c) => c,
        Err(err) => {
            esp_println::println!("wifi: controller init failed: {:?}", err);
            core::future::pending::<()>().await;
            unreachable!()
        }
    };
    let initial_usb = crate::app::TELEMETRY.snapshot().usb_powered;
    let _ = controller.set_power_saving(if initial_usb {
        PowerSaveMode::Minimum
    } else {
        PowerSaveMode::Maximum
    });

    let auth = if creds.password().is_empty() {
        AuthenticationMethodConfig::Open
    } else {
        match creds.password().try_into() {
            Ok(pw) => AuthenticationMethodConfig::WpaWpa2Personal(pw),
            Err(_) => {
                esp_println::println!("wifi: invalid password length");
                core::future::pending::<()>().await;
                unreachable!()
            }
        }
    };
    let Ok(ssid) = creds.ssid().try_into() else {
        esp_println::println!("wifi: invalid SSID length");
        core::future::pending::<()>().await;
        unreachable!()
    };
    let sta_cfg = StationConfig::default()
        .with_ssid(ssid)
        .with_authentication(auth)
        .with_listen_interval(power_cfg.listen_interval);
    if let Err(err) = controller.set_config(&WifiConfigMode::Station(sta_cfg)) {
        esp_println::println!("wifi: set_config failed: {:?}", err);
        core::future::pending::<()>().await;
        unreachable!()
    }

    let iface = Interface::station();
    let seed = u64::from_le_bytes([
        ble_mac[0], ble_mac[1], ble_mac[2], ble_mac[3], ble_mac[4], ble_mac[5], 0x58, 0x34,
    ]);
    static NET_RESOURCES: StaticCell<StackResources<5>> = StaticCell::new();
    let net_resources = NET_RESOURCES.init_with(StackResources::<5>::new);
    let (stack, mut net_runner) = embassy_net::new(
        iface,
        NetConfig::dhcpv4(Default::default()),
        net_resources,
        seed,
    );

    let identity = NetDeviceIdentity::from_mac(ble_mac);

    esp_println::println!(
        "wifi: starting STA ssid='{}' host={} inst={} port={}",
        creds.ssid(),
        identity.host(),
        identity.instance(),
        OPENDISPLAY_TCP_PORT
    );

    // Shared intra-task power-save coordination between `server_fut` (session
    // activity) and `conn_fut` (which owns `WifiController`).
    let session_active = Cell::new(false);
    let last_activity_ms = Cell::new(0u64);
    let power_notify: Signal<NoopRawMutex, ()> = Signal::new();
    let mark_activity = |active: bool| {
        session_active.set(active);
        crate::app::TELEMETRY.set_ip_transfer_active(active);
        last_activity_ms.set(Instant::now().as_millis());
        power_notify.signal(());
    };

    let conn_fut = async {
        // ESP32-C3 is Wi-Fi 4 (802.11b/g/n); Wi-Fi 6 Individual TWT is enabled
        // via `--features wifi-twt` on Wi-Fi 6 targets (ESP32-C5/C6).
        let hw_supports_twt = cfg!(feature = "wifi-twt");
        let mut policy = WifiPowerPolicy::new(power_cfg, hw_supports_twt);

        loop {
            match controller.connect_async().await {
                Ok(info) => {
                    esp_println::println!(
                        "wifi: connected (channel={}, heap_free={})",
                        info.channel,
                        esp_alloc::HEAP.free()
                    );
                    let mut applied_state: Option<WifiPowerState> = None;
                    let mut applied_tx_qdbm: Option<i8> = None;
                    let mut twt_active = false;

                    loop {
                        let now_ms = Instant::now().as_millis();
                        let act_ms = last_activity_ms.get();
                        if act_ms != 0 {
                            policy.on_activity(act_ms);
                        }
                        let usb = crate::app::TELEMETRY.snapshot().usb_powered;
                        let active = session_active.get();
                        let want_state = policy.target_state(usb, active, now_ms);
                        let want_tx = policy.target_tx_power_qdbm(usb);

                        if applied_tx_qdbm != Some(want_tx) {
                            let _ = controller.set_max_tx_power(want_tx);
                            applied_tx_qdbm = Some(want_tx);
                        }
                        if applied_state != Some(want_state) {
                            // Under concurrent BLE + Wi-Fi software coexistence,
                            // ESP-IDF/esp-radio requires at least `Minimum` modem sleep
                            // so the coex arbiter can time-share the 2.4 GHz radio cleanly.
                            let ps = match want_state {
                                WifiPowerState::HighPerformance | WifiPowerState::ModemSleepMin => {
                                    PowerSaveMode::Minimum
                                }
                                WifiPowerState::ModemSleepMax | WifiPowerState::TwtSleep => {
                                    PowerSaveMode::Maximum
                                }
                            };
                            if let Err(err) = controller.set_power_saving(ps) {
                                esp_println::println!(
                                    "wifi: set_power_saving({:?}) err={:?}",
                                    ps,
                                    err
                                );
                            }
                            let final_state = apply_twt_state(
                                &controller,
                                want_state,
                                policy.config().twt,
                                &mut twt_active,
                                &mut policy,
                            )
                            .await;
                            esp_println::println!(
                                "wifi: ps={} tx_qdbm={} usb={} listen={}",
                                final_state.as_str(),
                                want_tx,
                                usb,
                                power_cfg.listen_interval
                            );
                            applied_state = Some(final_state);
                        }

                        let grace_fut = async {
                            match policy.grace_remaining_ms(usb, active, now_ms) {
                                Some(rem) => Timer::after_millis(rem.max(50)).await,
                                None => core::future::pending().await,
                            }
                        };
                        match select3(
                            controller.wait_for_disconnect_async(),
                            select3(
                                power_notify.wait(),
                                crate::app::wait_wifi_power_changed(),
                                grace_fut,
                            ),
                            core::future::pending::<()>(),
                        )
                        .await
                        {
                            Either3::First(_) => {
                                policy.on_disconnected();
                                esp_println::println!("wifi: disconnected, retrying in 5s");
                                break;
                            }
                            Either3::Second(_) => {}
                            Either3::Third(()) => unreachable!(),
                        }
                    }
                }
                Err(err) => {
                    esp_println::println!("wifi: connect failed: {:?}, retrying in 5s", err);
                }
            }
            Timer::after_secs(5).await;
        }
    };

    let server_fut = async {
        #[repr(align(4))]
        struct WifiServerBuffers {
            tcp_rx: [u8; TCP_RX_BUF_LEN],
            tcp_tx: [u8; TCP_TX_BUF_LEN],
            udp_rx: [u8; UDP_RX_BUF_LEN],
            udp_tx: [u8; UDP_TX_BUF_LEN],
            rx_buf: [u8; FRAME_RX_BUF_LEN],
            chunk_buf: [u8; CHUNK_BUF_LEN],
            config_scratch: [u8; 4096],
            mdns_rx: [u8; MDNS_BUF_LEN],
            mdns_tx: [u8; MDNS_BUF_LEN],
        }
        static SERVER_BUFS: StaticCell<WifiServerBuffers> = StaticCell::new();
        let bufs = {
            let slot = SERVER_BUFS.uninit();
            // SAFETY: `WifiServerBuffers` contains only `[u8; N]` arrays, valid
            // for all-zero bit patterns; zeroing in place keeps ~15 KiB off stacks.
            unsafe {
                slot.as_mut_ptr().write_bytes(0, 1);
                slot.assume_init_mut()
            }
        };

        stack.wait_config_up().await;
        let mut last_ip: Option<Ipv4Addr> = None;
        if let Some(cfg) = stack.config_v4() {
            let ip = cfg.address.address();
            last_ip = Some(ip);
            esp_println::println!("wifi: ipv4={}", ip);
        }
        let _ = stack.join_multicast_group(Ipv4Addr::from(MDNS_MULTICAST_V4));

        let mut udp_rx_meta = [PacketMetadata::EMPTY; 8];
        let mut udp_tx_meta = [PacketMetadata::EMPTY; 4];
        let mut udp_sock = UdpSocket::new(
            stack,
            &mut udp_rx_meta,
            &mut bufs.udp_rx,
            &mut udp_tx_meta,
            &mut bufs.udp_tx,
        );
        let udp_bound = udp_sock.bind(OPENDISPLAY_TCP_PORT).is_ok();

        let mut mdns_rx_meta = [PacketMetadata::EMPTY; 4];
        let mut mdns_tx_meta = [PacketMetadata::EMPTY; 2];
        let mut mdns_sock = UdpSocket::new(
            stack,
            &mut mdns_rx_meta,
            &mut bufs.mdns_rx,
            &mut mdns_tx_meta,
            &mut bufs.mdns_tx,
        );
        let mdns_bound = mdns_sock.bind(MDNS_PORT).is_ok();
        let mdns_dest = IpEndpoint::new(Ipv4Addr::from(MDNS_MULTICAST_V4).into(), MDNS_PORT);

        let send_mdns = async |sock: &mut UdpSocket<'_>, pkt: &mut [u8], ip: Ipv4Addr| -> bool {
            let meta = identity.canonical_txt_metadata(display, crate::app::current_msd_bytes());
            let protos: &[&str] = if udp_bound {
                &["_tcp", "_udp"]
            } else {
                &["_tcp"]
            };
            let mut all_ok = true;
            for &proto in protos {
                match encode_mdns_service_announcement(
                    identity.host(),
                    identity.instance(),
                    proto,
                    ip.octets(),
                    OPENDISPLAY_TCP_PORT,
                    300,
                    &meta,
                    pkt,
                ) {
                    Ok(n) => {
                        // Bound multicast sends so a full mDNS TX queue cannot starve TCP accept,
                        // UDP session expiry, or idle power transitions (R4).
                        let sent = embassy_time::with_timeout(
                            Duration::from_millis(50),
                            sock.send_to(&pkt[..n], mdns_dest),
                        )
                        .await;
                        if !matches!(sent, Ok(Ok(()))) {
                            all_ok = false;
                        }
                    }
                    Err(_) => {
                        // Treat encoding failure as incomplete publication so dirty state
                        // is retained for retry rather than silently dropped (R8).
                        all_ok = false;
                    }
                }
            }
            all_ok
        };

        let mut mdns_sched = DiscoveryPublisherState::new(DiscoveryPolicy::mdns_default());
        mdns_sched.on_bind_state(mdns_bound && last_ip.is_some());
        if let Some(ip) = last_ip {
            if let Some(tok) = mdns_sched.begin_publish() {
                let ok = send_mdns(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip).await;
                let now_ms = Instant::now().as_millis();
                if ok {
                    mdns_sched.on_publish_ok(tok, now_ms);
                } else {
                    mdns_sched.on_publish_err(tok, now_ms);
                }
            }
        }

        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut udp_session: UdpSession<IpEndpoint> =
            UdpSession::new(UDP_PEER_TIMEOUT_MS, DEFAULT_TCP_PIPE_LIMITS);
        let mut udp_deadline: Option<Instant> = None;
        static UDP_CFG_WRITER: StaticCell<ConfigWriteReassembler> = StaticCell::new();
        let udp_cfg_writer = UDP_CFG_WRITER.init_with(ConfigWriteReassembler::new);

        loop {
            if let Some(cfg) = stack.config_v4() {
                let ip = cfg.address.address();
                if last_ip != Some(ip) {
                    last_ip = Some(ip);
                    esp_println::println!("wifi: ipv4={}", ip);
                    mdns_sched.on_bind_state(mdns_bound);
                    mdns_sched.on_endpoint_changed();
                    if let Some(tok) = mdns_sched.begin_publish() {
                        let ok =
                            send_mdns(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip).await;
                        let now_ms = Instant::now().as_millis();
                        if ok {
                            mdns_sched.on_publish_ok(tok, now_ms);
                        } else {
                            mdns_sched.on_publish_err(tok, now_ms);
                        }
                    }
                }
            } else if last_ip.take().is_some() {
                mdns_sched.on_bind_state(false);
            }

            let mut tcp_sock = TcpSocket::new(stack, &mut bufs.tcp_rx, &mut bufs.tcp_tx);
            tcp_sock.set_timeout(Some(Duration::from_secs(30)));

            let event = {
                let udp_recv_fut = async {
                    if udp_bound {
                        udp_sock.recv_from(&mut bufs.rx_buf).await
                    } else {
                        core::future::pending().await
                    }
                };
                let mdns_recv_fut = async {
                    if mdns_bound && !udp_cfg_writer.is_active() {
                        mdns_sock
                            .recv_from(&mut bufs.config_scratch[..MDNS_BUF_LEN])
                            .await
                    } else {
                        core::future::pending().await
                    }
                };
                let mdns_timer_fut = async {
                    // Deadlines are owned by `DiscoveryPublisherState` (`OD-160`, `R7`, `R8`).
                    match mdns_sched.next_deadline_ms() {
                        Some(due_ms) => Timer::at(Instant::from_millis(due_ms)).await,
                        None => core::future::pending::<()>().await,
                    }
                };
                let udp_timeout_fut = async {
                    match udp_deadline {
                        Some(deadline) => Timer::at(deadline).await,
                        None => core::future::pending().await,
                    }
                };

                select4(
                    tcp_sock.accept(OPENDISPLAY_TCP_PORT),
                    udp_recv_fut,
                    mdns_recv_fut,
                    select3(
                        mdns_timer_fut,
                        crate::app::wait_msd_changed(),
                        udp_timeout_fut,
                    ),
                )
                .await
            };

            match event {
                Either4::First(Ok(())) => {
                    let now = Instant::now().as_millis();
                    if udp_session
                        .poll_expire(now, device, sink, control, ota_sink, udp_cfg_writer)
                        .await
                    {
                        udp_deadline = None;
                    }
                    if udp_session.is_busy() {
                        esp_println::println!("wifi: tcp accept rejected (udp busy)");
                        tcp_sock.close();
                        continue;
                    }
                    esp_println::println!("wifi: tcp accept");
                    mark_activity(true);
                    udp_cfg_writer.reset();
                    let _ = device.set_pipe_limits(DEFAULT_TCP_PIPE_LIMITS);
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
                        esp_println::println!("wifi: tcp session ended with error");
                    }
                    tcp_sock.close();
                    mark_activity(false);
                }
                Either4::First(Err(err)) => {
                    esp_println::println!("wifi: tcp accept err={:?}", err);
                    Timer::after_millis(200).await;
                }
                Either4::Second(Ok((len, meta))) => {
                    let now_inst = Instant::now();
                    let now = now_inst.as_millis();
                    let peer = meta.endpoint;
                    mark_activity(true);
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
                            mark_activity(udp_session.is_busy());
                        }
                        UdpStep::Active => {
                            mark_activity(true);
                            udp_deadline =
                                Some(now_inst + Duration::from_millis(UDP_PEER_TIMEOUT_MS));
                        }
                        UdpStep::Idle => {
                            mark_activity(false);
                            udp_deadline = None;
                        }
                        UdpStep::Reboot => {
                            Timer::after_millis(150).await;
                            control.reboot();
                        }
                    }
                }
                Either4::Second(Err(_)) => {
                    Timer::after_millis(50).await;
                }
                Either4::Third(Ok((len, _meta))) => {
                    if let Some(ip) = last_ip {
                        if is_relevant_mdns_query(&bufs.config_scratch[..len], identity.host()) {
                            let _ = send_mdns(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
                                .await;
                        }
                    }
                }
                Either4::Third(Err(_)) => {}
                Either4::Fourth(Either3::First(())) => {
                    if let Some(ip) = last_ip {
                        if let Some(tok) = mdns_sched.begin_publish() {
                            let ok =
                                send_mdns(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
                                    .await;
                            let now_ms = Instant::now().as_millis();
                            if ok {
                                mdns_sched.on_publish_ok(tok, now_ms);
                            } else {
                                mdns_sched.on_publish_err(tok, now_ms);
                            }
                        }
                    }
                }
                Either4::Fourth(Either3::Second(())) => {
                    mdns_sched.mark_dirty();
                    let now_ms = Instant::now().as_millis();
                    if mdns_sched.should_publish(now_ms) {
                        if let Some(ip) = last_ip {
                            if let Some(tok) = mdns_sched.begin_publish() {
                                let ok =
                                    send_mdns(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
                                        .await;
                                let done_ms = Instant::now().as_millis();
                                if ok {
                                    mdns_sched.on_publish_ok(tok, done_ms);
                                } else {
                                    mdns_sched.on_publish_err(tok, done_ms);
                                }
                            }
                        }
                    }
                }
                Either4::Fourth(Either3::Third(())) => {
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
                    mark_activity(false);
                    udp_deadline = None;
                }
            }
        }
    };

    let _ = join3(conn_fut, net_runner.run(), server_fut).await;
    unreachable!()
}

/// Applies Wi-Fi 6 Individual TWT setup/teardown transitions on targets with
/// 802.11ax hardware (`esp_radio::wifi::twt`), falling back cleanly to
/// [`WifiPowerState::ModemSleepMax`] when the AP rejects TWT or on Wi-Fi 4 chips.
#[cfg(feature = "wifi-twt")]
async fn apply_twt_state(
    controller: &WifiController<'_>,
    want_state: WifiPowerState,
    twt: od_device_net::wifi_power::WifiTwtParams,
    twt_active: &mut bool,
    policy: &mut WifiPowerPolicy,
) -> WifiPowerState {
    use esp_hal::time::Duration as HalDuration;
    use esp_radio::wifi::twt::{FlowTarget, FlowType, ITwtConfig, SetupCommand};

    match want_state {
        WifiPowerState::TwtSleep => {
            if !*twt_active {
                let mut cfg = ITwtConfig::default()
                    .with_setup_cmd(SetupCommand::Request)
                    .with_trigger_enabled(twt.trigger_enabled)
                    .with_flow_type(if twt.unannounced {
                        FlowType::Unannounced
                    } else {
                        FlowType::Announced
                    })
                    .with_wake_interval(HalDuration::from_millis(u64::from(twt.wake_interval_ms)))
                    .with_min_wake_duration(HalDuration::from_millis(u64::from(
                        twt.min_wake_duration_ms,
                    )));
                match controller.itwt_setup(cfg).await {
                    Ok(_) => {
                        *twt_active = true;
                        WifiPowerState::TwtSleep
                    }
                    Err(_) => {
                        policy.on_twt_rejected();
                        WifiPowerState::ModemSleepMax
                    }
                }
            } else {
                WifiPowerState::TwtSleep
            }
        }
        other => {
            if *twt_active {
                let _ = controller.itwt_teardown(FlowTarget::All).await;
                *twt_active = false;
            }
            other
        }
    }
}

#[cfg(not(feature = "wifi-twt"))]
async fn apply_twt_state(
    _controller: &WifiController<'_>,
    want_state: WifiPowerState,
    _twt: od_device_net::wifi_power::WifiTwtParams,
    _twt_active: &mut bool,
    _policy: &mut WifiPowerPolicy,
) -> WifiPowerState {
    want_state
}
