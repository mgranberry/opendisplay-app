mod control;

use embassy_time::Instant;
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;
#[cfg(feature = "thread")]
use od_device::control::MSD_PAYLOAD_LEN;
use od_device::control::{MsdTelemetry, FW_VERSION_STR, MSD_EXTRA_DYNAMIC_LEN};
use od_device::flex_epd::{FlexDisplaySink, OptionalSecondSpi};
#[cfg(all(feature = "ble", feature = "thread"))]
use od_device::lease::SharedDisplayPool;
use od_device::power::BoardTelemetry;
#[cfg(feature = "thread")]
use od_device::storage::MAX_PERSISTED_CONFIG_LEN;
use od_device::{DisplayConfiguration, DisplaySink};
#[cfg(all(feature = "ble", feature = "thread"))]
use od_device_ble::SharedConfigPersistence;
#[cfg(feature = "thread")]
use od_device_ble::{BleRuntimeHooks, ConfigCommitError, ConfigPersistence};
use od_nrf::storage::SharedFlash;
#[cfg(any(feature = "ble", feature = "thread"))]
use od_proto::identity::FirmwareTarget;
use od_proto::inflate::BoundedZlibInflater;
use static_cell::{ConstStaticCell, StaticCell};

pub use control::{boot_config_async, BootConfig, CLAIM_WINDOW};
#[cfg(feature = "thread")]
use control::{NrfBleHooks, NrfBoardCrypto, NrfConfigPersistence, NrfThreadControl};

use crate::en04::PANEL;

/// Streaming frame-size upper bound (allocates zero RAM; allows up to 13.3" 4bpp Spectra 6).
pub(super) const FRAME_CAPACITY: usize = 1_048_576;

pub static TELEMETRY: BoardTelemetry = BoardTelemetry::new();

pub fn current_msd_telemetry() -> MsdTelemetry {
    TELEMETRY.msd_telemetry([0; MSD_EXTRA_DYNAMIC_LEN])
}

#[cfg(feature = "thread")]
static THREAD_MSD_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "thread")]
static THREAD_TELEMETRY_EVENT: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    bool,
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "thread")]
static USB_THREAD_DATASET: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::RefCell<(
        [u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
        usize,
    )>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new((
    [0u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
    0,
)));

#[cfg(feature = "thread")]
static USB_THREAD_DATASET_SIG: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

/// Notify BLE advertising that MSD telemetry (battery, temperature, button state)
/// changed without waking Thread SRP (avoids ECDSA-P256 SRP re-registrations on
/// routine 60 s sensor jitter; Thread SRP picks up fresh battery/temp on its
/// periodic 8-minute refresh).
pub fn notify_ble_msd_changed() {
    #[cfg(feature = "ble")]
    od_device_ble::notify_msd_telemetry_changed();
}

/// Notify all active discovery transports (BLE advertising + Thread SRP TXT)
/// immediately (used for button edges and reboot-flag clears).
pub fn notify_msd_changed() {
    notify_ble_msd_changed();
    #[cfg(feature = "thread")]
    THREAD_MSD_CHANGED.signal(());
}

/// Notify Thread unicast UDP telemetry push (`0x00A5`) of a button edge (`true`)
/// or battery/temperature sample (`false`).
pub fn notify_telemetry_event(button_edge: bool) {
    #[cfg(feature = "thread")]
    THREAD_TELEMETRY_EVENT.signal(button_edge);
    #[cfg(not(feature = "thread"))]
    let _ = button_edge;
}

#[cfg(feature = "thread")]
pub async fn wait_msd_changed() {
    THREAD_MSD_CHANGED.wait().await;
}

#[cfg(feature = "thread")]
pub async fn wait_telemetry_event() -> bool {
    THREAD_TELEMETRY_EVENT.wait().await
}

/// Queue a USB-serial bring-up Thread Active Operational Dataset for persistence.
#[cfg(feature = "thread")]
pub fn request_usb_thread_dataset(dataset: &[u8]) -> bool {
    if dataset.is_empty() || dataset.len() > od_device_net::thread_config::MAX_THREAD_DATASET_LEN {
        return false;
    }
    USB_THREAD_DATASET.lock(|cell| {
        let mut guard = cell.borrow_mut();
        guard.0[..dataset.len()].copy_from_slice(dataset);
        guard.1 = dataset.len();
    });
    USB_THREAD_DATASET_SIG.signal(());
    true
}

#[cfg(feature = "thread")]
async fn wait_usb_thread_dataset_commit(
    persistence_mutex: &embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        NrfConfigPersistence<'_>,
    >,
    active_blob: &[u8],
) -> ! {
    use od_device_net::thread_config::{
        upsert_thread_dataset_in_flex_config, ThreadDatasetTlv, ThreadTransportFlags,
    };
    struct UsbProvisionBuffers {
        dataset: [u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
        packets_scratch: [u8; MAX_PERSISTED_CONFIG_LEN],
        new_blob: [u8; MAX_PERSISTED_CONFIG_LEN],
    }
    static PROVISION_BUFS: StaticCell<UsbProvisionBuffers> = StaticCell::new();
    let bufs = {
        let slot = PROVISION_BUFS.uninit();
        // SAFETY: `UsbProvisionBuffers` contains only `[u8; N]` arrays, valid
        // for all-zero bit patterns; zeroing in place keeps 8.25 KiB off stacks.
        unsafe {
            slot.as_mut_ptr().write_bytes(0, 1);
            slot.assume_init_mut()
        }
    };
    loop {
        USB_THREAD_DATASET_SIG.wait().await;
        let len = USB_THREAD_DATASET.lock(|cell| {
            let mut guard = cell.borrow_mut();
            let n = guard.1;
            if n > 0 {
                bufs.dataset[..n].copy_from_slice(&guard.0[..n]);
                guard.1 = 0;
            }
            n
        });
        if len == 0 {
            continue;
        }
        let tlv = ThreadDatasetTlv {
            flags: ThreadTransportFlags(
                ThreadTransportFlags::ENABLE_THREAD
                    | ThreadTransportFlags::ENABLE_BLE_WHILE_JOINED
                    | ThreadTransportFlags::ENABLE_UDP_TELEMETRY,
            ),
            idle_poll_ms: 3_000,
            active_poll_ms: 15,
            dataset: &bufs.dataset[..len],
        };
        let new_len = match upsert_thread_dataset_in_flex_config(
            active_blob,
            &tlv,
            &mut bufs.packets_scratch,
            &mut bufs.new_blob,
        ) {
            Ok(n) => n,
            Err(err) => {
                crate::usb_println!("thread: usb dataset encode failed: {:?}", err);
                continue;
            }
        };
        let commit_res = {
            let mut p = persistence_mutex.lock().await;
            if !p.allow_write() {
                Err(ConfigCommitError::Failed)
            } else {
                p.commit_config(&bufs.new_blob[..new_len]).await
            }
        };
        match commit_res {
            Ok(()) => {
                crate::usb_println!(
                    "thread: usb dataset provisioned ({}B -> {}B config), rebooting",
                    len,
                    new_len
                );
                embassy_time::Timer::after_millis(150).await;
                od_nrf::power::reboot();
            }
            Err(err) => {
                crate::usb_println!("thread: usb dataset commit failed: {:?}", err);
            }
        }
    }
}

/// Returns the 14-byte Manufacturer Specific Data (MSD) telemetry payload for
/// SECTION 9 `msd=` DNS-SD/SRP TXT records (28 lowercase hex digits).
#[cfg(feature = "thread")]
pub fn current_msd_bytes() -> Option<[u8; MSD_PAYLOAD_LEN]> {
    Some(TELEMETRY.msd_payload([0; MSD_EXTRA_DYNAMIC_LEN]))
}

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: PANEL.width,
    height: PANEL.height,
    color_scheme: PANEL.color_scheme,
    supports_partial: true,
};

fn now_us() -> u64 {
    Instant::now().as_micros()
}

async fn run_timed_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &od_device::boot_screen::BootScreenInfo<'_>,
) {
    if !TELEMETRY.is_safe_for_write() {
        crate::usb_println!(
            "boot_screen skipped: low battery ({}mV, usb={})",
            info.battery_mv,
            info.usb_powered
        );
        return;
    }
    let temp_c = od_device::temp_c_from_half_c(TELEMETRY.snapshot().temperature_half_c);
    TELEMETRY.set_epd_refresh_active(true);
    let report =
        od_device::boot_screen::render_timed_boot_screen(sink, display, info, temp_c, now_us).await;
    TELEMETRY.set_epd_refresh_active(false);
    crate::usb_println!("{report}");
}

/// Panel bus (primary + optional dual-CS secondary SPI device), control pins,
/// switched rail, and SPI staging buffer, handed to [`run`] as one unit and
/// turned into a [`FlexDisplaySink`] once the active config is known.
pub struct PanelIo<'s, SPI, DC, RST, BUSY, PWR> {
    pub spi: SPI,
    pub spi2: Option<SPI>,
    pub dc: DC,
    pub rst: RST,
    pub busy: BUSY,
    pub power_gate: PWR,
    pub stage: &'s mut [u8],
}

impl<SPI, DC, RST, BUSY, PWR, P> PanelIo<'static, SPI, DC, RST, BUSY, PWR>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    fn into_sink(
        self,
        config: &'static [u8],
    ) -> FlexDisplaySink<'static, SPI, DC, RST, BUSY, PWR, OptionalSecondSpi<SPI>> {
        // Borrowed static inflater for compressed Flex drive modes/LUTs (`OD-179`).
        static FLEX_INFLATER: ConstStaticCell<BoundedZlibInflater> =
            ConstStaticCell::new(BoundedZlibInflater::new());
        FlexDisplaySink::with_power_gate(
            self.spi,
            self.dc,
            self.rst,
            self.busy,
            self.power_gate,
            self.stage,
            config,
        )
        .with_optional_secondary_spi(self.spi2)
        .with_inflater(FLEX_INFLATER.take())
        .with_telemetry(&TELEMETRY)
    }
}

/// Use `DataExtended.friendly_name` from the active config as the BLE and boot-screen name.
#[cfg(feature = "ble")]
fn apply_friendly_name(
    app_cfg: &mut od_device_ble::ApplicationConfiguration<'static>,
    boot_info: &mut od_device::boot_screen::BootScreenInfo<'static>,
    blob: &'static [u8],
) {
    static NAME: StaticCell<od_device::config::FriendlyName> = StaticCell::new();
    if let Some(name) = od_device::config::friendly_name(blob) {
        let name: &'static str = NAME.init(name).as_str();
        app_cfg.name = name;
        boot_info.name = name;
    }
}

#[cfg(all(feature = "ble", feature = "thread"))]
static SHARED_COMMITTED_ETAG: od_device::SharedCommittedEtag =
    od_device::SharedCommittedEtag::new();

#[cfg(all(feature = "ble", feature = "thread"))]
#[inline(never)]
fn init_thread_device(
    display: DisplayConfiguration,
) -> Option<&'static mut od_device::SharedDevice<FRAME_CAPACITY>> {
    static THREAD_DEVICE: StaticCell<od_device::SharedDevice<FRAME_CAPACITY>> = StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => Some(THREAD_DEVICE.init(dev.with_shared_etag(&SHARED_COMMITTED_ETAG))),
        Err(err) => {
            crate::usb_println!("thread: device init failed: {:?}", err);
            None
        }
    }
}

#[inline(never)]
fn init_shared_device(
    display: DisplayConfiguration,
) -> Option<&'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> {
    static SHARED_DEVICE: StaticCell<core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> =
        StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => {
            #[cfg(all(feature = "ble", feature = "thread"))]
            let dev = dev.with_shared_etag(&SHARED_COMMITTED_ETAG);
            Some(SHARED_DEVICE.init(core::cell::RefCell::new(dev)))
        }
        Err(err) => {
            crate::usb_println!("ble: device init failed: {:?}", err);
            None
        }
    }
}

#[cfg(feature = "ble")]
pub async fn run<'d, C, SPI, DC, RST, BUSY, PWR, P>(
    controller: C,
    #[cfg(feature = "thread")] thread_radio: Option<(nrf_802154::Radio<'static>, [u8; 32])>,
    panel: PanelIo<'static, SPI, DC, RST, BUSY, PWR>,
    boot: BootConfig<'d>,
    shared_flash: &SharedFlash,
) where
    C: od_device_ble::LinkController,
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    let active_blob = boot.current_config();

    let ble_addr = od_nrf::ble::ficr_static_random_address();
    crate::usb_println!(
        "BLE addr {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        ble_addr[5],
        ble_addr[4],
        ble_addr[3],
        ble_addr[2],
        ble_addr[1],
        ble_addr[0]
    );
    let ble_mac = [
        ble_addr[5],
        ble_addr[4],
        ble_addr[3],
        ble_addr[2],
        ble_addr[1],
        ble_addr[0],
    ];
    static DEFAULT_BLE_NAME: StaticCell<[u8; 8]> = StaticCell::new();
    let default_name: &'static str = {
        let buf = DEFAULT_BLE_NAME.init([0u8; 8]);
        od_device::boot_screen::format_default_ble_name(ble_mac, buf)
    };
    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: default_name,
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Nrf52840,
        panel_ic_type: PANEL.panel_ic_type,
        board: Some("en04"),
        config_blob: active_blob,
        random_address: Some(ble_addr),
    };

    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_blob);
    let boot_key = sec_cfg.boot_display_key();
    let mut boot_info = od_device::boot_screen::BootScreenInfo {
        name: app_cfg.name,
        mac: ble_mac,
        board: app_cfg.board.unwrap_or("nrf52"),
        target: "nRF52840",
        fw_version: FW_VERSION_STR,
        battery_mv: snap.battery_mv,
        temperature_half_c: snap.temperature_half_c,
        usb_powered: snap.usb_powered,
        charging: snap.charging,
        animate_frames: 2,
        boot_key,
        tag_type: 0,
        manufacturer_id: 0,
    };
    {
        // Never emit pairing key material in normal boot logs (R2).
        // The physical boot screen still renders the key/QR when SHOW_KEY_ON_SCREEN is set.
        let mut qr_buf = [0u8; 96];
        let qr_url = od_device::boot_screen::format_boot_qr_url(
            boot_info.mac,
            boot_info.tag_type,
            boot_info.manufacturer_id,
            None,
            &mut qr_buf,
        );
        crate::usb_println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let mut persistence = boot.persistence;
    app_cfg.apply_config(active_blob);
    apply_friendly_name(&mut app_cfg, &mut boot_info, active_blob);
    let mut sink = panel.into_sink(active_blob);
    let boot_display = app_cfg.display.for_boot_screen(
        sink.has_color_scheme(od_proto::generated::wire_constants::ColorScheme::Gray4 as u8),
    );
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    sink.power_off_idle().await;
    let Some(device) = init_shared_device(app_cfg.display) else {
        crate::usb_println!("ble: init_shared_device failed, rebooting");
        od_nrf::power::reboot();
    };
    persistence.ota_flash = Some(shared_flash);
    #[cfg(feature = "thread")]
    {
        // Always wrap sink + persistence in `SharedDisplayPool` / `SharedConfigPersistence`
        // so `od_device_ble::run_with_device_and_ota` is monomorphized ONCE instead of
        // twice (concurrent vs BLE-only fallback), saving ~55 KiB of flash.
        let has_wake_source = persistence.hooks.has_wake_source;
        let sink_pool = SharedDisplayPool::new(sink);
        let Some((ble_sink, mut thread_sink)) = sink_pool.try_split() else {
            od_nrf::power::reboot();
        };
        let ble_auth_rng = persistence.hooks.crypto.auth_rng.take();
        let hw_aes = persistence.hooks.crypto.hw_aes;
        let persistence_mutex = embassy_sync::mutex::Mutex::<
            embassy_sync::blocking_mutex::raw::NoopRawMutex,
            _,
        >::new(persistence);

        let mut ble_persistence = SharedConfigPersistence::new(
            &persistence_mutex,
            NrfBleHooks {
                active_config: active_blob,
                has_wake_source,
                crypto: NrfBoardCrypto {
                    auth_rng: ble_auth_rng,
                    hw_aes,
                },
            },
        );
        let ble_fut = od_device_ble::run_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
            controller,
            app_cfg,
            device,
            ble_sink,
            &mut ble_persistence,
            crate::ota::new_sink_for_transport(shared_flash, 1),
        );

        let thread_start = thread_radio.and_then(|(radio, seed)| {
            let tcfg = crate::thread::extract_thread_config(active_blob)?;
            if !tcfg.flags.thread_enabled() {
                return None;
            }
            let thread_device = init_thread_device(app_cfg.display)?;
            Some((radio, seed, tcfg, thread_device))
        });
        if let Some((radio, seed, tcfg, thread_device)) = thread_start {
            let mut auth_seed = seed;
            auth_seed[0] ^= 0x5A;
            let mut thread_control = NrfThreadControl {
                mutex: &persistence_mutex,
                hooks: NrfBleHooks {
                    active_config: active_blob,
                    has_wake_source,
                    crypto: NrfBoardCrypto {
                        auth_rng: Some(od_nrf::crypto::NrfSeededRng::from_seed(auth_seed)),
                        hw_aes,
                    },
                },
                ident: od_device::control::DeviceIdentConfig {
                    display: app_cfg.display,
                    target: app_cfg.target,
                    panel_ic_type: app_cfg.panel_ic_type,
                    board: app_cfg.board,
                },
            };
            let mut thread_ota_sink = crate::ota::new_sink_for_transport(shared_flash, 2);

            crate::usb_println!(
                "radio: starting concurrent BLE + Thread (udp={} ble_advisory={})",
                tcfg.flags.udp_telemetry(),
                tcfg.flags.ble_while_joined()
            );
            embassy_futures::join::join3(
                ble_fut,
                wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
                crate::thread::run_thread_server(
                    radio,
                    seed,
                    crate::thread::ThreadServerConfig {
                        dataset: tcfg.dataset,
                        idle_poll_ms: tcfg.idle_poll_ms,
                        active_poll_ms: tcfg.active_poll_ms,
                        display: app_cfg.display,
                        enable_udp: tcfg.flags.udp_telemetry(),
                        ready_flag: None,
                    },
                    thread_device,
                    &mut thread_sink,
                    &mut thread_control,
                    &mut thread_ota_sink,
                ),
            )
            .await;
            crate::usb_println!("radio: concurrent runner exited, rebooting");
            od_nrf::power::reboot();
        } else {
            embassy_futures::join::join(
                ble_fut,
                wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
            )
            .await;
            crate::usb_println!("ble: runner exited unexpectedly, rebooting");
            od_nrf::power::reboot();
        }
    }
    #[cfg(not(feature = "thread"))]
    {
        od_device_ble::run_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
            controller,
            app_cfg,
            device,
            sink,
            &mut persistence,
            crate::ota::new_sink(shared_flash),
        )
        .await;
        crate::usb_println!("ble: runner exited unexpectedly, rebooting");
        od_nrf::power::reboot();
    }
}

#[cfg(all(feature = "thread", not(feature = "ble")))]
pub async fn run_thread_only<'d, SPI, DC, RST, BUSY, PWR, P>(
    thread_radio: (nrf_802154::Radio<'static>, [u8; 32]),
    panel: PanelIo<'static, SPI, DC, RST, BUSY, PWR>,
    boot: BootConfig<'d>,
    shared_flash: &SharedFlash,
) where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    let active_blob = boot.current_config();
    let mut persistence = boot.persistence;
    persistence.ota_flash = Some(shared_flash);

    let mut display = DISPLAY_CONFIG;
    if let Some(profile) = od_device::DisplayProfile::from_blob(active_blob) {
        display = profile.display;
    }

    let ble_addr = od_nrf::ble::ficr_static_random_address();
    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_blob);
    let boot_key = sec_cfg.boot_display_key();
    let boot_info = od_device::boot_screen::BootScreenInfo {
        name: "OD-nRF52",
        mac: [
            ble_addr[5],
            ble_addr[4],
            ble_addr[3],
            ble_addr[2],
            ble_addr[1],
            ble_addr[0],
        ],
        board: "en04",
        target: "nRF52840",
        fw_version: FW_VERSION_STR,
        battery_mv: snap.battery_mv,
        temperature_half_c: snap.temperature_half_c,
        usb_powered: snap.usb_powered,
        charging: snap.charging,
        animate_frames: 2,
        boot_key,
        tag_type: 0,
        manufacturer_id: 0,
    };
    {
        // Never emit pairing key material in normal boot logs (R2).
        // The physical boot screen still renders the key/QR when SHOW_KEY_ON_SCREEN is set.
        let mut qr_buf = [0u8; 96];
        let qr_url = od_device::boot_screen::format_boot_qr_url(
            boot_info.mac,
            boot_info.tag_type,
            boot_info.manufacturer_id,
            None,
            &mut qr_buf,
        );
        crate::usb_println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let mut sink = panel.into_sink(active_blob);
    let boot_display = display.for_boot_screen(
        sink.has_color_scheme(od_proto::generated::wire_constants::ColorScheme::Gray4 as u8),
    );
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    sink.power_off_idle().await;

    let Some(device) = init_shared_device(display) else {
        crate::usb_println!("thread: init_shared_device failed, rebooting");
        od_nrf::power::reboot();
    };
    let Some(tcfg) = crate::thread::extract_thread_config(active_blob) else {
        // Do NOT confirm an unconfigured Thread-only trial (`T7`): reboot so
        // boot-loop rollback can revert to the previous healthy config/image.
        crate::usb_println!("thread: missing 0xF0 ThreadDatasetTlv, rebooting");
        embassy_time::Timer::after_secs(2).await;
        od_nrf::power::reboot();
    };
    if !tcfg.flags.thread_enabled() {
        crate::usb_println!("thread: 0xF0 TLV has ENABLE_THREAD cleared, rebooting");
        embassy_time::Timer::after_secs(2).await;
        od_nrf::power::reboot();
    }

    let has_wake_source = persistence.hooks.has_wake_source;
    let hw_aes = persistence.hooks.crypto.hw_aes;
    let ready_flag = core::sync::atomic::AtomicBool::new(false);
    let persistence_mutex = embassy_sync::mutex::Mutex::<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        _,
    >::new(persistence);
    let mut auth_seed = thread_radio.1;
    auth_seed[0] ^= 0x5A;
    let mut control = NrfThreadControl {
        mutex: &persistence_mutex,
        hooks: NrfBleHooks {
            active_config: active_blob,
            has_wake_source,
            crypto: NrfBoardCrypto {
                auth_rng: Some(od_nrf::crypto::NrfSeededRng::from_seed(auth_seed)),
                hw_aes,
            },
        },
        ident: od_device::control::DeviceIdentConfig {
            display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: PANEL.panel_ic_type,
            board: Some("en04"),
        },
    };
    let mut ota_sink = crate::ota::new_sink(shared_flash);
    let confirm_trial_fut = async {
        // Wait for local transport readiness (does not require an external
        // border router), then retry trial confirmation whenever battery/write
        // power permits (`T7`).
        while !ready_flag.load(core::sync::atomic::Ordering::Acquire) {
            embassy_time::Timer::after_millis(200).await;
        }
        loop {
            if persistence_mutex
                .lock()
                .await
                .confirm_advertising_healthy()
                .await
            {
                crate::usb_println!("thread: trial confirmed healthy");
                break;
            }
            embassy_time::Timer::after_secs(10).await;
        }
    };
    let _ = embassy_futures::join::join3(
        crate::thread::run_thread_server(
            thread_radio.0,
            thread_radio.1,
            crate::thread::ThreadServerConfig {
                dataset: tcfg.dataset,
                idle_poll_ms: tcfg.idle_poll_ms,
                active_poll_ms: tcfg.active_poll_ms,
                display,
                enable_udp: tcfg.flags.udp_telemetry(),
                ready_flag: Some(&ready_flag),
            },
            &mut *device.borrow_mut(),
            &mut sink,
            &mut control,
            &mut ota_sink,
        ),
        confirm_trial_fut,
        wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
    )
    .await;
}
