//! nRF52840 OpenThread (`embassy-net` IPv6 TCP + SRP discovery + SED cadence)
//! adapter bridging `openthread` + `nrf-802154` into [`od_device_net`].

use core::fmt::Write as _;
use core::net::Ipv6Addr;

use embassy_futures::join::join3;
use embassy_net::tcp::TcpSocket;
use embassy_net::{Config as NetConfig, ConfigV6, Ipv6Cidr, StackResources, StaticConfigV6};
use embassy_time::{Duration, Instant, Timer};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_device_net::thread_config::ThreadDatasetTlv;
use od_proto::config::{decode_config, FlexFraming, TlvView};
use openthread::enet::{EnetDriverState, EnetLinkState};
use openthread::{
    OpenThread, OtResources, OtSrpResources, Radio as _, RamSettings, SrpConf, SrpService,
};
use openthread_driver_nrf::NrfRadio;
use rand_chacha::rand_core::SeedableRng as _;
use rand_chacha::ChaCha12Rng;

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

/// Standard OpenDisplay-over-IP TCP port (`_opendisplay._tcp.local.`).
pub const OPENDISPLAY_TCP_PORT: u16 = 2446;

const ENET_MTU: usize = 1280;
const ENET_RX_BUFS: usize = 2;
const ENET_TX_BUFS: usize = 2;
const TCP_RX_BUF_LEN: usize = 1024;
const TCP_TX_BUF_LEN: usize = 512;
const FRAME_RX_BUF_LEN: usize = 1024;
const CHUNK_BUF_LEN: usize = 256;
const RAM_SETTINGS_LEN: usize = 512;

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
    // Set locally administered (bit 1) and clear multicast (bit 0).
    eui[0] = (eui[0] | 0x02) & !0x01;
    eui
}

pub struct ThreadServerConfig<'a> {
    pub dataset: &'a [u8],
    pub idle_poll_ms: u16,
    pub active_poll_ms: u16,
    pub host_name: &'a str,
    pub instance_name: &'a str,
    pub display: DisplayConfiguration,
}

/// Runs OpenThread (SED) + SRP registration (`_opendisplay._tcp`) + `embassy-net`
/// IPv6 TCP server feeding [`od_device_net::session::serve_tcp_connection`].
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
    let mut ot_radio = NrfRadio::new(radio);
    let radio_caps = match ot_radio.init().await {
        Ok(caps) => caps,
        Err(err) => {
            crate::usb_println!("thread: radio init failed: {:?}", err);
            od_nrf::power::reboot();
        }
    };
    let eui64 = device_ieee_eui64();

    let mut rng = ChaCha12Rng::from_seed(rng_seed);
    let mut settings_buf = [0u8; RAM_SETTINGS_LEN];
    let mut settings = RamSettings::new_with_signal_change(&mut settings_buf, |_| false);
    let mut ot_resources = OtResources::new();
    let mut srp_resources = OtSrpResources::<1, 256>::new();
    let mut enet_state = EnetDriverState::<ENET_MTU, ENET_RX_BUFS, ENET_TX_BUFS>::new();

    let ot = match OpenThread::new_with_srp(
        eui64,
        &radio_caps,
        &mut rng,
        &mut settings,
        &mut ot_resources,
        &mut srp_resources,
    ) {
        Ok(ot) => ot,
        Err(err) => {
            crate::usb_println!("thread: OpenThread init failed: {:?}", err);
            od_nrf::power::reboot();
        }
    };

    if let Err(err) = ot.set_active_dataset_tlv(cfg.dataset) {
        crate::usb_println!("thread: set_active_dataset_tlv failed: {:?}", err);
        od_nrf::power::reboot();
    }

    let idle_ms = cfg.idle_poll_ms.max(100);
    let active_ms = cfg.active_poll_ms.clamp(10, idle_ms);
    let _ = ot.set_link_mode(false, false, false);
    let _ = ot.set_poll_period(u32::from(idle_ms));
    let _ = ot.enable_ipv6(true);
    let _ = ot.enable_thread(true);

    // Configure SRP client so border routers advertise `_opendisplay._tcp.local.` over mDNS.
    let mut srp_conf = SrpConf::new();
    srp_conf.host_name = cfg.host_name;
    let _ = ot.srp_set_conf(&srp_conf);
    let _ = ot.srp_autostart();

    let mut w_str = heapless::String::<8>::new();
    let mut h_str = heapless::String::<8>::new();
    let mut cs_str = heapless::String::<4>::new();
    let _ = write!(w_str, "{}", cfg.display.width);
    let _ = write!(h_str, "{}", cfg.display.height);
    let _ = write!(cs_str, "{}", cfg.display.color_scheme);
    let txt_entries = [
        ("id", cfg.instance_name.as_bytes()),
        ("w", w_str.as_bytes()),
        ("h", h_str.as_bytes()),
        ("cs", cs_str.as_bytes()),
        ("proto", b"3"),
        ("pipe", b"1"),
    ];
    let service = SrpService {
        name: "_opendisplay._tcp",
        instance_name: cfg.instance_name,
        subtype_labels: core::iter::empty(),
        txt_entries: txt_entries.into_iter(),
        port: OPENDISPLAY_TCP_PORT,
        priority: 0,
        weight: 0,
        lease_secs: 0,
        key_lease_secs: 0,
    };
    if let Err(err) = ot.srp_add_service(&service) {
        defmt::warn!("thread: srp_add_service failed: {:?}", err);
    }

    let (state_runner, mut enet_runner, enet_driver) =
        openthread::enet::new(ot.clone(), &mut enet_state);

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
    let mut net_resources = StackResources::<3>::new();
    let (stack, mut net_runner) = embassy_net::new(
        enet_driver,
        NetConfig::default(),
        &mut net_resources,
        net_seed,
    );

    crate::usb_println!(
        "thread: started SED host={} port={} idle={}ms active={}ms",
        cfg.host_name,
        OPENDISPLAY_TCP_PORT,
        idle_ms,
        active_ms
    );

    let ot_addr_fut = async {
        let mut last_addr: Option<Ipv6Addr> = None;
        loop {
            let mut chosen: Option<(Ipv6Addr, u8)> = None;
            let _ = ot.ipv6_addrs(|entry| {
                if let Some((addr, prefix)) = entry {
                    let seg0 = addr.segments()[0];
                    // Prefer routable / ULA / mesh-local unicast over fe80:: link-local.
                    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
                    if !is_link_local && chosen.is_none() {
                        chosen = Some((addr, prefix));
                    }
                }
                Ok(())
            });
            if let Some((addr, prefix)) = chosen {
                if last_addr != Some(addr) {
                    last_addr = Some(addr);
                    stack.set_config_v6(ConfigV6::Static(StaticConfigV6 {
                        address: Ipv6Cidr::new(addr, prefix),
                        gateway: None,
                        dns_servers: heapless::Vec::new(),
                    }));
                    state_runner.set_link_state(EnetLinkState::Up);
                    defmt::info!("thread: ipv6 up role={:?}", ot.device_role());
                    crate::usb_println!(
                        "thread: ipv6={}/{} role={:?}",
                        addr,
                        prefix,
                        ot.device_role()
                    );
                }
            }
            ot.wait_changed().await;
        }
    };

    let tcp_fut = async {
        let mut tcp_rx = [0u8; TCP_RX_BUF_LEN];
        let mut tcp_tx = [0u8; TCP_TX_BUF_LEN];
        let mut rx_buf = [0u8; FRAME_RX_BUF_LEN];
        let mut chunk_buf = [0u8; CHUNK_BUF_LEN];
        let mut config_scratch = [0u8; od_device::storage::MAX_PERSISTED_CONFIG_LEN];
        let mut cadence = RadioCadence::new(RadioCadenceConfig {
            idle_poll_ms: u32::from(idle_ms),
            active_poll_ms: u32::from(active_ms),
            grace_ms: 2_000,
        });

        loop {
            stack.wait_config_up().await;
            let mut socket = TcpSocket::new(stack, &mut tcp_rx, &mut tcp_tx);
            socket.set_timeout(Some(Duration::from_secs(30)));
            if let Err(err) = socket.accept(OPENDISPLAY_TCP_PORT).await {
                defmt::warn!("thread: tcp accept err={:?}", err);
                Timer::after_millis(200).await;
                continue;
            }
            let _ = ot.set_poll_period(u32::from(active_ms));
            let res = serve_tcp_connection(
                &mut socket,
                device,
                sink,
                control,
                ota_sink,
                &mut cadence,
                &mut rx_buf,
                &mut chunk_buf,
                &mut config_scratch,
                || Instant::now().as_millis(),
            )
            .await;
            if res.is_err() {
                defmt::warn!("thread: tcp session ended with error");
            }
            socket.close();
            let _ = ot.set_poll_period(u32::from(idle_ms));
        }
    };

    let _ = join3(
        enet_runner.run(ot_radio),
        net_runner.run(),
        embassy_futures::join::join(ot_addr_fut, tcp_fut),
    )
    .await;
    unreachable!()
}
