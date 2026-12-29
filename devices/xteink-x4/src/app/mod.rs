pub(crate) mod board_hw;
pub(crate) mod control;
pub(crate) mod monitor;

use embassy_time::Instant;
#[cfg(not(feature = "sleep-diagnostics"))]
use od_device::control::MSD_EXTRA_DYNAMIC_LEN;
#[cfg(feature = "wifi")]
use od_device::control::MSD_PAYLOAD_LEN;
use od_device::control::{MsdTelemetry, FW_VERSION_STR};
use od_device::flex_epd::{FlexDisplaySink, OptionalSecondSpi};
use od_device::generated::drive_presets::{DrivePreset, DrivePresetPacket, EP426_800X480};
#[cfg(feature = "wifi")]
use od_device::lease::{LeasedDisplaySink, SharedDisplayPool};
use od_device::power::BoardTelemetry;
use od_device::{DisplayConfiguration, DisplaySink};
#[cfg(feature = "wifi")]
use od_device_ble::SharedConfigPersistence;
use od_proto::config::ConfigError;
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::inflate::BoundedZlibInflater;
use static_cell::{ConstStaticCell, StaticCell};

use control::X4ConfigPersistence;
pub use control::{boot_config, BootConfig, CLAIM_WINDOW};
#[cfg(feature = "wifi")]
use control::{SharedWifiControl, X4BleHooks};

/// SSD1677 (`EP426_800x480`) fast refresh mode (`0xAE`, mode 3, name `"fast"`):
/// identical init + RAM write (`0x24`) to `EP426_800X480` mode 0 (`"full"`),
/// followed by the SSD1677 OTP fast-LUT activation tail (`0x1A 0x5A 0x00`,
/// `0x22 0x91`, `0x20`, `Busy`, `0x22 0xC7`, `0x20`, `Busy`, `End`).
const X4_FAST_MODE_BODY: &[u8] = &[
    0x00, 0x03, 0x66, 0x61, 0x73, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
    0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x5e, 0x00, 0x01, 0x12, 0x00, 0x01, 0x02, 0x18, 0x80, 0x06, 0x0c, 0xae, 0xc7,
    0xc3, 0xc0, 0x80, 0x04, 0x01, 0xdf, 0x01, 0x02, 0x02, 0x3c, 0x01, 0x02, 0x11, 0x02, 0x05, 0x44,
    0x1f, 0x03, 0x00, 0x00, 0x03, 0x4e, 0x1f, 0x03, 0x05, 0x45, 0x00, 0x00, 0xdf, 0x01, 0x03, 0x4f,
    0x00, 0x00, 0x00, 0x01, 0x02, 0x11, 0x02, 0x05, 0x44, 0x1f, 0x03, 0x00, 0x00, 0x05, 0x45, 0x00,
    0x00, 0xdf, 0x01, 0x03, 0x4e, 0x1f, 0x03, 0x03, 0x4f, 0x00, 0x00, 0x01, 0x24, 0x00, 0x03, 0x03,
    0x1a, 0x5a, 0x00, 0x02, 0x22, 0x91, 0x01, 0x20, 0x00, 0x01, 0x02, 0x22, 0xc7, 0x01, 0x20, 0x00,
    0x01, 0x00, 0x00,
];

const X4_PANEL_PACKETS: &[DrivePresetPacket] = &[
    EP426_800X480.packets[0],
    EP426_800X480.packets[1],
    EP426_800X480.packets[2],
    EP426_800X480.packets[3],
    DrivePresetPacket {
        number: 3,
        id: 0xAE,
        body: X4_FAST_MODE_BODY,
    },
];

const PANEL: DrivePreset = DrivePreset {
    packets: X4_PANEL_PACKETS,
    ..EP426_800X480
};
const X4_PANEL_IC_TYPE: u16 = PANEL.panel_ic_type;
const X4_WIDTH: u16 = PANEL.width;
const X4_HEIGHT: u16 = PANEL.height;
/// Streaming frame-size upper bound (allocates zero RAM; allows up to 13.3" 4bpp Spectra 6).
pub(super) const FRAME_CAPACITY: usize = 1_048_576;
const X4_COLOR_SCHEME: u8 = if cfg!(feature = "gray4") {
    wire::ColorScheme::Gray4 as u8
} else {
    wire::ColorScheme::Mono as u8
};

const PIN_NONE: u8 = 0xFF;
const PIN_BATTERY_ADC: u8 = 0;
const PIN_PWR_BUTTON: u8 = 3;
const PIN_EPD_DC: u8 = 4;
const PIN_EPD_RST: u8 = 5;
const PIN_EPD_BUSY: u8 = 6;
const PIN_SPI_CLK: u8 = 8;
const PIN_SPI_MOSI: u8 = 10;
const PIN_PWR_LATCH: u8 = 13;
const PIN_USB_DETECT: u8 = 20;
const PIN_EPD_CS: u8 = 21;
const PIN_SPI_MISO: u8 = 7;

/// Fallback SPI + EPD pinout for Xteink X4 when the active FlexTLV config does
/// not declare a valid `DisplayConfig` (`0x20`).
pub const fn default_display_bus(default_speed_hz: u32) -> od_device::config::DisplayBusDefaults {
    od_device::config::DisplayBusDefaults {
        sck: PIN_SPI_CLK,
        mosi: PIN_SPI_MOSI,
        miso: Some(PIN_SPI_MISO),
        cs: PIN_EPD_CS,
        cs2: None,
        dc: PIN_EPD_DC,
        rst: PIN_EPD_RST,
        busy: PIN_EPD_BUSY,
        speed_hz: default_speed_hz,
    }
}

pub static TELEMETRY: BoardTelemetry = BoardTelemetry::new();

#[cfg(feature = "wifi")]
static WIFI_MSD_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "wifi")]
static WIFI_POWER_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

/// Notify all active discovery transports (BLE advertising + Wi-Fi mDNS TXT)
/// of an immediate state edge (button press/release or reboot-flag clear).
pub fn notify_msd_changed() {
    od_device_ble::notify_msd_telemetry_changed();
    #[cfg(feature = "wifi")]
    WIFI_MSD_CHANGED.signal(());
}

/// Notify BLE advertising only (used for routine battery/temperature samples so
/// 30 s / 60 s sensor jitter does not trigger unsolicited Wi-Fi mDNS multicasts;
/// Wi-Fi mDNS carries updated `msd=` on its periodic refresh cadence).
pub fn notify_ble_msd_changed() {
    od_device_ble::notify_msd_telemetry_changed();
}

#[cfg(feature = "wifi")]
pub async fn wait_msd_changed() {
    WIFI_MSD_CHANGED.wait().await;
}

#[cfg(feature = "wifi")]
pub fn notify_wifi_power_changed() {
    WIFI_POWER_CHANGED.signal(());
}

#[cfg(feature = "wifi")]
pub async fn wait_wifi_power_changed() {
    WIFI_POWER_CHANGED.wait().await;
}

fn current_extra_dynamic_data() -> [u8; od_device::control::MSD_EXTRA_DYNAMIC_LEN] {
    #[cfg(feature = "sleep-diagnostics")]
    {
        crate::sleep_diagnostics::payload()
    }
    #[cfg(not(feature = "sleep-diagnostics"))]
    {
        [0; MSD_EXTRA_DYNAMIC_LEN]
    }
}

#[cfg(feature = "wifi")]
pub fn current_msd_bytes() -> Option<[u8; MSD_PAYLOAD_LEN]> {
    Some(TELEMETRY.msd_payload(current_extra_dynamic_data()))
}

pub fn current_msd_telemetry() -> MsdTelemetry {
    TELEMETRY.msd_telemetry(current_extra_dynamic_data())
}

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: X4_WIDTH,
    height: X4_HEIGHT,
    color_scheme: X4_COLOR_SCHEME,
    supports_partial: true,
};

#[inline(never)]
pub(super) fn build_x4_config(out: &mut [u8]) -> Result<usize, ConfigError> {
    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
    sys.set_communication_modes(wire::OD_COMM_MODE_BLE as u8);
    sys.set_device_flags(wire::OD_DEVICE_FLAG_PWR_LATCH as u8);
    sys.set_pwr_pin(PIN_NONE);
    sys.set_pwr_pin_2(PIN_PWR_LATCH);
    sys.set_pwr_pin_3(PIN_PWR_BUTTON);

    let mut mfg = ManufacturerData::zeroed();
    mfg.set_board_revision(1);

    let mut pwr = PowerOption::zeroed();
    pwr.set_power_mode(wire::PowerMode::Battery as u8);
    pwr.set_battery_capacity_mah(650)?;
    pwr.set_sleep_timeout_ms(40_000);
    pwr.set_tx_power(8);
    pwr.set_battery_sense_pin(PIN_BATTERY_ADC);
    pwr.set_battery_sense_enable_pin(PIN_NONE);
    pwr.set_capacity_estimator(wire::CapacityEstimator::SeeedLiIon as u8);
    pwr.set_voltage_scaling_factor(2000);
    pwr.set_charge_enable_pin(PIN_NONE);
    pwr.set_charge_state_pin(PIN_USB_DETECT);

    let mut disp = DisplayConfig::zeroed();
    disp.set_display_technology(wire::DisplayTechnology::EPaper as u8);
    disp.set_active_width_mm(93);
    disp.set_active_height_mm(56);
    disp.set_reset_pin(PIN_EPD_RST);
    disp.set_busy_pin(PIN_EPD_BUSY);
    disp.set_dc_pin(PIN_EPD_DC);
    disp.set_cs_pin(PIN_EPD_CS);
    disp.set_cs_pin_2(PIN_NONE);
    disp.set_data_pin(PIN_SPI_MOSI);
    disp.set_clk_pin(PIN_SPI_CLK);
    disp.set_partial_update_support(if cfg!(feature = "gray4") {
        wire::PartialUpdateSupport::None as u8
    } else {
        wire::PartialUpdateSupport::Supported as u8
    });
    disp.set_color_scheme(X4_COLOR_SCHEME);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_PIPE_WRITE
            | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION) as u8,
    );

    let mut bin = BinaryInputs::zeroed();
    bin.set_input_type(1);
    bin.set_display_as(1);
    bin.set_inputpin1(PIN_PWR_BUTTON);
    bin.set_inputpin2(PIN_NONE);
    bin.set_inputpin3(PIN_NONE);
    bin.set_inputpin4(PIN_NONE);
    bin.set_inputpin5(PIN_NONE);
    bin.set_inputpin6(PIN_NONE);
    bin.set_inputpin7(PIN_NONE);
    bin.set_inputpin8(PIN_USB_DETECT);
    // Bits 0..6: Power (GPIO 3) + 6 ADC-ladder buttons; bit 7: USB VBUS detect (GPIO 20).
    bin.set_isused(0xFF);
    bin.set_invert(0x01);
    bin.set_pullups(0x01);

    od_device::board_config::BoardConfig {
        system: sys,
        manufacturer: mfg,
        power: pwr,
        display: disp,
        buttons: bin,
        panel: &PANEL,
    }
    .encode::<1280>(out)
}

fn now_us() -> u64 {
    Instant::now().as_micros()
}

async fn run_timed_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &od_device::boot_screen::BootScreenInfo<'_>,
) {
    let outcome = od_device::boot_screen::run_guarded_timed_boot_screen(
        sink, &TELEMETRY, display, info, now_us,
    )
    .await;
    esp_println::println!("{outcome}");
}

#[cfg(feature = "wifi")]
static SHARED_COMMITTED_ETAG: od_device::SharedCommittedEtag =
    od_device::SharedCommittedEtag::new();

#[inline(never)]
fn init_shared_device(
    display: DisplayConfiguration,
) -> Option<&'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> {
    static SHARED_DEVICE: StaticCell<core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> =
        StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::validate_display(display) {
        Ok(validated) => {
            let dev = SHARED_DEVICE.init_with(|| {
                core::cell::RefCell::new(od_device::SharedDevice::from_validated(validated))
            });
            #[cfg(feature = "wifi")]
            dev.borrow_mut().set_shared_etag(&SHARED_COMMITTED_ETAG);
            Some(dev)
        }
        Err(err) => {
            esp_println::println!("ble: device init failed: {:?}", err);
            None
        }
    }
}

pub type X4Controller = od_esp32::ble::BleController<'static>;
pub type X4SpiDevice = embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice<
    'static,
    embassy_sync::blocking_mutex::raw::NoopRawMutex,
    esp_hal::spi::master::SpiDma<'static, esp_hal::Async>,
    esp_hal::gpio::Output<'static>,
>;
pub type X4DisplaySink = FlexDisplaySink<
    'static,
    X4SpiDevice,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Input<'static>,
    od_esp32::power::EspPanelPowerGate,
    OptionalSecondSpi<X4SpiDevice>,
>;

#[embassy_executor::task]
async fn ble_runner_task(stack: &'static od_device_ble::BleStack<'static, X4Controller>) {
    let mut runner = stack.runner();
    let res = runner.run().await;
    esp_println::println!("ble: runner exited unexpectedly ({:?}), rebooting", res);
    od_esp32::power::reboot();
}

#[cfg(feature = "wifi")]
#[inline(never)]
fn init_wifi_device(
    display: DisplayConfiguration,
) -> Option<&'static mut od_device::SharedDevice<FRAME_CAPACITY>> {
    static WIFI_DEVICE: StaticCell<od_device::SharedDevice<FRAME_CAPACITY>> = StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::validate_display(display) {
        Ok(validated) => {
            let dev = WIFI_DEVICE.init_with(|| od_device::SharedDevice::from_validated(validated));
            dev.set_shared_etag(&SHARED_COMMITTED_ETAG);
            Some(dev)
        }
        Err(err) => {
            esp_println::println!("wifi: device init failed: {:?}", err);
            None
        }
    }
}

#[cfg(feature = "wifi")]
type SharedBlePersistence = SharedConfigPersistence<
    'static,
    embassy_sync::blocking_mutex::raw::NoopRawMutex,
    &'static mut X4ConfigPersistence<'static>,
    X4BleHooks,
>;

#[cfg(feature = "wifi")]
struct WifiServerInputs {
    wifi: esp_hal::peripherals::WIFI<'static>,
    creds: crate::wifi::WifiCredentials,
    ble_mac: [u8; 6],
    display: DisplayConfiguration,
    device: &'static mut od_device::SharedDevice<FRAME_CAPACITY>,
    sink: LeasedDisplaySink<'static, X4DisplaySink>,
    control: SharedWifiControl,
    ota_sink: crate::ota::EspOtaSink,
}

#[cfg(feature = "wifi")]
#[embassy_executor::task]
async fn wifi_server_task(inputs: &'static mut Option<WifiServerInputs>) {
    let Some(mut inputs) = inputs.take() else {
        return;
    };
    crate::wifi::run_wifi_server(
        inputs.wifi,
        inputs.creds,
        inputs.ble_mac,
        inputs.display,
        inputs.device,
        &mut inputs.sink,
        &mut inputs.control,
        &mut inputs.ota_sink,
    )
    .await;
}

struct BlePeripheralInputs {
    stack: &'static od_device_ble::BleStack<'static, X4Controller>,
    app_cfg: od_device_ble::ApplicationConfiguration<'static>,
    device: &'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>,
    #[cfg(feature = "wifi")]
    sink: LeasedDisplaySink<'static, X4DisplaySink>,
    #[cfg(not(feature = "wifi"))]
    sink: X4DisplaySink,
    #[cfg(feature = "wifi")]
    persistence: &'static mut SharedBlePersistence,
    #[cfg(not(feature = "wifi"))]
    persistence: &'static mut X4ConfigPersistence<'static>,
    ota_sink: crate::ota::EspOtaSink,
}

#[embassy_executor::task]
async fn ble_peripheral_task(inputs: &'static mut Option<BlePeripheralInputs>) {
    let Some(inputs) = inputs.take() else {
        od_esp32::power::reboot();
    };
    od_device_ble::run_peripheral_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
        inputs.stack,
        inputs.app_cfg,
        inputs.device,
        inputs.sink,
        inputs.persistence,
        inputs.ota_sink,
    )
    .await;
}

#[inline(never)]
fn init_ble_stack_static(
    controller: X4Controller,
    random_address: Option<[u8; 6]>,
) -> &'static od_device_ble::BleStack<'static, X4Controller> {
    static HOST_RESOURCES: StaticCell<od_device_ble::BleHostResources> = StaticCell::new();
    let resources = HOST_RESOURCES.init_with(od_device_ble::BleHostResources::new);
    static BLE_STACK: StaticCell<od_device_ble::BleStack<'static, X4Controller>> =
        StaticCell::new();
    BLE_STACK.init(od_device_ble::init_ble_stack(
        controller,
        resources,
        random_address,
    ))
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    spawner: embassy_executor::Spawner,
    controller: X4Controller,
    #[cfg(feature = "wifi")] wifi_periph: esp_hal::peripherals::WIFI<'static>,
    spi: X4SpiDevice,
    spi2: Option<X4SpiDevice>,
    dc: esp_hal::gpio::Output<'static>,
    rst: esp_hal::gpio::Output<'static>,
    busy: esp_hal::gpio::Input<'static>,
    power_gate: od_esp32::power::EspPanelPowerGate,
    stage: &'static mut [u8],
    boot: &'static mut BootConfig<'static>,
) {
    let crypto = boot.persistence.hooks.crypto;
    let hw_sha = crypto.crypto.sha256();
    let active_slice = boot.current_config();
    // ESP32-C3 advertised BLE MAC from esp-hal (matches esp-radio BT address).
    let mut mac = [0u8; 6];
    mac.copy_from_slice(
        esp_hal::efuse::interface_mac_address(esp_hal::efuse::InterfaceMacAddress::Bluetooth)
            .as_bytes(),
    );
    static DEFAULT_BLE_NAME: StaticCell<[u8; 8]> = StaticCell::new();
    let default_name: &'static str = {
        let buf = DEFAULT_BLE_NAME.init([0u8; 8]);
        od_device::boot_screen::format_default_ble_name(mac, buf)
    };
    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: default_name,
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Esp32,
        panel_ic_type: X4_PANEL_IC_TYPE,
        board: Some("x4"),
        config_blob: active_slice,
        random_address: None,
    };

    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_slice);
    let boot_key = sec_cfg.boot_display_key();
    let boot_info = od_device::boot_screen::BootScreenInfo {
        name: app_cfg.name,
        mac,
        board: app_cfg.board.unwrap_or("x4"),
        target: "ESP32-C3",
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
        esp_println::println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let active_len = active_slice.len();
    app_cfg.apply_config(active_slice);
    esp_println::println!(
        "flex config active_len={} default_len={} parse_ok={} color_scheme={}",
        active_len,
        boot.default_len,
        od_proto::config::FlexEnvelope::parse(active_slice).is_ok(),
        app_cfg.display.color_scheme
    );
    // Borrowed static inflater for compressed Flex drive modes/LUTs (`OD-179`).
    static FLEX_INFLATER: ConstStaticCell<BoundedZlibInflater> =
        ConstStaticCell::new(BoundedZlibInflater::new());
    let (audit_sck, audit_mosi, audit_busy, audit_switched_rail) = power_gate.idle_audit_pins();
    let mut sink =
        FlexDisplaySink::with_power_gate(spi, dc, rst, busy, power_gate, stage, active_slice)
            .with_optional_secondary_spi(spi2)
            .with_inflater(FLEX_INFLATER.take())
            .with_telemetry(&TELEMETRY);
    let boot_display = app_cfg
        .display
        .for_boot_screen(sink.has_color_scheme(wire::ColorScheme::Gray4 as u8));
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    sink.power_off_idle().await;
    esp_println::println!(
        "{}",
        od_esp32::power::audit_idle_peripherals(
            audit_sck,
            audit_mosi,
            audit_busy,
            audit_switched_rail,
        )
    );
    let Some(device) = init_shared_device(app_cfg.display) else {
        esp_println::println!("ble: shared device init failed, rebooting");
        od_esp32::power::reboot();
    };
    let stack = init_ble_stack_static(controller, app_cfg.random_address);
    od_device_ble::restore_persisted_bond(stack, &mut boot.persistence).await;
    match ble_runner_task(stack) {
        Ok(token) => spawner.spawn(token),
        Err(err) => {
            esp_println::println!("ble: runner task spawn failed: {:?}, rebooting", err);
            od_esp32::power::reboot();
        }
    }
    static OTA_SLOT: StaticCell<od_device::ota::OtaSlotGuard> = StaticCell::new();
    let ota_slot = OTA_SLOT.init(od_device::ota::OtaSlotGuard::new());
    #[cfg(feature = "wifi")]
    {
        static SINK_POOL: StaticCell<SharedDisplayPool<X4DisplaySink>> = StaticCell::new();
        let sink_pool = SINK_POOL.init(SharedDisplayPool::new(sink));
        let Some((ble_sink, wifi_sink)) = sink_pool.try_split() else {
            od_esp32::power::reboot();
        };
        static PERSISTENCE_MUTEX: StaticCell<
            embassy_sync::mutex::Mutex<
                embassy_sync::blocking_mutex::raw::NoopRawMutex,
                &'static mut X4ConfigPersistence<'static>,
            >,
        > = StaticCell::new();
        let persistence_mutex =
            PERSISTENCE_MUTEX.init(embassy_sync::mutex::Mutex::new(&mut boot.persistence));

        static BLE_PERSISTENCE: StaticCell<SharedBlePersistence> = StaticCell::new();
        let ble_persistence = BLE_PERSISTENCE.init(SharedConfigPersistence::new(
            persistence_mutex,
            X4BleHooks {
                active_config: active_slice,
                crypto,
            },
        ));
        if let Some(creds) = crate::wifi::extract_wifi_config(active_slice) {
            if let Some(wifi_device) = init_wifi_device(app_cfg.display) {
                static WIFI_INPUTS: StaticCell<Option<WifiServerInputs>> = StaticCell::new();
                let wifi_inputs = WIFI_INPUTS.init_with(|| {
                    Some(WifiServerInputs {
                        wifi: wifi_periph,
                        creds,
                        ble_mac: mac,
                        display: app_cfg.display,
                        device: wifi_device,
                        sink: wifi_sink,
                        control: SharedWifiControl {
                            mutex: persistence_mutex,
                            hooks: X4BleHooks {
                                active_config: active_slice,
                                crypto,
                            },
                            ident: od_device::control::DeviceIdentConfig {
                                display: app_cfg.display,
                                target: app_cfg.target,
                                panel_ic_type: app_cfg.panel_ic_type,
                                board: app_cfg.board,
                            },
                        },
                        ota_sink: crate::ota::EspOtaSink::probe_for_transport(ota_slot, 2, hw_sha),
                    })
                });
                match wifi_server_task(wifi_inputs) {
                    Ok(token) => spawner.spawn(token),
                    Err(err) => esp_println::println!("wifi: task spawn failed: {:?}", err),
                }
            }
        }
        static BLE_INPUTS: StaticCell<Option<BlePeripheralInputs>> = StaticCell::new();
        let ble_inputs = BLE_INPUTS.init_with(|| {
            Some(BlePeripheralInputs {
                stack,
                app_cfg,
                device,
                sink: ble_sink,
                persistence: ble_persistence,
                ota_sink: crate::ota::EspOtaSink::probe_for_transport(ota_slot, 1, hw_sha),
            })
        });
        match ble_peripheral_task(ble_inputs) {
            Ok(token) => spawner.spawn(token),
            Err(err) => {
                esp_println::println!("ble: peripheral task spawn failed: {:?}, rebooting", err);
                od_esp32::power::reboot();
            }
        }
    }
    #[cfg(not(feature = "wifi"))]
    {
        static BLE_INPUTS: StaticCell<Option<BlePeripheralInputs>> = StaticCell::new();
        let ble_inputs = BLE_INPUTS.init_with(|| {
            Some(BlePeripheralInputs {
                stack,
                app_cfg,
                device,
                sink,
                persistence: &mut boot.persistence,
                ota_sink: crate::ota::EspOtaSink::probe_for_transport(ota_slot, 1, hw_sha),
            })
        });
        match ble_peripheral_task(ble_inputs) {
            Ok(token) => spawner.spawn(token),
            Err(err) => {
                esp_println::println!("ble: peripheral task spawn failed: {:?}, rebooting", err);
                od_esp32::power::reboot();
            }
        }
    }
}
