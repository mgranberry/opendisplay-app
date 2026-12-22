//! nRF52840 OpenThread (`embassy-net` IPv6 TCP + UDPv6 + SRP discovery + SED cadence)
//! adapter bridging `openthread` + `nrf-802154` into [`od_device_net`].

mod session;
mod settings;
mod srp;

use core::sync::atomic::AtomicBool;

use embassy_futures::join::{join, join4};
use embassy_net::{Config as NetConfig, StackResources};
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::signal::Signal;
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::{DisplayConfiguration, DisplaySink, PipeLimits, SharedDevice};
use od_device_net::discovery::{NetDeviceIdentity, OPENDISPLAY_TCP_PORT};
use od_device_net::session::DEFAULT_TCP_PIPE_LIMITS;
use od_device_net::thread_config::ThreadDatasetTlv;
use od_proto::config::{decode_config, FlexFraming, TlvView};
use openthread::enet::EnetDriverState;
use openthread::{OpenThread, OtResources, OtSrpResources, Radio as _, SharedRamSettings};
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

/// Pipe negotiation ceilings tuned for Thread TCPv6 (`TCP_RX_BUF_LEN = 4096`).
pub(super) const THREAD_TCP_PIPE_LIMITS: PipeLimits = DEFAULT_TCP_PIPE_LIMITS;

/// Pipe negotiation ceilings tuned for Thread UDPv6 (`UDP_RX_BUF_LEN = 4096`, `udp_rx_meta = 8`):
/// allows sweeping up to 6 802.15.4 / 6LoWPAN fragments (~552–560 B) while keeping BLE at 244 B.
pub(super) const THREAD_UDP_PIPE_LIMITS: PipeLimits = PipeLimits {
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
    pub ready_flag: Option<&'a AtomicBool>,
}

async fn fail_startup(trial_mode: bool) -> ! {
    if trial_mode {
        od_nrf::power::reboot();
    }
    // Dual-mode BLE+Thread: park Thread rather than boot-looping BLE recovery (`T7`).
    core::future::pending::<()>().await;
    unreachable!()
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

    let (ram_settings, scratch, last_saved, initial_saved_len) =
        settings::init_ram_settings().await;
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

    let ble_addr = od_nrf::ble::ficr_static_random_address();
    let identity = NetDeviceIdentity::from_ble_random_address_le(ble_addr);
    let device_mac = [
        ble_addr[5],
        ble_addr[4],
        ble_addr[3],
        ble_addr[2],
        ble_addr[1],
        ble_addr[0],
    ];
    let _ = ot.srp_autostart();

    let udp_service_bound = AtomicBool::new(false);
    let srp_udp_bound_sig: Signal<CriticalSectionRawMutex, ()> = Signal::new();
    let registrar = srp::SrpRegistrar::new(&ot, &identity, cfg.display, &udp_service_bound);
    let initial_srp_ok = registrar.register(false);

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

    let settings_fut =
        settings::run_settings_persist(&shared_settings, scratch, last_saved, initial_saved_len);
    let srp_fut = srp::run_addr_and_srp(
        &ot,
        stack,
        state_runner,
        &registrar,
        initial_srp_ok,
        &srp_udp_bound_sig,
    );
    let session_fut = session::run_session_loop(
        &ot,
        stack,
        session::SessionLoopConfig {
            idle_ms,
            active_ms,
            enable_udp: cfg.enable_udp,
            ready_flag: cfg.ready_flag,
            udp_service_bound: &udp_service_bound,
            srp_udp_bound_sig: &srp_udp_bound_sig,
            device_mac,
        },
        device,
        sink,
        control,
        ota_sink,
    );

    let _ = join4(
        enet_runner.run(ot_radio),
        net_runner.run(),
        settings_fut,
        join(srp_fut, session_fut),
    )
    .await;
    unreachable!()
}
