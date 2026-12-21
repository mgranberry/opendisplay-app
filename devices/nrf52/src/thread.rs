//! nRF52840 OpenThread (`embassy-net` IPv6 TCP + UDPv6 + SRP discovery + SED cadence)
//! adapter bridging `openthread` + `nrf-802154` into [`od_device_net`].

use core::fmt::Write as _;
use core::future::poll_fn;
use core::net::Ipv6Addr;

use embassy_futures::join::join4;
use embassy_futures::select::{select3, Either3};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{
    Config as NetConfig, ConfigV6, IpEndpoint, Ipv6Cidr, StackResources, StaticConfigV6,
};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use od_device::control::{DeviceControl, TransferTransport};
use od_device::ota::{OtaReceiver, OtaSink};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, PipeLimits, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::discovery::{FormattedTxt, SrpTxtMetadata};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{
    dispatch_frame, serve_tcp_connection, FrameOutcome, NetTransferTracker, PeerDecision,
    PeerOwnership,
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

/// Standard OpenDisplay-over-IP TCP & UDP port (`_opendisplay._tcp` / `_opendisplay._udp`).
pub const OPENDISPLAY_TCP_PORT: u16 = 2446;

const ENET_MTU: usize = 1280;
const ENET_RX_BUFS: usize = 4;
const ENET_TX_BUFS: usize = 4;
const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const UDP_RX_BUF_LEN: usize = 2048;
const UDP_TX_BUF_LEN: usize = 512;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 256;
const RAM_SETTINGS_LEN: usize = 512;
const UDP_PEER_TIMEOUT_MS: u64 = 15_000;
/// Periodic SRP TXT refresh cadence (4 min) so Home Assistant's 10-minute
/// `MDNS_FRESHNESS_WINDOW` stays fresh and receives updated `msd=` telemetry.
const SRP_REFRESH_SECS: u64 = 240;
/// Minimum interval between event-driven SRP `msd=` republishes (2 s).
const SRP_MIN_REPUBLISH_MS: u64 = 2_000;

/// Pipe negotiation ceilings tuned for Thread TCPv6 (`TCP_RX_BUF_LEN = 4096`).
const THREAD_TCP_PIPE_LIMITS: PipeLimits = PipeLimits {
    max_window: 8,
    max_ack_every: 4,
    max_frame: wire::PIPE_MAX_FRAME as u16,
};

/// Pipe negotiation ceilings tuned for Thread UDPv6 (`ENET_RX_BUFS = 4`, `udp_rx_meta = 8`):
/// 241 B payload lands cleanly on 3 full 6LoWPAN fragments (~5.3 KiB/s, 0 retx).
const THREAD_UDP_PIPE_LIMITS: PipeLimits = PipeLimits {
    max_window: 6,
    max_ack_every: 3,
    max_frame: wire::PIPE_MAX_FRAME as u16,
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
    let mut ram_settings =
        RamSettings::new_with_signal_change(&mut sbufs.settings_buf, |change| {
            let key = match change {
                RamSettingsChange::Added { key, .. } | RamSettingsChange::Removed { key, .. } => {
                    key
                }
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
    let mut mac_str = heapless::String::<18>::new();
    let _ = write!(
        mac_str,
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        ble_addr[5], ble_addr[4], ble_addr[3], ble_addr[2], ble_addr[1], ble_addr[0]
    );
    let mut host_str = heapless::String::<24>::new();
    let _ = write!(
        host_str,
        "od-{:02x}{:02x}{:02x}",
        ble_addr[2], ble_addr[1], ble_addr[0]
    );
    let mut inst_str = heapless::String::<24>::new();
    let _ = write!(
        inst_str,
        "OD-{:02X}{:02X}{:02X}",
        ble_addr[2], ble_addr[1], ble_addr[0]
    );
    let _ = ot.srp_autostart();

    let register_srp = |refresh: bool| -> bool {
        if refresh {
            let _ = ot.srp_remove_all(true);
        }
        // `srp_remove_all(true)` calls `otSrpClientClearHostAndServices` and resets
        // `srp.conf_taken = false`, wiping hostname and auto-host-address config;
        // always (re-)apply `SrpConf` before adding services so refreshes publish.
        let mut srp_conf = SrpConf::new();
        srp_conf.host_name = host_str.as_str();
        if let Err(err) = ot.srp_set_conf(&srp_conf) {
            defmt::warn!("thread: srp_set_conf failed: {:?}", err);
            return false;
        }
        let meta = SrpTxtMetadata {
            mac: mac_str.as_str(),
            tls: false,
            fw: "3.0",
            id: inst_str.as_str(),
            width: cfg.display.width,
            height: cfg.display.height,
            color_scheme: cfg.display.color_scheme,
            proto_version: 3,
            supports_pipe: true,
            msd: crate::app::current_msd_bytes(),
            battery_mv: None,
        };
        let formatted = FormattedTxt::from_metadata(&meta);
        let mut pairs = [("", &[][..]); 11];
        let count = formatted.entries(&mut pairs);
        let services: &[&str] = if cfg.enable_udp {
            &["_opendisplay._tcp", "_opendisplay._udp"]
        } else {
            &["_opendisplay._tcp"]
        };
        let mut ok = true;
        for &svc_name in services {
            if let Err(err) = ot.srp_add_service(&SrpService {
                name: svc_name,
                instance_name: inst_str.as_str(),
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
    let (stack, mut net_runner) = embassy_net::new(
        enet_driver,
        NetConfig::default(),
        net_resources,
        net_seed,
    );

    crate::usb_println!(
        "thread: started SED host={} inst={} port={} idle={}ms active={}ms",
        host_str.as_str(),
        inst_str.as_str(),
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
        const SRP_RETRY_SECS: u64 = 30;
        let mut last_addr: Option<Ipv6Addr> = None;
        let mut last_role = None;
        let mut last_srp_refresh = Instant::now();
        let mut srp_retry_after: Option<Instant> = if initial_srp_ok {
            None
        } else {
            Some(last_srp_refresh + Duration::from_secs(SRP_RETRY_SECS))
        };
        let mut next_srp_refresh = last_srp_refresh
            + if initial_srp_ok {
                Duration::from_secs(SRP_REFRESH_SECS)
            } else {
                Duration::from_secs(SRP_RETRY_SECS)
            };
        let mut srp_dirty = !initial_srp_ok;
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
                    last_addr = Some(addr);
                    last_role = Some(role);
                    stack.set_config_v6(ConfigV6::Static(StaticConfigV6 {
                        address: Ipv6Cidr::new(addr, prefix),
                        gateway: None,
                        dns_servers: heapless::Vec::new(),
                    }));
                    state_runner.set_link_state(EnetLinkState::Up);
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
                    crate::usb_println!("thread: ipv6 lost role={:?}", role);
                }
                if last_role != Some(role) {
                    last_role = Some(role);
                    crate::usb_println!("thread: role={:?}", role);
                }
            }
            // Separate unsent telemetry (`srp_dirty`) from registration failure
            // backoff (`srp_retry_after`) and avoid waking on a timer when no
            // usable address exists (`T4`).
            let next_deadline = compute_srp_deadline(
                last_addr.is_some(),
                last_srp_refresh,
                next_srp_refresh,
                srp_dirty,
                srp_retry_after,
                SRP_MIN_REPUBLISH_MS,
            );
            let srp_timer_fut = async {
                match next_deadline {
                    Some(deadline) => Timer::at(deadline).await,
                    None => core::future::pending().await,
                }
            };
            match select3(
                ot.wait_changed(),
                srp_timer_fut,
                crate::app::wait_msd_changed(),
            )
            .await
            {
                Either3::First(()) => {}
                Either3::Second(()) => {
                    let now = Instant::now();
                    if last_addr.is_some() {
                        let ok = register_srp(true);
                        last_srp_refresh = now;
                        srp_dirty = !ok;
                        if ok {
                            srp_retry_after = None;
                            next_srp_refresh = now + Duration::from_secs(SRP_REFRESH_SECS);
                        } else {
                            let retry_at = now + Duration::from_secs(SRP_RETRY_SECS);
                            srp_retry_after = Some(retry_at);
                            next_srp_refresh = retry_at;
                        }
                    }
                }
                Either3::Third(()) => {
                    let now = Instant::now();
                    let retry_elapsed = srp_retry_after.is_none_or(|t| now >= t);
                    if last_addr.is_some()
                        && retry_elapsed
                        && now.saturating_duration_since(last_srp_refresh).as_millis()
                            >= SRP_MIN_REPUBLISH_MS
                    {
                        let ok = register_srp(true);
                        last_srp_refresh = now;
                        srp_dirty = !ok;
                        if ok {
                            srp_retry_after = None;
                            next_srp_refresh = now + Duration::from_secs(SRP_REFRESH_SECS);
                        } else {
                            let retry_at = now + Duration::from_secs(SRP_RETRY_SECS);
                            srp_retry_after = Some(retry_at);
                            next_srp_refresh = retry_at;
                        }
                    } else {
                        // Preserve pending MSD update to publish once throttle/backoff elapses (`T4`).
                        srp_dirty = true;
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
                }
                Err(err) => {
                    crate::usb_println!("thread: udp bind failed: {:?}", err);
                    if cfg.ready_flag.is_some() {
                        od_nrf::power::reboot();
                    }
                }
            }
        }
        let mut ready_published = false;

        let mut udp_owner: PeerOwnership<IpEndpoint> = PeerOwnership::new(UDP_PEER_TIMEOUT_MS);
        let mut udp_gen: Option<u32> = None;
        let mut udp_deadline: Option<Instant> = None;
        static UDP_CFG_WRITER: StaticCell<ConfigWriteReassembler> = StaticCell::new();
        let udp_cfg_writer = UDP_CFG_WRITER.init_with(ConfigWriteReassembler::new);
        let mut udp_ota_rx = OtaReceiver::default();
        let mut udp_tracker = NetTransferTracker::new(TransferTransport::Udp);

        loop {
            let mut tcp_sock = TcpSocket::new(stack, &mut bufs.tcp_rx, &mut bufs.tcp_tx);
            tcp_sock.set_timeout(Some(Duration::from_secs(30)));

            // Poll TCP accept once before publishing trial readiness so immediate
            // embassy-net listen errors (`InvalidState` / `InvalidPort`) fail closed
            // instead of confirming a broken TCP-only listener (`T7`).
            let event = {
                let mut accept_fut = core::pin::pin!(tcp_sock.accept(OPENDISPLAY_TCP_PORT));
                let immediate_accept = poll_fn(|cx| {
                    match core::future::Future::poll(accept_fut.as_mut(), cx) {
                        core::task::Poll::Ready(res) => core::task::Poll::Ready(Some(res)),
                        core::task::Poll::Pending => core::task::Poll::Ready(None),
                    }
                })
                .await;
                if let Some(Err(err)) = immediate_accept {
                    if !ready_published && cfg.ready_flag.is_some() {
                        crate::usb_println!("thread: tcp listen failed: {:?}; rebooting", err);
                        od_nrf::power::reboot();
                    }
                    Either3::First(Err(err))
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
                    let accept_res_fut = async {
                        match immediate_accept {
                            Some(res) => res,
                            None => accept_fut.as_mut().await,
                        }
                    };

                    select3(accept_res_fut, udp_recv_fut, udp_timeout_fut).await
                }
            };

            match event {
                Either3::First(Ok(())) => {
                    let now = Instant::now().as_millis();
                    if udp_owner.poll_expire(now) {
                        udp_ota_rx.abort_if_active(ota_sink).await;
                        udp_cfg_writer.reset();
                        if let Some(gen_id) = udp_gen.take() {
                            if device.disconnect(gen_id) {
                                sink.abort().await;
                            }
                        }
                        udp_tracker.on_abort(now, control);
                        udp_deadline = None;
                        let _ = ot.set_link_mode(false, false, false);
                        let _ = ot.set_poll_period(u32::from(idle_ms));
                    }
                    // Reject competing TCP accepts while a live UDP session owns
                    // the device (`T3`) — never preempt active uploads/OTA/config writes.
                    if udp_owner.active_peer().is_some() {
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
                Either3::First(Err(err)) => {
                    defmt::warn!("thread: tcp accept err={:?}", err);
                    Timer::after_millis(200).await;
                }
                Either3::Second(Ok((len, meta))) => {
                    let now_inst = Instant::now();
                    let now = now_inst.as_millis();
                    let peer = meta.endpoint;
                    if udp_owner.poll_expire(now) {
                        udp_ota_rx.abort_if_active(ota_sink).await;
                        udp_cfg_writer.reset();
                        if let Some(gen_id) = udp_gen.take() {
                            if device.disconnect(gen_id) {
                                sink.abort().await;
                            }
                        }
                        udp_tracker.on_abort(now, control);
                        udp_deadline = None;
                        let _ = ot.set_link_mode(false, false, false);
                        let _ = ot.set_poll_period(u32::from(idle_ms));
                    }
                    if udp_owner.admit(peer, now) == PeerDecision::Busy {
                        let op = bufs.rx_buf.get(1).copied().unwrap_or(0);
                        let _ = embassy_time::with_timeout(
                            UDP_SEND_TIMEOUT,
                            udp_sock.send_to(&[wire::RESP_NACK as u8, op], peer),
                        )
                        .await;
                        continue;
                    }
                    let gen_id = match udp_gen {
                        Some(g) => g,
                        None => {
                            let _ = device.set_pipe_limits(THREAD_UDP_PIPE_LIMITS);
                            match device.connect() {
                                Ok(g) => {
                                    udp_gen = Some(g);
                                    g
                                }
                                Err(_) => {
                                    udp_owner.release(peer);
                                    continue;
                                }
                            }
                        }
                    };
                    let _ = ot.set_link_mode(true, false, false);
                    let _ = ot.set_poll_period(u32::from(active_ms));
                    let step = dispatch_frame(
                        gen_id,
                        &bufs.rx_buf[..len],
                        now,
                        device,
                        sink,
                        control,
                        ota_sink,
                        udp_cfg_writer,
                        &mut udp_ota_rx,
                        &mut cadence,
                        &mut udp_tracker,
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
                        Ok(FrameOutcome::Continue) => {
                            let udp_busy = device.is_upload_active()
                                || udp_ota_rx.is_active()
                                || udp_cfg_writer.is_active();
                            if !udp_busy {
                                udp_cfg_writer.reset();
                                if let Some(g) = udp_gen.take() {
                                    let _ = device.disconnect(g);
                                }
                                udp_owner.release(peer);
                                udp_deadline = None;
                                let _ = ot.set_link_mode(false, false, false);
                                let _ = ot.set_poll_period(u32::from(idle_ms));
                            } else {
                                // Use the same admission timestamp as PeerOwnership (`T1` / `T3`).
                                udp_deadline =
                                    Some(now_inst + Duration::from_millis(UDP_PEER_TIMEOUT_MS));
                            }
                        }
                        Ok(FrameOutcome::Close) | Err(_) => {
                            udp_ota_rx.abort_if_active(ota_sink).await;
                            udp_cfg_writer.reset();
                            if let Some(g) = udp_gen.take() {
                                if device.disconnect(g) {
                                    sink.abort().await;
                                }
                            }
                            udp_tracker.on_abort(now, control);
                            udp_owner.release(peer);
                            udp_deadline = None;
                            let _ = ot.set_link_mode(false, false, false);
                            let _ = ot.set_poll_period(u32::from(idle_ms));
                        }
                        Ok(FrameOutcome::Reboot) => {
                            Timer::after_millis(150).await;
                            control.reboot();
                        }
                    }
                }
                Either3::Second(Err(_)) => {
                    Timer::after_millis(50).await;
                }
                Either3::Third(()) => {
                    // Standalone UDP inactivity timeout (`T1`): abort any stranded
                    // upload, OTA, or partial config write and return to sleepy mode.
                    udp_ota_rx.abort_if_active(ota_sink).await;
                    udp_cfg_writer.reset();
                    if let Some(gen_id) = udp_gen.take() {
                        if device.disconnect(gen_id) {
                            sink.abort().await;
                        }
                    }
                    udp_tracker.on_abort(Instant::now().as_millis(), control);
                    udp_owner = PeerOwnership::new(UDP_PEER_TIMEOUT_MS);
                    udp_deadline = None;
                    let _ = ot.set_link_mode(false, false, false);
                    let _ = ot.set_poll_period(u32::from(idle_ms));
                    defmt::warn!("thread: udp session expired, restored sleepy mode");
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

fn compute_srp_deadline(
    has_addr: bool,
    last_srp_refresh: Instant,
    next_srp_refresh: Instant,
    srp_dirty: bool,
    srp_retry_after: Option<Instant>,
    min_republish_ms: u64,
) -> Option<Instant> {
    if !has_addr {
        return None;
    }
    if let Some(retry_at) = srp_retry_after {
        return Some(retry_at);
    }
    if srp_dirty {
        let earliest_msd = last_srp_refresh + Duration::from_millis(min_republish_ms);
        return Some(earliest_msd.min(next_srp_refresh));
    }
    Some(next_srp_refresh)
}
