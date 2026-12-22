//! nRF52840 OpenThread (`embassy-net` IPv6 TCP + UDPv6 + SRP discovery + SED cadence)
//! adapter bridging `openthread` + `nrf-802154` into [`od_device_net`].

use core::future::poll_fn;
use core::net::Ipv6Addr;

use embassy_futures::join::join4;
use embassy_futures::select::{select, select3, select4, Either, Either3, Either4};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{
    Config as NetConfig, ConfigV6, IpEndpoint, Ipv6Cidr, StackResources, StaticConfigV6,
};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, PipeLimits, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::discovery::{FormattedTxt, NetDeviceIdentity, OPENDISPLAY_TCP_PORT};
use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{
    serve_tcp_connection, UdpSession, UdpStep, DEFAULT_TCP_PIPE_LIMITS, UDP_PEER_TIMEOUT_MS,
};
use od_device_net::telemetry_push::{
    decode_device_telemetry_control, encode_telemetry_subscribe, TelemetryDeviceControl,
    TelemetryPushConfig, TelemetryPushState, TELEMETRY_PUSH_FRAME_LEN, TELEMETRY_SUBSCRIBE_LEN,
};
use od_device_net::thread_config::ThreadDatasetTlv;
use od_proto::config::{decode_config, FlexFraming, TlvView};
use od_proto::generated::wire_constants as wire;
use openthread::enet::{EnetDriverState, EnetLinkState};
use openthread::{
    OpenThread, OtResources, OtSrpResources, Radio as _, RamSettings, RamSettingsChange,
    SettingsKey, SharedRamSettings, SrpConf, SrpService,
};
use openthread_driver_nrf::NrfRadio;
use rand_chacha::rand_core::SeedableRng as _;
use rand_chacha::ChaCha12Rng;
use static_cell::StaticCell;

// Minimal C string shims required by OpenThread (`uri_paths.cpp`) and mbedTLS
// (`pem.c`) on bare-metal `thumbv7em-none-eabihf` without newlib.
#[no_mangle]
pub unsafe extern "C" fn strcmp(mut s1: *const u8, mut s2: *const u8) -> i32 {
    loop {
        let a = *s1;
        let b = *s2;
        if a != b || a == 0 {
            return i32::from(a) - i32::from(b);
        }
        s1 = s1.add(1);
        s2 = s2.add(1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strstr(mut haystack: *const u8, needle: *const u8) -> *const u8 {
    if *needle == 0 {
        return haystack;
    }
    while *haystack != 0 {
        let mut h = haystack;
        let mut n = needle;
        while *n != 0 && *h == *n {
            h = h.add(1);
            n = n.add(1);
        }
        if *n == 0 {
            return haystack;
        }
        haystack = haystack.add(1);
    }
    core::ptr::null()
}

const ENET_MTU: usize = 1280;
const ENET_RX_BUFS: usize = 4;
const ENET_TX_BUFS: usize = 4;
const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const UDP_RX_BUF_LEN: usize = 4096;
const UDP_TX_BUF_LEN: usize = 512;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 640;
const RAM_SETTINGS_LEN: usize = 512;
/// Pipe negotiation ceilings tuned for Thread TCPv6 (`TCP_RX_BUF_LEN = 4096`).
const THREAD_TCP_PIPE_LIMITS: PipeLimits = DEFAULT_TCP_PIPE_LIMITS;

/// Pipe negotiation ceilings tuned for Thread UDPv6 (`UDP_RX_BUF_LEN = 4096`, `udp_rx_meta = 8`):
/// allows sweeping up to 6 802.15.4 / 6LoWPAN fragments (~552–560 B) while keeping BLE at 244 B.
const THREAD_UDP_PIPE_LIMITS: PipeLimits = PipeLimits {
    max_window: 6,
    max_ack_every: 3,
    max_frame: od_proto::pipe::PIPE_MAX_FRAME_IP,
};

/// Extracts the private-use `0xF0` Thread dataset & radio mode TLV from a
/// validated Flex configuration blob, if present.
pub fn extract_thread_config(flex_blob: &[u8]) -> Option<ThreadDatasetTlv<'_>> {
    let packets = decode_config(flex_blob).ok()?;
    TlvView::<FlexFraming>::new(packets)
        .get::<ThreadDatasetTlv<'_>>()
        .ok()
        .flatten()
}

/// Derives a stable, locally-administered unicast IEEE EUI-64 from nRF52840
/// factory `FICR.DEVICEID`.
pub fn device_ieee_eui64() -> [u8; 8] {
    let ficr = embassy_nrf::pac::FICR;
    let lo = ficr.deviceid(0).read().to_le_bytes();
    let hi = ficr.deviceid(1).read().to_le_bytes();
    let mut eui = [hi[3], hi[2], hi[1], hi[0], lo[3], lo[2], lo[1], lo[0]];
    eui[0] = (eui[0] | 0x02) & !0x01;
    eui
}

pub struct ThreadServerConfig<'a> {
    pub dataset: &'a [u8],
    pub idle_poll_ms: u16,
    pub active_poll_ms: u16,
    pub display: DisplayConfiguration,
    /// When `false`, skips binding UDPv6 and advertising `_opendisplay._udp` (`T8`).
    pub enable_udp: bool,
    /// Optional local transport readiness signal set once radio init, OpenThread
    /// startup, dataset apply, and socket bind succeed (without requiring an
    /// external border router) so Thread-only trial confirmation can proceed (`T7`).
    pub ready_flag: Option<&'a core::sync::atomic::AtomicBool>,
}

fn should_persist_ot_key(key: u16) -> bool {
    key == SettingsKey::SrpEcdsaKey as u16 || key == SettingsKey::KeySlaacIidSecretKey as u16
}

fn load_persisted_entries<T: FnMut(RamSettingsChange) -> bool>(
    settings: &mut RamSettings<'_, T>,
    blob: &[u8],
) -> usize {
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos + 4 <= blob.len() {
        let key = u16::from_le_bytes([blob[pos], blob[pos + 1]]);
        let vlen = usize::from(u16::from_le_bytes([blob[pos + 2], blob[pos + 3]]));
        pos += 4;
        if pos + vlen > blob.len() {
            break;
        }
        if should_persist_ot_key(key) && settings.add(key, &blob[pos..pos + vlen]).is_ok() {
            count += 1;
        }
        pos += vlen;
    }
    count
}

fn serialize_persisted_entries<T: FnMut(RamSettingsChange) -> bool>(
    settings: &RamSettings<'_, T>,
    out: &mut [u8],
) -> usize {
    let mut pos = 0usize;
    for (key, val) in settings.iter() {
        if !should_persist_ot_key(key) {
            continue;
        }
        let needed = 4 + val.len();
        if pos + needed > out.len() {
            break;
        }
        out[pos..pos + 2].copy_from_slice(&key.to_le_bytes());
        out[pos + 2..pos + 4].copy_from_slice(&(val.len() as u16).to_le_bytes());
        out[pos + 4..pos + needed].copy_from_slice(val);
        pos += needed;
    }
    pos
}

/// Runs OpenThread (SED) + SRP registration (`_opendisplay._tcp` & `_opendisplay._udp`)
/// + `embassy-net` IPv6 TCP & UDPv6 servers feeding [`od_device_net`].
pub async fn run_thread_server<
    const CAPACITY: usize,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
>(
    radio: nrf_802154::Radio<'static>,
    rng_seed: [u8; 32],
    cfg: ThreadServerConfig<'_>,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
) -> ! {
    async fn fail_startup(trial_mode: bool) -> ! {
        if trial_mode {
            od_nrf::power::reboot();
        }
        // Dual-mode BLE+Thread: park Thread rather than boot-looping BLE recovery (`T7`).
        core::future::pending::<()>().await;
        unreachable!()
    }
    let trial_mode = cfg.ready_flag.is_some();

    let mut ot_radio = NrfRadio::new(radio);
    let radio_caps = match ot_radio.init().await {
        Ok(caps) => caps,
        Err(err) => {
            crate::usb_println!("thread: radio init failed: {:?}", err);
            fail_startup(trial_mode).await;
        }
    };
    let eui64 = device_ieee_eui64();

    let mut rng = ChaCha12Rng::from_seed(rng_seed);
    struct ThreadSettingsBuffers {
        settings_buf: [u8; RAM_SETTINGS_LEN],
        scratch: [u8; RAM_SETTINGS_LEN],
        last_saved: [u8; RAM_SETTINGS_LEN],
    }
    static SETTINGS_BUFS: StaticCell<ThreadSettingsBuffers> = StaticCell::new();
    let sbufs = {
        let slot = SETTINGS_BUFS.uninit();
        // SAFETY: `ThreadSettingsBuffers` contains only `[u8; N]` arrays,
        // valid for all-zero bit patterns; zeroing in place keeps 1.5 KiB off
        // `run_thread_server`'s future and stack frame (`OD-156`).
        unsafe {
            slot.as_mut_ptr().write_bytes(0, 1);
            slot.assume_init_mut()
        }
    };
    let mut ram_settings = RamSettings::new_with_signal_change(&mut sbufs.settings_buf, |change| {
        let key = match change {
            RamSettingsChange::Added { key, .. } | RamSettingsChange::Removed { key, .. } => key,
            RamSettingsChange::Clear => return true,
        };
        should_persist_ot_key(key)
    });

    // Reload persisted SRP ECDSA key & SLAAC IID secret so IPv6 + SRP survive reboots.
    let loaded_len = crate::ota::load_ot_settings(&mut sbufs.scratch).await;
    let loaded_keys = if loaded_len > 0 {
        load_persisted_entries(&mut ram_settings, &sbufs.scratch[..loaded_len])
    } else {
        0
    };
    crate::usb_println!(
        "thread: loaded {} persisted OT keys ({}B)",
        loaded_keys,
        loaded_len
    );

    // Snapshot the restored baseline *before* handing mutable settings to
    // OpenThread so any key added or removed before the first persistence poll
    // is never mistaken for already-persisted data (`T9`).
    let initial_saved_len = serialize_persisted_entries(&ram_settings, &mut sbufs.last_saved);

    let shared_settings = SharedRamSettings::<NoopRawMutex, _>::new(ram_settings);
    let mut settings_ref = &shared_settings;
    static OT_RESOURCES: StaticCell<OtResources> = StaticCell::new();
    let ot_resources = OT_RESOURCES.init_with(OtResources::new);
    static SRP_RESOURCES: StaticCell<OtSrpResources<2, 640>> = StaticCell::new();
    let srp_resources = SRP_RESOURCES.init_with(OtSrpResources::<2, 640>::new);
    static ENET_STATE: StaticCell<EnetDriverState<ENET_MTU, ENET_RX_BUFS, ENET_TX_BUFS>> =
        StaticCell::new();
    let enet_state = ENET_STATE.init_with(EnetDriverState::new);

    let ot = match OpenThread::new_with_srp(
        eui64,
        &radio_caps,
        &mut rng,
        &mut settings_ref,
        ot_resources,
        srp_resources,
    ) {
        Ok(ot) => ot,
        Err(err) => {
            crate::usb_println!("thread: OpenThread init failed: {:?}", err);
            fail_startup(trial_mode).await;
        }
    };

    if let Err(err) = ot.set_active_dataset_tlv(cfg.dataset) {
        crate::usb_println!("thread: set_active_dataset_tlv failed: {:?}", err);
        fail_startup(trial_mode).await;
    }

    let idle_ms = cfg.idle_poll_ms.max(100);
    let active_ms = cfg.active_poll_ms.clamp(10, idle_ms);
    let _ = ot.set_link_mode(false, false, false);
    let _ = ot.set_poll_period(u32::from(idle_ms));
    if let Err(err) = ot.enable_ipv6(true) {
        crate::usb_println!("thread: enable_ipv6 failed: {:?}", err);
        fail_startup(trial_mode).await;
    }
    if let Err(err) = ot.enable_thread(true) {
        crate::usb_println!("thread: enable_thread failed: {:?}", err);
        fail_startup(trial_mode).await;
    }

    // Configure SRP client so border routers advertise both TCP and UDP over mDNS.
    // Derive unique per-device host/instance names from the advertised BLE MAC so
    // multiple Thread displays on the same mesh never collide on SRP key leases.
    let ble_addr = od_nrf::ble::ficr_static_random_address();
    let identity = NetDeviceIdentity::from_ble_random_address_le(ble_addr);
    let _ = ot.srp_autostart();

    let udp_service_bound = core::sync::atomic::AtomicBool::new(false);
    let srp_udp_bound_sig: embassy_sync::signal::Signal<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        (),
    > = embassy_sync::signal::Signal::new();
    let register_srp = |refresh: bool| -> bool {
        if refresh {
            let _ = ot.srp_remove_all(true);
        }
        // `srp_remove_all(true)` calls `otSrpClientClearHostAndServices` and resets
        // `srp.conf_taken = false`, wiping hostname and auto-host-address config;
        // always (re-)apply `SrpConf` before adding services so refreshes publish.
        let mut srp_conf = SrpConf::new();
        srp_conf.host_name = identity.host();
        if let Err(err) = ot.srp_set_conf(&srp_conf) {
            defmt::warn!("thread: srp_set_conf failed: {:?}", err);
            return false;
        }
        let meta = identity.canonical_txt_metadata(cfg.display, crate::app::current_msd_bytes());
        let formatted = FormattedTxt::from_metadata(&meta);
        let mut pairs = [("", &[][..]); 11];
        let count = formatted.entries(&mut pairs);
        let services: &[&str] = if udp_service_bound.load(core::sync::atomic::Ordering::Acquire) {
            &["_opendisplay._tcp", "_opendisplay._udp"]
        } else {
            &["_opendisplay._tcp"]
        };
        let mut ok = true;
        for &svc_name in services {
            if let Err(err) = ot.srp_add_service(&SrpService {
                name: svc_name,
                instance_name: identity.instance(),
                subtype_labels: core::iter::empty(),
                txt_entries: pairs[..count].iter().copied(),
                port: OPENDISPLAY_TCP_PORT,
                priority: 0,
                weight: 0,
                lease_secs: 0,
                key_lease_secs: 0,
            }) {
                ok = false;
                defmt::warn!("thread: srp_add_service {} failed: {:?}", svc_name, err);
            }
        }
        ok
    };
    let initial_srp_ok = register_srp(false);

    let (state_runner, mut enet_runner, enet_driver) =
        openthread::enet::new(ot.clone(), enet_state);

    let net_seed = u64::from_le_bytes([
        rng_seed[0],
        rng_seed[1],
        rng_seed[2],
        rng_seed[3],
        rng_seed[4],
        rng_seed[5],
        rng_seed[6],
        rng_seed[7],
    ]);
    static NET_RESOURCES: StaticCell<StackResources<4>> = StaticCell::new();
    let net_resources = NET_RESOURCES.init_with(StackResources::<4>::new);
    let (stack, mut net_runner) =
        embassy_net::new(enet_driver, NetConfig::default(), net_resources, net_seed);

    crate::usb_println!(
        "thread: started SED host={} inst={} port={} idle={}ms active={}ms",
        identity.host(),
        identity.instance(),
        OPENDISPLAY_TCP_PORT,
        idle_ms,
        active_ms
    );

    let settings_persist_fut = async {
        use od_device_net::thread_config::OtSettingsSaveResult;
        const SETTINGS_RETRY_SECS: u64 = 5;
        let snap = &mut sbufs.scratch;
        let last_saved = &mut sbufs.last_saved;
        let mut last_saved_len: Option<usize> = Some(initial_saved_len);
        let mut warned_unsupported = false;
        let mut retry_pending = false;
        loop {
            if retry_pending {
                Timer::after_secs(SETTINGS_RETRY_SECS).await;
            } else {
                poll_fn(|cx| shared_settings.poll_changed(cx)).await;
            }
            // Always persist (including n == 0) so deleting the final tracked
            // OpenThread key writes an explicit empty record (`T9`), while
            // skipping redundant clean-boot rewrites of identical contents.
            let n = shared_settings.with(|s| serialize_persisted_entries(s, snap));
            if !retry_pending && last_saved_len == Some(n) && snap[..n] == last_saved[..n] {
                continue;
            }
            match crate::ota::save_ot_settings(&snap[..n]).await {
                OtSettingsSaveResult::Saved => {
                    retry_pending = false;
                    last_saved[..n].copy_from_slice(&snap[..n]);
                    last_saved_len = Some(n);
                    crate::usb_println!("thread: persisted OT keys ({}B)", n);
                }
                OtSettingsSaveResult::Unsupported => {
                    retry_pending = false;
                    if !warned_unsupported {
                        warned_unsupported = true;
                        crate::usb_println!("thread: OT settings persistence unsupported");
                    }
                }
                OtSettingsSaveResult::Failed => {
                    retry_pending = true;
                    crate::usb_println!("thread: OT settings save failed ({}B), retrying", n);
                }
            }
        }
    };

    let ot_addr_fut = async {
        let mut last_addr: Option<Ipv6Addr> = None;
        let mut last_role = None;
        let mut srp_sched = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
        srp_sched.seed_initial_result(initial_srp_ok, Instant::now().as_millis());
        loop {
            let role = ot.device_role();
            let ml_prefix = ot.mesh_local_prefix();
            let mut omr: Option<(Ipv6Addr, u8)> = None;
            let mut mesh_local: Option<(Ipv6Addr, u8)> = None;
            let _ = ot.ipv6_addrs(|entry| {
                if let Some((addr, prefix)) = entry {
                    let octets = addr.octets();
                    let is_link_local = octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80;
                    if !is_link_local {
                        if octets[..8] != ml_prefix {
                            if omr.is_none() {
                                omr = Some((addr, prefix));
                            }
                        } else if mesh_local.is_none() {
                            mesh_local = Some((addr, prefix));
                        }
                    }
                }
                Ok(())
            });
            if let Some((addr, prefix)) = omr.or(mesh_local) {
                if last_addr != Some(addr) {
                    let addr_changed_while_up = last_addr.is_some();
                    last_addr = Some(addr);
                    last_role = Some(role);
                    stack.set_config_v6(ConfigV6::Static(StaticConfigV6 {
                        address: Ipv6Cidr::new(addr, prefix),
                        gateway: None,
                        dns_servers: heapless::Vec::new(),
                    }));
                    state_runner.set_link_state(EnetLinkState::Up);
                    srp_sched.on_bind_state(true);
                    if addr_changed_while_up {
                        srp_sched.on_endpoint_changed();
                    }
                    defmt::info!("thread: ipv6 up role={:?}", role);
                    crate::usb_println!(
                        "thread: ipv6={}/{} role={:?} omr={}",
                        addr,
                        prefix,
                        role,
                        omr.is_some()
                    );
                } else if last_role != Some(role) {
                    last_role = Some(role);
                    crate::usb_println!("thread: role={:?}", role);
                }
            } else {
                if last_addr.take().is_some() {
                    state_runner.set_link_state(EnetLinkState::Down);
                    srp_sched.on_bind_state(false);
                    crate::usb_println!("thread: ipv6 lost role={:?}", role);
                }
                if last_role != Some(role) {
                    last_role = Some(role);
                    crate::usb_println!("thread: role={:?}", role);
                }
            }
            // Deadlines, 30s retry floor, and no-address sleep are owned by
            // `DiscoveryPublisherState` (`OD-160`, `T4`).
            let srp_timer_fut = async {
                match srp_sched.next_deadline_ms() {
                    Some(due_ms) => Timer::at(Instant::from_millis(due_ms)).await,
                    None => core::future::pending().await,
                }
            };
            match select3(
                ot.wait_changed(),
                srp_timer_fut,
                embassy_futures::select::select(
                    crate::app::wait_msd_changed(),
                    srp_udp_bound_sig.wait(),
                ),
            )
            .await
            {
                Either3::First(()) => {}
                Either3::Second(()) => {
                    if let Some(tok) = srp_sched.begin_publish() {
                        let ok = register_srp(true);
                        let now_ms = Instant::now().as_millis();
                        if ok {
                            srp_sched.on_publish_ok(tok, now_ms);
                        } else {
                            srp_sched.on_publish_err(tok, now_ms);
                        }
                    }
                }
                Either3::Third(embassy_futures::select::Either::Second(())) => {
                    // UDP socket just became bound: republish SRP immediately so
                    // `_opendisplay._udp` does not lag until the 240s refresh (R5).
                    srp_sched.on_endpoint_changed();
                    if let Some(tok) = srp_sched.begin_publish() {
                        let ok = register_srp(true);
                        let now_ms = Instant::now().as_millis();
                        if ok {
                            srp_sched.on_publish_ok(tok, now_ms);
                        } else {
                            srp_sched.on_publish_err(tok, now_ms);
                        }
                    }
                }
                Either3::Third(embassy_futures::select::Either::First(())) => {
                    srp_sched.mark_dirty();
                    let now_ms = Instant::now().as_millis();
                    if srp_sched.should_publish(now_ms) {
                        if let Some(tok) = srp_sched.begin_publish() {
                            let ok = register_srp(true);
                            let done_ms = Instant::now().as_millis();
                            if ok {
                                srp_sched.on_publish_ok(tok, done_ms);
                            } else {
                                srp_sched.on_publish_err(tok, done_ms);
                            }
                        }
                    }
                }
            }
        }
    };

    let server_fut = async {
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
        static SERVER_BUFS: StaticCell<ThreadServerBuffers> = StaticCell::new();
        let bufs = {
            let slot = SERVER_BUFS.uninit();
            // SAFETY: `ThreadServerBuffers` contains only `[u8; N]` arrays,
            // which are valid for all-zero bit patterns; zeroing in place keeps
            // ~28 KiB off `app::run`'s async future and stack frame.
            unsafe {
                slot.as_mut_ptr().write_bytes(0, 1);
                slot.assume_init_mut()
            }
        };
        let mut udp_rx_meta = [PacketMetadata::EMPTY; 8];
        let mut udp_tx_meta = [PacketMetadata::EMPTY; 4];
        let mut cadence = RadioCadence::new(RadioCadenceConfig {
            idle_poll_ms: u32::from(idle_ms),
            active_poll_ms: u32::from(active_ms),
            grace_ms: 2_000,
        });

        const UDP_SEND_TIMEOUT: Duration = Duration::from_secs(2);
        const THREAD_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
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
                    udp_service_bound.store(true, core::sync::atomic::Ordering::Release);
                    srp_udp_bound_sig.signal(());
                }
                Err(err) => {
                    udp_service_bound.store(false, core::sync::atomic::Ordering::Release);
                    crate::usb_println!("thread: udp bind failed: {:?}", err);
                    if cfg.ready_flag.is_some() {
                        od_nrf::power::reboot();
                    }
                }
            }
        } else {
            udp_service_bound.store(false, core::sync::atomic::Ordering::Release);
        }
        let mut ready_published = false;

        let mut udp_session: UdpSession<IpEndpoint> =
            UdpSession::new(UDP_PEER_TIMEOUT_MS, THREAD_UDP_PIPE_LIMITS);
        let mut udp_deadline: Option<Instant> = None;
        let mut telemetry_push: TelemetryPushState<IpEndpoint> =
            TelemetryPushState::new(TelemetryPushConfig::default());
        let device_mac = [
            ble_addr[5],
            ble_addr[4],
            ble_addr[3],
            ble_addr[2],
            ble_addr[1],
            ble_addr[0],
        ];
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
                            flag.store(true, core::sync::atomic::Ordering::Release);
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
                        let _ = ot.set_link_mode(false, false, false);
                        let _ = ot.set_poll_period(u32::from(idle_ms));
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
                    let _ = ot.set_link_mode(true, false, false);
                    let _ = ot.set_poll_period(u32::from(active_ms));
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
                    let _ = ot.set_link_mode(false, false, false);
                    let _ = ot.set_poll_period(u32::from(idle_ms));
                }
                Either4::First(Err(err)) => {
                    defmt::warn!("thread: tcp accept err={:?}", err);
                    Timer::after_millis(200).await;
                }
                Either4::Second(Ok((len, meta))) => {
                    let now_inst = Instant::now();
                    let now = now_inst.as_millis();
                    let peer = meta.endpoint;
                    match decode_device_telemetry_control(&bufs.rx_buf[..len]) {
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
                            continue;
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
                            if !udp_session.is_busy() {
                                let _ = ot.set_link_mode(false, false, false);
                                let _ = ot.set_poll_period(u32::from(idle_ms));
                            }
                            continue;
                        }
                        Ok(Some(TelemetryDeviceControl::Ack { seq })) => {
                            if telemetry_push.on_ack(peer, seq) && !udp_session.is_busy() {
                                let _ = ot.set_link_mode(false, false, false);
                                let _ = ot.set_poll_period(u32::from(idle_ms));
                            }
                            continue;
                        }
                        Err(_) => {
                            continue;
                        }
                        Ok(None) => {}
                    }
                    let _ = ot.set_link_mode(true, false, false);
                    let _ = ot.set_poll_period(u32::from(active_ms));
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
                        UdpStep::Busy => {}
                        UdpStep::Active => {
                            // Use the same admission timestamp as PeerOwnership (`T1` / `T3`).
                            udp_deadline =
                                Some(now_inst + Duration::from_millis(UDP_PEER_TIMEOUT_MS));
                        }
                        UdpStep::Idle => {
                            udp_deadline = None;
                            let _ = ot.set_link_mode(false, false, false);
                            let _ = ot.set_poll_period(u32::from(idle_ms));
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
                Either4::Third(()) => {
                    // Standalone UDP inactivity timeout (`T1`): abort any stranded
                    // upload, OTA, or partial config write and return to sleepy mode.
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
                    let _ = ot.set_link_mode(false, false, false);
                    let _ = ot.set_poll_period(u32::from(idle_ms));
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
                    if let Some((dst, n)) = telemetry_push.poll_tx(now, device_mac, &mut push_buf) {
                        let _ = ot.set_poll_period(u32::from(active_ms));
                        let _ = embassy_time::with_timeout(
                            UDP_SEND_TIMEOUT,
                            udp_sock.send_to(&push_buf[..n], dst),
                        )
                        .await;
                    } else if !telemetry_push.has_in_flight() && !udp_session.is_busy() {
                        let _ = ot.set_link_mode(false, false, false);
                        let _ = ot.set_poll_period(u32::from(idle_ms));
                    }
                }
            }
        }
    };

    let _ = join4(
        enet_runner.run(ot_radio),
        net_runner.run(),
        settings_persist_fut,
        embassy_futures::join::join(ot_addr_fut, server_fut),
    )
    .await;
    unreachable!()
}
