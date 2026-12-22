#![no_std]

//! Shared Trouble BLE application for the named device targets.

#[cfg(feature = "bonding")]
pub mod bond;
mod gatt_reply;
#[cfg(feature = "bonding")]
pub mod offline_erase;
mod persistence;

pub use persistence::{
    AsyncBondSector, BleRuntimeHooks, ConfigCommitError, ConfigPersistence, NoopConfigPersistence,
    SharedConfigPersistence,
};

use gatt_reply::{
    notify_or_teardown, seal_and_notify_or_teardown, stream_protected_config_read,
    teardown_session, try_notify_bounded, ReplyProtection,
};

use bt_hci::cmd::le::{LeReadLocalSupportedFeatures, LeReadPhy, LeSetDataLength, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use core::cell::{Cell, RefCell};
use embassy_futures::join::join;
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use od_device::ota::{NoopOtaSink, OtaAction, OtaReceiver, OtaSink};
use od_device::storage::ConfigWriteReassembler;
use od_device::{
    DeviceError, DeviceLogger, DevicePacket, DeviceReply, DisplayConfiguration, DisplaySink,
    LoggingSink, PartialRect, RefreshMode, SharedDevice, MAX_DEVICE_REPLY_LEN,
};
#[cfg(test)]
use od_proto::config_read::NEXT_DATA_LEN;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::response::{EncodeError, ResponseEncoder};
use static_cell::StaticCell;
use trouble_host::prelude::*;

#[cfg(feature = "bonding")]
pub use bt_hci::param::{AddrKind, BdAddr};
pub use trouble_host::prelude::{Controller, DefaultPacketPool, ExternalController, PacketPool};
#[cfg(feature = "bonding")]
pub use trouble_host::{
    prelude::SecurityLevel, Address, BondInformation, Identity, IdentityResolvingKey, LongTermKey,
};

const MAX_CONNECTIONS: usize = 1;
const MAX_BONDS: usize = 2;
const CHARACTERISTIC_CAPACITY: usize = 244;

/// Private OD-139 read, pinned in devices/xteink-x4/SLEEP-TRIAL.md.
#[cfg(feature = "sleep-trace")]
pub const CMD_SLEEP_TRACE: u8 = 0xA4;
const OPENDISPLAY_BLE_SERVICE_UUID_16: u16 = 0x2446;
#[cfg(test)]
const MAX_PROBE_REPLY_LEN: usize = 128;
#[cfg(test)]
const MAX_CONFIG_CHUNK_FRAME_LEN: usize = 6 + NEXT_DATA_LEN;
/// Shared per-session 4 KiB scratch buffer reused across mutually exclusive
/// protocol phases: display image inflate, `CMD_CONFIG_WRITE` reassembly
/// (`<= 4096 B`), and OTA flash-page staging (`<= 4096 B`).
const SESSION_SCRATCH_LEN: usize = 4096;
/// Wire-frame staging buffer used ONLY while `DisplaySink::begin_frame()` wakes
/// the display rail and controller. Stores raw `[len: u16, frame...]` records
/// (`<= 244 B` each), holding ~48 full-MTU packets (~12 KiB of compressed wire
/// data) regardless of panel resolution or compression ratio while keeping the
/// steady-state streaming hot path 100% zero-copy.
const PRE_INIT_WIRE_STAGE_LEN: usize = 12 * 1024;
/// Maximum interval without an accepted upload command or completed image.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Gratuitous Pipe SACK idle delay when `ack_every > 1` leaves unacknowledged frames.
const PIPE_IDLE_SACK_DELAY: Duration = Duration::from_millis(75);
/// Delay before resetting after `CMD_CONFIG_WRITE` or `CMD_REBOOT` so BLE ACK flushes.
const REBOOT_FLUSH_DELAY: Duration = Duration::from_millis(150);
pub use od_device::control::{
    build_msd_payload, build_msd_payload_from, MsdTelemetry, TransferTimings, TransferTransport,
    MSD_CHIP_TEMPERATURE_INDEX, MSD_EXTRA_DYNAMIC_LEN, MSD_PAYLOAD_LEN, MSD_STATUS_BYTE_INDEX,
};
/// Minimum RSSI (dBm) required before requesting 2M PHY so marginal proxy links stay on 1M.
const PHY_2M_MIN_RSSI_DBM: i8 = -75;
/// Idle time without GATT command writes or an active upload before relaxing connection interval.
const CONN_IDLE_RELAX_DELAY: Duration = Duration::from_secs(10);
/// Timeout for L2CAP connection parameter updates without stalling initial DLE/PHY tuning.
const CONN_PARAM_UPDATE_TIMEOUT: Duration = Duration::from_millis(600);
/// Fast BLE advertising boost (20–30 ms) during post-boot, post-disconnect, and button-press windows,
/// matching upstream OpenDisplay.
const ADV_INTERVAL_FAST_MIN: Duration = Duration::from_millis(20);
const ADV_INTERVAL_FAST_MAX: Duration = Duration::from_millis(30);
/// Idle BLE advertising interval (1 s), matching upstream OpenDisplay's 1,000 ms ceiling while
/// staying inside Linux's hardcoded 2 s `HCI_LE_CONN_TIMEOUT` and Apple's 1,285 ms guideline.
const ADV_INTERVAL_IDLE: Duration = Duration::from_secs(1);
/// Duration of the fast advertising boost before relaxing to `ADV_INTERVAL_IDLE`.
const ADV_FAST_WINDOW: Duration = Duration::from_secs(3);

static MSD_TELEMETRY_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Notify the BLE advertising loop that live MSD telemetry (buttons, battery, temperature) changed.
pub fn notify_msd_telemetry_changed() {
    MSD_TELEMETRY_CHANGED.signal(());
}

fn advertising_params(fast: bool) -> AdvertisementParameters {
    let (interval_min, interval_max) = if fast {
        (ADV_INTERVAL_FAST_MIN, ADV_INTERVAL_FAST_MAX)
    } else {
        (ADV_INTERVAL_IDLE, ADV_INTERVAL_IDLE)
    };
    AdvertisementParameters {
        interval_min,
        interval_max,
        ..Default::default()
    }
}

fn is_upload_start_opcode(cmd_lo: u8) -> bool {
    matches!(
        cmd_lo,
        x if x == wire::CMD_DIRECT_WRITE_START as u8
            || x == wire::CMD_PIPE_WRITE_START as u8
            || x == wire::CMD_PARTIAL_WRITE_START as u8
            || x == wire::CMD_DRIVE_WRITE_START as u8
    )
}

fn active_conn_params() -> RequestedConnParams {
    RequestedConnParams {
        min_connection_interval: Duration::from_micros(7500),
        max_connection_interval: Duration::from_micros(11250),
        max_latency: 0,
        min_event_length: Duration::from_micros(7500),
        max_event_length: Duration::from_micros(7500),
        supervision_timeout: Duration::from_secs(4),
    }
}

fn idle_conn_params() -> RequestedConnParams {
    RequestedConnParams {
        // Idle links wake the radio about every 0.75 s: max interval x (1 + latency). A 150 ms
        // interval keeps each GATT round trip short enough for discovery and commands to finish
        // promptly (a ~1 s interval made new connections time out in service discovery), while
        // staying inside Apple's accessory rules: interval_max x (latency + 1) <= 2 s,
        // interval_min + 15 ms <= interval_max, and 3 x that product < supervision timeout <= 6 s.
        min_connection_interval: Duration::from_millis(100),
        max_connection_interval: Duration::from_millis(150),
        max_latency: 4,
        min_event_length: Duration::from_millis(0),
        max_event_length: Duration::from_millis(0),
        supervision_timeout: Duration::from_secs(5),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LinkInfo {
    rssi_dbm: i8,
    tx_phy: u8,
    rx_phy: u8,
    last_active: Option<Instant>,
    upload_active: bool,
}

struct LinkMonitor {
    info: Cell<LinkInfo>,
    waker: RefCell<Option<core::task::Waker>>,
}

impl LinkMonitor {
    fn new(now: Instant) -> Self {
        Self {
            info: Cell::new(LinkInfo {
                last_active: Some(now),
                ..LinkInfo::default()
            }),
            waker: RefCell::new(None),
        }
    }

    fn record_activity(&self, upload_active: bool) {
        let mut info = self.info.get();
        info.last_active = Some(Instant::now());
        info.upload_active = upload_active;
        self.info.set(info);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
    }

    fn record_rssi(&self, rssi_dbm: i8) {
        let mut info = self.info.get();
        info.rssi_dbm = rssi_dbm;
        self.info.set(info);
    }

    fn record_phy(&self, tx: PhyKind, rx: PhyKind) {
        let mut info = self.info.get();
        info.tx_phy = phy_to_mbps(tx);
        info.rx_phy = phy_to_mbps(rx);
        self.info.set(info);
    }

    fn seed_phy_if_unset(&self, tx: PhyKind, rx: PhyKind) {
        let mut info = self.info.get();
        if info.tx_phy == 0 {
            info.tx_phy = phy_to_mbps(tx);
            info.rx_phy = phy_to_mbps(rx);
            self.info.set(info);
        }
    }

    fn snapshot(&self) -> LinkInfo {
        self.info.get()
    }

    async fn wait_for_activity(&self) {
        core::future::poll_fn(|cx| {
            let info = self.info.get();
            let last_active = info.last_active.unwrap_or_else(Instant::now);
            if info.upload_active || last_active.elapsed() < CONN_IDLE_RELAX_DELAY {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }

    async fn wait_until_not_uploading(&self) {
        core::future::poll_fn(|cx| {
            if !self.info.get().upload_active {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }
}

fn phy_to_mbps(phy: PhyKind) -> u8 {
    match phy {
        PhyKind::Le2M => 2,
        PhyKind::Le1M | PhyKind::LeCoded | PhyKind::LeCodedS2 => 1,
    }
}

pub fn build_read_msd_reply(telemetry: MsdTelemetry) -> [u8; 4 + MSD_PAYLOAD_LEN] {
    let mut reply = [0u8; 4 + MSD_PAYLOAD_LEN];
    let _ = od_device::control::encode_msd_reply(&build_msd_payload_from(telemetry), &mut reply);
    reply
}

#[gatt_server]
struct Server {
    display: DisplayService,
}

#[gatt_service(uuid = "2446")]
struct DisplayService {
    #[characteristic(uuid = "2446", write, write_without_response, notify)]
    command: heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
}

/// Device identity and display data injected by the platform application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplicationConfiguration<'a> {
    pub name: &'static str,
    pub display: DisplayConfiguration,
    pub target: FirmwareTarget,
    pub panel_ic_type: u16,
    pub board: Option<&'static str>,
    pub config_blob: &'a [u8],
    /// Optional 6-byte static random BLE device address (little-endian, MSB top 2 bits `0b11`).
    /// Required on Nordic SoftDevice Controller (`nrf-sdc`) which has no public BD_ADDR.
    pub random_address: Option<[u8; 6]>,
}

impl<'a> ApplicationConfiguration<'a> {
    /// Apply the same boot blob used by the display sink and CONFIG_READ.
    pub fn apply_config(&mut self, blob: &'a [u8]) {
        self.config_blob = blob;
        if let Some(profile) = od_device::DisplayProfile::from_blob(blob) {
            self.display = profile.display;
            self.panel_ic_type = profile.panel_ic_type;
        }
    }
}

/// Encode `CMD_READ_IDENT` (`0x0046`) reply for the configured device.
pub fn encode_ident_reply(
    config: &ApplicationConfiguration<'_>,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    od_device::control::encode_ident_reply(
        &od_device::control::DeviceIdentConfig {
            display: config.display,
            target: config.target,
            panel_ic_type: config.panel_ic_type,
            board: config.board,
        },
        out,
    )
}

/// Encode `CMD_FIRMWARE_VERSION` (`0x0043`) reply.
pub fn encode_fw_version_reply(out: &mut [u8]) -> Result<usize, EncodeError> {
    od_device::control::encode_fw_version_reply(out)
}

/// Number of `CMD_CONFIG_READ` (`0x0040`) notification chunks required for `blob_len`.
pub const fn config_read_chunk_count(blob_len: usize) -> u16 {
    od_device::control::config_read_chunk_count(blob_len)
}

/// Encode one `CMD_CONFIG_READ` (`0x0040`) notification chunk from `blob`.
pub fn encode_config_chunk(
    blob: &[u8],
    chunk_index: u16,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    od_device::control::encode_config_chunk(blob, chunk_index, out)
}

/// Controller capabilities required for link-speed tuning
/// (`update_connection_params` + DLE + margin-aware 2M PHY).
pub trait LinkController:
    Controller
    + ControllerCmdSync<LeReadLocalSupportedFeatures>
    + ControllerCmdSync<LeSetDataLength>
    + ControllerCmdSync<LeReadPhy>
    + ControllerCmdAsync<LeSetPhy>
{
}

impl<T> LinkController for T where
    T: Controller
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + ControllerCmdSync<LeSetDataLength>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdAsync<LeSetPhy>
{
}

fn advertising_deadline(
    deadline: Instant,
    previous_press: u8,
    telemetry: MsdTelemetry,
    now: Instant,
) -> Instant {
    if telemetry.loop_counter != previous_press {
        now + ADV_FAST_WINDOW
    } else {
        deadline
    }
}

async fn wait_telemetry_changed<P: ConfigPersistence>(persistence: &P, initial: MsdTelemetry) {
    let initial_payload = build_msd_payload_from(initial);
    loop {
        if build_msd_payload_from(persistence.msd_telemetry()) != initial_payload {
            return;
        }
        MSD_TELEMETRY_CHANGED.wait().await;
    }
}

/// Flags (3 B) + manufacturer data (2 B header + 2 B company + payload) leave this much of the
/// 31-byte advertising packet for the name's AD structure (2 B header + name bytes).
fn encode_advertising_data(
    name: &str,
    telemetry: MsdTelemetry,
    adv_out: &mut [u8; 31],
    scan_out: &mut [u8; 31],
) -> (usize, usize) {
    let msd = build_msd_payload_from(telemetry);
    let flags = AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED);
    let manufacturer = AdStructure::ManufacturerSpecificData {
        company_identifier: od_proto::identity::MANUFACTURER_ID,
        payload: &msd,
    };
    // The complete name goes in the advertisement when it fits (passive scanners see it).
    // Otherwise the advertisement carries as much of it as fits, flagged as shortened, and the
    // scan response (always) carries the complete name for active scanners.
    let adv_len = match AdStructure::encode_slice(
        &[
            flags,
            manufacturer,
            AdStructure::CompleteLocalName(name.as_bytes()),
        ],
        adv_out,
    ) {
        Ok(len) => len,
        Err(_) => {
            let bare = AdStructure::encode_slice(&[flags, manufacturer], adv_out).unwrap_or(0);
            let room = adv_out
                .len()
                .saturating_sub(bare)
                .saturating_sub(AD_HEADER_LEN);
            let shortened = &name.as_bytes()[..floor_char_boundary(name, room)];
            if shortened.is_empty() {
                bare
            } else {
                AdStructure::encode_slice(
                    &[
                        flags,
                        manufacturer,
                        AdStructure::ShortenedLocalName(shortened),
                    ],
                    adv_out,
                )
                .unwrap_or(bare)
            }
        }
    };
    let services = [OPENDISPLAY_BLE_SERVICE_UUID_16.to_le_bytes()];
    let scan_len = AdStructure::encode_slice(
        &[
            AdStructure::CompleteServiceUuids16(&services),
            AdStructure::CompleteLocalName(name.as_bytes()),
        ],
        scan_out,
    )
    .or_else(|_| {
        AdStructure::encode_slice(&[AdStructure::CompleteServiceUuids16(&services)], scan_out)
    })
    .unwrap_or(0);
    (adv_len, scan_len)
}

/// Length byte plus AD type byte in front of every AD structure.
const AD_HEADER_LEN: usize = 2;

/// Largest prefix length `<= max` that ends on a UTF-8 character boundary.
fn floor_char_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Run the shared BLE peripheral application using a [`DeviceLogger`] and read-only config.
pub async fn run<const FRAME: usize, C: Controller, L: DeviceLogger>(
    controller: C,
    config: ApplicationConfiguration<'_>,
    logger: L,
) {
    let persistence = NoopConfigPersistence::new(config.config_blob);
    run_with_sink_impl::<FRAME, _, _, _>(
        controller,
        config,
        LoggingSink::new(logger),
        persistence,
        false,
    )
    .await;
}

/// Run the shared BLE peripheral application with a fallible async [`DisplaySink`],
/// persistent config/reboot handler, and fast BLE link tuning (7.5–15 ms interval + DLE).
pub fn run_with_sink<
    'a,
    const FRAME: usize,
    C: LinkController + 'a,
    S: DisplaySink + 'a,
    P: ConfigPersistence + 'a,
>(
    controller: C,
    config: ApplicationConfiguration<'a>,
    sink: S,
    persistence: P,
) -> impl core::future::Future<Output = ()> + 'a {
    run_with_sink_tuned::<FRAME, _, _, _, _>(controller, config, sink, persistence, NoopOtaSink)
}

/// Run the shared BLE peripheral application with a fallible async [`DisplaySink`],
/// persistent config/reboot handler, fast BLE link tuning, and Unified BLE OTA [`OtaSink`].
pub fn run_with_sink_and_ota<
    'a,
    const FRAME: usize,
    C: LinkController + 'a,
    S: DisplaySink + 'a,
    P: ConfigPersistence + 'a,
    O: OtaSink + 'a,
>(
    controller: C,
    config: ApplicationConfiguration<'a>,
    sink: S,
    persistence: P,
    ota_sink: O,
) -> impl core::future::Future<Output = ()> + 'a {
    run_with_sink_tuned::<FRAME, _, _, _, _>(controller, config, sink, persistence, ota_sink)
}

/// Static host packet-pool and connection storage for [`init_ble_stack`].
pub type BleHostResources = HostResources<DefaultPacketPool, MAX_CONNECTIONS, MAX_BONDS>;

/// Built TrouBLE BLE stack handle shared between a runner task and a peripheral task.
pub type BleStack<'a, C> = Stack<'a, C, DefaultPacketPool>;

/// Build a TrouBLE BLE stack in a non-inlined synchronous helper so its P-256
/// initialization temporaries stay out of async poll frames on constrained MCUs.
pub fn init_ble_stack<'a, C: Controller>(
    controller: C,
    resources: &'a mut BleHostResources,
    random_address: Option<[u8; 6]>,
) -> BleStack<'a, C> {
    build_ble_stack(controller, resources, random_address)
}

/// Restore all persisted BLE bonds from `persistence` into `stack` at startup.
///
/// Reports stack insertion failures through `on_ble_status` without logging any
/// key material or peer address. Returns the number of bonds restored.
#[cfg(feature = "bonding")]
pub async fn restore_persisted_bond<C: Controller, P: ConfigPersistence>(
    stack: &BleStack<'_, C>,
    persistence: &mut P,
) -> usize {
    let bonds = persistence.load_bonds().await;
    let mut restored = 0usize;
    for bond in bonds {
        match stack.add_bond_information(bond) {
            Ok(()) => restored += 1,
            Err(err) => {
                persistence.on_ble_status(format_args!("bond restore failed: {err:?}"));
            }
        }
    }
    restored
}

/// Persist a newly paired BLE bond if writes are currently permitted.
///
/// Propagates storage and write-gate failures honestly and reports them through
/// `on_ble_status` without logging any key material or peer address.
#[cfg(feature = "bonding")]
pub async fn persist_pairing_bond<P: ConfigPersistence>(
    persistence: &mut P,
    bond: &BondInformation,
) -> Result<(), ConfigCommitError> {
    if !persistence.allow_write() {
        persistence.on_ble_status(format_args!("bond save skipped: write disallowed"));
        return Err(ConfigCommitError::Busy);
    }
    match persistence.save_bond(bond).await {
        Ok(()) => Ok(()),
        Err(err) => {
            persistence.on_ble_status(format_args!("bond save failed: {err:?}"));
            Err(err)
        }
    }
}

/// Run only the BLE peripheral accept + GATT service loop against a caller-owned
/// [`BleStack`] (typically paired with a separate Embassy task polling
/// `stack.runner().run().await`). Eliminates the combined `join(...)` future copy
/// on small-RAM MCUs and ESLs.
pub fn run_peripheral_with_device_and_ota<
    'a,
    const FRAME: usize,
    C: LinkController + 'a,
    S: DisplaySink + 'a,
    P: ConfigPersistence + 'a,
    O: OtaSink + 'a,
>(
    stack: &'a BleStack<'a, C>,
    config: ApplicationConfiguration<'a>,
    device: &'a RefCell<SharedDevice<FRAME>>,
    sink: S,
    persistence: P,
    ota_sink: O,
) -> impl core::future::Future<Output = ()> + 'a {
    run_peripheral_loop::<FRAME, _, _, _, _>(stack, config, device, sink, persistence, ota_sink)
}

/// Run the shared BLE peripheral application using caller-owned [`SharedDevice`] storage
/// (e.g. from a `StaticCell`), keeping the receiver and inflater out of the async future
/// and preventing multi-kilobyte future copies on constrained MCU stacks.
pub fn run_with_device_and_ota<
    'a,
    const FRAME: usize,
    C: LinkController + 'a,
    S: DisplaySink + 'a,
    P: ConfigPersistence + 'a,
    O: OtaSink + 'a,
>(
    controller: C,
    config: ApplicationConfiguration<'a>,
    device: &'a RefCell<SharedDevice<FRAME>>,
    sink: S,
    persistence: P,
    ota_sink: O,
) -> impl core::future::Future<Output = ()> + 'a {
    run_with_device_tuned::<FRAME, _, _, _, _>(
        controller,
        config,
        device,
        sink,
        persistence,
        ota_sink,
    )
}

/// Initialize a static byte buffer to all zeroes directly in `.bss` without
/// materializing an `N`-byte `[0u8; N]` temporary on the caller's stack.
#[allow(clippy::mut_from_ref)]
fn init_zeroed_array<const N: usize>(cell: &'static StaticCell<[u8; N]>) -> &'static mut [u8; N] {
    let slot = cell.uninit();
    // SAFETY: `[u8; N]` is valid for all-zero bit patterns, and `StaticCell::uninit`
    // guarantees exclusive access to this static slot.
    unsafe {
        slot.as_mut_ptr().write_bytes(0, 1);
        slot.assume_init_mut()
    }
}

async fn run_with_sink_impl<
    const FRAME: usize,
    C: Controller,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    controller: C,
    config: ApplicationConfiguration<'_>,
    mut sink: S,
    mut persistence: P,
    _tune_link: bool,
) {
    static HOST_RESOURCES_PLAIN: StaticCell<
        HostResources<DefaultPacketPool, MAX_CONNECTIONS, MAX_BONDS>,
    > = StaticCell::new();
    let resources = HOST_RESOURCES_PLAIN.init_with(HostResources::new);
    let stack = build_ble_stack(controller, resources, config.random_address);
    #[cfg(feature = "bonding")]
    restore_persisted_bond(&stack, &mut persistence).await;
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let Ok(server) = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: config.name,
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    })) else {
        return;
    };

    let Ok(shared_device) = SharedDevice::<FRAME>::new(config.display) else {
        return;
    };
    static SESSION_SCRATCH_PLAIN: StaticCell<[u8; SESSION_SCRATCH_LEN]> = StaticCell::new();
    let session_scratch = init_zeroed_array(&SESSION_SCRATCH_PLAIN);
    static WIRE_STAGE_PLAIN: StaticCell<[u8; PRE_INIT_WIRE_STAGE_LEN]> = StaticCell::new();
    let wire_stage = init_zeroed_array(&WIRE_STAGE_PLAIN);
    static OTA_RX_PLAIN: StaticCell<OtaReceiver> = StaticCell::new();
    let ota_rx = OTA_RX_PLAIN.init_with(OtaReceiver::default);
    let device = RefCell::new(shared_device);
    let _ = join(runner.run(), async {
        persistence.mark_healthy().await;
        persistence.on_ble_status(format_args!("mark_healthy done, starting adv"));
        let mut adv_logged = false;
        let mut startup = AdvStartupSupervisor::new(Instant::now());
        let mut ready = ReadyToAdvertise::initial();
        loop {
            let (connection, active) = accept_next_connection(
                ready,
                &mut peripheral,
                &server,
                config.name,
                &mut persistence,
                &mut adv_logged,
                &mut startup,
            )
            .await;
            #[cfg(feature = "bonding")]
            let _ = connection.raw().set_bondable(true);
            persistence.on_ble_connected(true);
            let monitor = LinkMonitor::new(Instant::now());
            let mut ota_sink = NoopOtaSink;
            let disconnect_state = serve_client::<_, _, _, FRAME>(
                &connection,
                &server.display.command,
                config,
                &device,
                &mut sink,
                &mut persistence,
                &mut ota_sink,
                ota_rx,
                &monitor,
                &mut startup,
                session_scratch,
                wire_stage,
            )
            .await;
            ready = drain_disconnect(connection, active, disconnect_state).await;
            persistence.on_ble_connected(false);
            if ready.confirmed_offline {
                persistence.on_ble_offline().await;
            }
        }
    })
    .await;
}

// Keep Trouble's synchronous initialization, including its P-256 temporaries,
// out of the larger async application poll frame on embedded targets.
#[inline(never)]
fn build_ble_stack<C: Controller>(
    controller: C,
    resources: &mut HostResources<DefaultPacketPool, MAX_CONNECTIONS, MAX_BONDS>,
    random_address: Option<[u8; 6]>,
) -> Stack<'_, C, DefaultPacketPool> {
    let builder = trouble_host::new(controller, resources);
    match random_address {
        Some(addr) => builder
            .set_random_address(trouble_host::Address::random(addr))
            .build(),
        None => builder.build(),
    }
}

async fn run_with_sink_tuned<
    const FRAME: usize,
    C: LinkController,
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
>(
    controller: C,
    config: ApplicationConfiguration<'_>,
    sink: S,
    #[cfg_attr(not(feature = "bonding"), allow(unused_mut))] mut persistence: P,
    ota_sink: O,
) {
    let shared_device = match SharedDevice::<FRAME>::new(config.display) {
        Ok(d) => d,
        Err(err) => {
            persistence.on_ble_status(format_args!("device init failed: {err:?}"));
            return;
        }
    };
    let device = RefCell::new(shared_device);
    run_with_device_tuned::<FRAME, _, _, _, _>(
        controller,
        config,
        &device,
        sink,
        persistence,
        ota_sink,
    )
    .await;
}

async fn run_with_device_tuned<
    const FRAME: usize,
    C: LinkController,
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
>(
    controller: C,
    config: ApplicationConfiguration<'_>,
    device: &RefCell<SharedDevice<FRAME>>,
    sink: S,
    #[cfg_attr(not(feature = "bonding"), allow(unused_mut))] mut persistence: P,
    ota_sink: O,
) {
    static HOST_RESOURCES_TUNED: StaticCell<BleHostResources> = StaticCell::new();
    let resources = HOST_RESOURCES_TUNED.init_with(HostResources::new);
    let stack = build_ble_stack(controller, resources, config.random_address);
    #[cfg(feature = "bonding")]
    restore_persisted_bond(&stack, &mut persistence).await;
    let mut runner = stack.runner();
    let _ = join(
        runner.run(),
        run_peripheral_loop::<FRAME, _, _, _, _>(
            &stack,
            config,
            device,
            sink,
            persistence,
            ota_sink,
        ),
    )
    .await;
}

#[inline(never)]
fn init_gatt_server(name: &'static str) -> Option<&'static Server<'static>> {
    static SERVER_TUNED: StaticCell<Server<'static>> = StaticCell::new();
    let server = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name,
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    }))
    .ok()?;
    Some(SERVER_TUNED.init(server))
}

async fn run_peripheral_loop<
    const FRAME: usize,
    C: LinkController,
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
>(
    stack: &BleStack<'_, C>,
    config: ApplicationConfiguration<'_>,
    device: &RefCell<SharedDevice<FRAME>>,
    mut sink: S,
    mut persistence: P,
    mut ota_sink: O,
) {
    let mut peripheral = stack.peripheral();
    let Some(server) = init_gatt_server(config.name) else {
        persistence.on_ble_fatal(format_args!("server init failed"));
        return;
    };

    static SESSION_SCRATCH_TUNED: StaticCell<[u8; SESSION_SCRATCH_LEN]> = StaticCell::new();
    let session_scratch = init_zeroed_array(&SESSION_SCRATCH_TUNED);
    static WIRE_STAGE_TUNED: StaticCell<[u8; PRE_INIT_WIRE_STAGE_LEN]> = StaticCell::new();
    let wire_stage = init_zeroed_array(&WIRE_STAGE_TUNED);
    static OTA_RX_TUNED: StaticCell<OtaReceiver> = StaticCell::new();
    let ota_rx = OTA_RX_TUNED.init_with(OtaReceiver::default);

    persistence.mark_healthy().await;
    persistence.on_ble_status(format_args!("mark_healthy done, starting adv"));
    let mut adv_logged = false;
    let mut startup = AdvStartupSupervisor::new(Instant::now());
    let mut ready = ReadyToAdvertise::initial();
    loop {
        let (connection, active) = accept_next_connection(
            ready,
            &mut peripheral,
            server,
            config.name,
            &mut persistence,
            &mut adv_logged,
            &mut startup,
        )
        .await;
        #[cfg(feature = "bonding")]
        let _ = connection.raw().set_bondable(true);
        persistence.on_ble_connected(true);
        let monitor = LinkMonitor::new(Instant::now());
        let disconnect_state = match select(
            serve_client::<_, _, _, FRAME>(
                &connection,
                &server.display.command,
                config,
                device,
                &mut sink,
                &mut persistence,
                &mut ota_sink,
                ota_rx,
                &monitor,
                &mut startup,
                session_scratch,
                wire_stage,
            ),
            tune_link(connection.raw(), stack, &monitor),
        )
        .await
        {
            Either::First(state) => state,
            Either::Second(()) => DisconnectState::Pending,
        };
        ready = drain_disconnect(connection, active, disconnect_state).await;
        persistence.on_ble_connected(false);
        if ready.confirmed_offline {
            persistence.on_ble_offline().await;
        }
    }
}

/// Permission to retry advertising after a drain attempt. A timeout permits
/// retrying but cannot authorize offline flash work.
struct ReadyToAdvertise {
    confirmed_offline: bool,
}

impl ReadyToAdvertise {
    const fn initial() -> Self {
        Self {
            confirmed_offline: true,
        }
    }

    fn prepare_advertising(self, startup: &mut AdvStartupSupervisor) {
        // An overdue confirmation may otherwise run before the first new
        // advertise attempt, even though we skipped on_ble_offline().
        if !self.confirmed_offline {
            startup.invalidate_stable_window();
        }
    }
}

/// Zero-sized typestate token proving a connection is active and must be
/// passed to [`drain_disconnect`] to recover [`ReadyToAdvertise`].
struct ActiveConnection(());

/// Consecutive advertising start failures before declaring BLE startup fatal
/// (~5 s at 250 ms retry cadence) so a pending OTA image can roll back instead
/// of staying unreachable while a monitor task keeps feeding the watchdog.
const MAX_STARTUP_ADV_FAILURES: u8 = 20;
/// Maximum wall-clock time from BLE bring-up until first successful advertising
/// start. Bounds an indefinitely pending `peripheral.advertise()` call even when
/// the controller never returns an error and the executor stays live.
const STARTUP_ADV_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdvStartupAction {
    None,
    FatalUnreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StartupAdvTimeout;

/// Await `peripheral.advertise(...)` bounded by `deadline` during initial BLE
/// bring-up. Once first advertising succeeds, `deadline` is `None` so later
/// advertising restarts and central waiting are never subject to the startup
/// deadline.
async fn await_advertise_with_startup_deadline<T, E, F>(
    adv_fut: F,
    deadline: Option<Instant>,
) -> Result<Result<T, E>, StartupAdvTimeout>
where
    F: core::future::Future<Output = Result<T, E>>,
{
    match deadline {
        Some(dl) => match select(adv_fut, Timer::at(dl)).await {
            Either::First(res) => Ok(res),
            Either::Second(()) => Err(StartupAdvTimeout),
        },
        None => Ok(adv_fut.await),
    }
}

/// Tracks BLE startup advertising bring-up and OTA confirmation independently
/// of flash preparation.
/// Minimum stable runtime after first successful BLE advertisement before confirming
/// boot/OTA health (`OD-97`). Matches `ADV_FAST_WINDOW` so routine boots add zero extra wakeups.
const HEALTHY_STABLE_WINDOW: Duration = ADV_FAST_WINDOW;
/// Backoff interval when `confirm_advertising_healthy()` is temporarily unsettled
/// (e.g. low battery or transient flash error), preventing any tight retry loop.
const HEALTHY_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Drain window after dropping an active `Advertiser` so `trouble-host`'s runner
/// finishes `LE Set Advertising Enable (false)` in the controller before blocking
/// flash erases execute inside `confirm_advertising_healthy()`.
const ADV_STOP_DRAIN: Duration = Duration::from_millis(50);

struct AdvStartupSupervisor {
    ever_advertised: bool,
    last_adv_ok: bool,
    next_confirm_at: Option<Instant>,
    confirmed: bool,
    consecutive_failures: u8,
    deadline: Instant,
}

impl AdvStartupSupervisor {
    fn new(started_at: Instant) -> Self {
        Self {
            ever_advertised: false,
            last_adv_ok: false,
            next_confirm_at: None,
            confirmed: false,
            consecutive_failures: 0,
            deadline: started_at + STARTUP_ADV_DEADLINE,
        }
    }

    fn startup_deadline(&self) -> Option<Instant> {
        (!self.ever_advertised).then_some(self.deadline)
    }

    /// Next wake deadline to qualify or retry the healthy milestone once advertising
    /// has started, or `None` once confirmed (or before first advertisement).
    fn confirm_deadline(&self) -> Option<Instant> {
        if self.confirmed {
            return None;
        }
        self.next_confirm_at
    }

    /// Returns `true` when advertising succeeded on the last cycle and the stable
    /// runtime (or retry backoff) deadline has elapsed, ready to confirm offline
    /// before starting the next advertising window.
    fn confirm_due(&self, now: Instant) -> bool {
        !self.confirmed
            && self.last_adv_ok
            && self.next_confirm_at.is_some_and(|target| now >= target)
    }

    fn on_advertise_ok(&mut self, now: Instant) {
        self.ever_advertised = true;
        self.last_adv_ok = true;
        self.consecutive_failures = 0;
        if !self.confirmed {
            let _ = self
                .next_confirm_at
                .get_or_insert(now + HEALTHY_STABLE_WINDOW);
        }
    }

    fn invalidate_stable_window(&mut self) {
        self.last_adv_ok = false;
        if !self.confirmed {
            self.next_confirm_at = None;
        }
    }

    fn on_confirm_result(&mut self, settled: bool, now: Instant) {
        if settled {
            self.confirmed = true;
            self.next_confirm_at = None;
        } else {
            self.next_confirm_at = Some(now + HEALTHY_RETRY_INTERVAL);
        }
    }

    fn on_advertise_err(&mut self, now: Instant) -> AdvStartupAction {
        self.last_adv_ok = false;
        if !self.confirmed {
            self.next_confirm_at = None;
        }
        if self.ever_advertised {
            return AdvStartupAction::None;
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= MAX_STARTUP_ADV_FAILURES || now >= self.deadline {
            AdvStartupAction::FatalUnreachable
        } else {
            AdvStartupAction::None
        }
    }

    fn on_advertise_timeout(&self) -> AdvStartupAction {
        if self.ever_advertised {
            AdvStartupAction::None
        } else {
            AdvStartupAction::FatalUnreachable
        }
    }
}

/// Shared advertising and connection-acceptance state machine used by both
/// untuned and tuned peripheral loops so telemetry updates, fast/idle backoff,
/// error logging, and attribute-server setup stay consistent everywhere.
async fn accept_next_connection<'stack, 'server, 'values, C: Controller, P: ConfigPersistence>(
    ready: ReadyToAdvertise,
    peripheral: &mut Peripheral<'stack, C, DefaultPacketPool>,
    server: &'server Server<'values>,
    name: &str,
    persistence: &mut P,
    adv_logged: &mut bool,
    startup: &mut AdvStartupSupervisor,
) -> (
    GattConnection<'stack, 'server, DefaultPacketPool>,
    ActiveConnection,
) {
    ready.prepare_advertising(startup);
    // Each connection attempt starts at boot or after a disconnect. Refreshing
    // the advertisement for sensor changes must preserve the original deadline.
    let mut fast_until = Instant::now() + ADV_FAST_WINDOW;
    let mut previous_press = persistence.msd_telemetry().loop_counter;
    let mut advertiser_stop_pending = false;
    loop {
        if startup.confirm_due(Instant::now()) {
            if advertiser_stop_pending {
                // Dropping `Advertiser` only queues `LeSetAdvEnable(false)` in
                // `trouble-host`'s runner; yield and wait briefly so the controller
                // finishes disabling advertising before any blocking flash erase.
                Timer::after(ADV_STOP_DRAIN).await;
            }
            let settled = persistence.confirm_advertising_healthy().await;
            startup.on_confirm_result(settled, Instant::now());
        }
        let advertised_telemetry = persistence.msd_telemetry();
        let now = Instant::now();
        fast_until = advertising_deadline(fast_until, previous_press, advertised_telemetry, now);
        previous_press = advertised_telemetry.loop_counter;
        let fast_adv = now < fast_until;
        let mut advertisement = [0; 31];
        let mut scan_data = [0; 31];
        let (advertisement_len, scan_data_len) = encode_advertising_data(
            name,
            advertised_telemetry,
            &mut advertisement,
            &mut scan_data,
        );
        let advertiser = match await_advertise_with_startup_deadline(
            peripheral.advertise(
                &advertising_params(fast_adv),
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &advertisement[..advertisement_len],
                    scan_data: &scan_data[..scan_data_len],
                },
            ),
            startup.startup_deadline(),
        )
        .await
        {
            Ok(Ok(adv)) => {
                if !*adv_logged {
                    persistence.on_ble_status(format_args!(
                        "advertising started adv_len={advertisement_len} scan_len={scan_data_len}"
                    ));
                    *adv_logged = true;
                }
                let was_unconfirmed_start = startup.confirm_deadline().is_none();
                startup.on_advertise_ok(Instant::now());
                // Align `fast_until` with the freshly armed `confirm_deadline` so
                // routine boots wake once at the exact 3 s boundary instead of twice.
                if fast_adv && was_unconfirmed_start {
                    if let Some(cd) = startup.confirm_deadline() {
                        fast_until = fast_until.max(cd);
                    }
                }
                adv
            }
            Ok(Err(err)) => {
                *adv_logged = false;
                advertiser_stop_pending = false;
                persistence.on_ble_status(format_args!("advertise failed: {err:?}"));
                if startup.on_advertise_err(Instant::now()) == AdvStartupAction::FatalUnreachable {
                    persistence.on_ble_fatal(format_args!(
                        "BLE startup advertising failed {} times",
                        MAX_STARTUP_ADV_FAILURES
                    ));
                }
                Timer::after(Duration::from_millis(250)).await;
                continue;
            }
            Err(StartupAdvTimeout) => {
                *adv_logged = false;
                advertiser_stop_pending = false;
                if startup.on_advertise_timeout() == AdvStartupAction::FatalUnreachable {
                    persistence.on_ble_fatal(format_args!(
                        "BLE startup advertising timed out after {}s",
                        STARTUP_ADV_DEADLINE.as_secs()
                    ));
                }
                Timer::after(Duration::from_millis(250)).await;
                continue;
            }
        };
        let next_timer = match (fast_adv.then_some(fast_until), startup.confirm_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let pending_conn = if let Some(deadline) = next_timer {
            match select3(
                advertiser.accept(),
                wait_telemetry_changed(persistence, advertised_telemetry),
                Timer::at(deadline),
            )
            .await
            {
                Either3::First(Ok(conn)) => {
                    advertiser_stop_pending = false;
                    conn
                }
                Either3::First(Err(err)) => {
                    *adv_logged = false;
                    advertiser_stop_pending = false;
                    startup.invalidate_stable_window();
                    persistence.on_ble_status(format_args!("accept failed: {err:?}"));
                    Timer::after(Duration::from_millis(100)).await;
                    continue;
                }
                Either3::Second(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
                Either3::Third(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
            }
        } else {
            match select(
                advertiser.accept(),
                wait_telemetry_changed(persistence, advertised_telemetry),
            )
            .await
            {
                Either::First(Ok(conn)) => {
                    advertiser_stop_pending = false;
                    conn
                }
                Either::First(Err(err)) => {
                    *adv_logged = false;
                    advertiser_stop_pending = false;
                    startup.invalidate_stable_window();
                    persistence.on_ble_status(format_args!("accept failed: {err:?}"));
                    Timer::after(Duration::from_millis(100)).await;
                    continue;
                }
                Either::Second(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
            }
        };
        match pending_conn.with_attribute_server(server) {
            Ok(connection) => return (connection, ActiveConnection(())),
            Err(err) => {
                *adv_logged = false;
                startup.invalidate_stable_window();
                persistence.on_ble_status(format_args!("gatt server attach failed: {err:?}"));
                Timer::after(Duration::from_millis(250)).await;
            }
        }
    }
}

/// Explicit evidence of whether `GattConnectionEvent::Disconnected` has already
/// been consumed from `connection.next()`.
///
/// We must not infer completion from `!connection.raw().is_connected()`: in
/// `trouble-host 0.8.0`, `request_disconnect()` immediately transitions the
/// connection out of `Connected` into `DisconnectRequest` before the controller
/// emits `HCI_Disconnection_Complete`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisconnectState {
    Pending,
    Observed,
}

async fn wait_for_disconnect_event<F, Fut>(
    state: DisconnectState,
    timeout: Duration,
    mut next_is_disconnect: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: core::future::Future<Output = bool>,
{
    if state == DisconnectState::Observed {
        return true;
    }
    matches!(
        with_timeout(timeout, async { while !next_is_disconnect().await {} }).await,
        Ok(())
    )
}

/// Wait briefly for `GattConnectionEvent::Disconnected` unless it was already
/// consumed while serving the connection. Returns `true` only on explicit event
/// confirmation.
async fn wait_for_disconnect<'stack, 'server>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    state: DisconnectState,
    timeout: Duration,
) -> bool {
    wait_for_disconnect_event(state, timeout, || async {
        matches!(
            connection.next().await,
            GattConnectionEvent::Disconnected { .. }
        )
    })
    .await
}

/// Disconnect the live BLE link, wait for `GattConnectionEvent::Disconnected`,
/// and settle a due healthy-boot/OTA confirmation offline before rebooting.
/// If the link does not disconnect within the drain budget, skip offline flash
/// work so blocking SPI flash writes never run over a live radio link.
async fn disconnect_and_confirm_before_reboot<'stack, 'server, P: ConfigPersistence>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    startup: &mut AdvStartupSupervisor,
    persistence: &mut P,
) {
    if startup.confirm_due(Instant::now()) {
        connection.raw().disconnect();
        if wait_for_disconnect(connection, DisconnectState::Pending, Duration::from_secs(2)).await {
            let settled = persistence.confirm_advertising_healthy().await;
            startup.on_confirm_result(settled, Instant::now());
        }
    }
}

/// Consume an active [`GattConnection`] and wait briefly for
/// `GattConnectionEvent::Disconnected` (unless already observed) so
/// single-connection controllers free the connection slot and callers know
/// whether offline flash maintenance is safe to run.
async fn drain_disconnect<'stack, 'server>(
    connection: GattConnection<'stack, 'server, DefaultPacketPool>,
    _active: ActiveConnection,
    disconnect_state: DisconnectState,
) -> ReadyToAdvertise {
    let confirmed =
        wait_for_disconnect(&connection, disconnect_state, Duration::from_secs(2)).await;
    drop(connection);
    ReadyToAdvertise {
        confirmed_offline: confirmed,
    }
}

async fn tune_link<C: LinkController>(
    conn: &trouble_host::connection::Connection<'_, DefaultPacketPool>,
    stack: &Stack<'_, C, DefaultPacketPool>,
    monitor: &LinkMonitor,
) {
    let _ = with_timeout(
        CONN_PARAM_UPDATE_TIMEOUT,
        conn.update_connection_params(stack, &active_conn_params()),
    )
    .await;
    let _ = with_timeout(
        Duration::from_millis(300),
        conn.update_data_length(stack, 251, 2120),
    )
    .await;
    let mut rssi_dbm = 0i8;
    if let Ok(Ok(rssi)) = with_timeout(Duration::from_millis(200), conn.rssi(stack)).await {
        rssi_dbm = rssi;
        monitor.record_rssi(rssi);
    }
    if rssi_dbm == 0 || rssi_dbm >= PHY_2M_MIN_RSSI_DBM {
        let _ = with_timeout(
            Duration::from_millis(300),
            conn.set_phy(stack, PhyKind::Le2M),
        )
        .await;
    }
    Timer::after(Duration::from_millis(150)).await;
    if monitor.snapshot().tx_phy == 0 {
        if let Ok(Ok((tx, rx))) =
            with_timeout(Duration::from_millis(200), conn.read_phy(stack)).await
        {
            monitor.seed_phy_if_unset(tx, rx);
        }
    }

    let mut relaxed = false;
    loop {
        if !relaxed {
            let info = monitor.snapshot();
            let last_active = info.last_active.unwrap_or_else(Instant::now);
            if !info.upload_active && last_active.elapsed() >= CONN_IDLE_RELAX_DELAY {
                let _ = with_timeout(
                    CONN_PARAM_UPDATE_TIMEOUT,
                    conn.update_connection_params(stack, &idle_conn_params()),
                )
                .await;
                relaxed = true;
            } else if info.upload_active {
                if conn.params().conn_interval > active_conn_params().max_connection_interval {
                    let _ = with_timeout(
                        CONN_PARAM_UPDATE_TIMEOUT,
                        conn.update_connection_params(stack, &active_conn_params()),
                    )
                    .await;
                }
                monitor.wait_until_not_uploading().await;
            } else {
                Timer::at(last_active + CONN_IDLE_RELAX_DELAY).await;
            }
        } else {
            monitor.wait_for_activity().await;
            let _ = with_timeout(
                CONN_PARAM_UPDATE_TIMEOUT,
                conn.update_connection_params(stack, &active_conn_params()),
            )
            .await;
            relaxed = false;
        }
    }
}

fn set_transfer_activity<P: ConfigPersistence>(
    monitor: &LinkMonitor,
    persistence: &mut P,
    active: bool,
) {
    monitor.record_activity(active);
    persistence.on_ble_transfer_active(active);
}

/// Abort any active upload/panel rail, flush transfer timings, and initiate
/// a local disconnect when `initiate_disconnect` is `true`.
/// Bounded FIFO of raw BLE command frames (`[len: u16 LE, bytes...]`) used
/// only during `DisplaySink::begin_frame()` so incoming `CMD_PIPE_WRITE_DATA`
/// packets can be buffered and SACKed live while the panel rail & controller wake.
struct WireStage<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> WireStage<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn has_room(&self) -> bool {
        self.buf.len().saturating_sub(self.len) >= 2 + CHARACTERISTIC_CAPACITY
    }

    fn push(&mut self, frame: &[u8]) -> bool {
        let Ok(frame_len) = u16::try_from(frame.len()) else {
            return false;
        };
        let Some(end) = self
            .len
            .checked_add(2)
            .and_then(|n| n.checked_add(frame.len()))
        else {
            return false;
        };
        if end > self.buf.len() {
            return false;
        }
        self.buf[self.len..self.len + 2].copy_from_slice(&frame_len.to_le_bytes());
        self.buf[self.len + 2..end].copy_from_slice(frame);
        self.len = end;
        true
    }

    fn next_frame(&self, cursor: &mut usize) -> Option<&[u8]> {
        if *cursor + 2 > self.len {
            return None;
        }
        let n = usize::from(u16::from_le_bytes([
            self.buf[*cursor],
            self.buf[*cursor + 1],
        ]));
        let start = *cursor + 2;
        let end = start.checked_add(n)?;
        if end > self.len {
            return None;
        }
        *cursor = end;
        Some(&self.buf[start..end])
    }
}

/// Outcome of admitting one incoming BLE packet during `DisplaySink::begin_frame()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StagedRxAction {
    /// Non-sequential or non-pipe frame parked until `begin_frame()` completes.
    Parked,
    /// In-order `CMD_PIPE_WRITE_DATA` frame staged; no SACK due yet.
    Staged,
    /// In-order `CMD_PIPE_WRITE_DATA` frame staged; caller should notify `sack_buf[..len]`
    /// and call [`StagedPipeRx::mark_sack_sent`] once transmitted.
    SendSack { len: usize },
}

/// Owns staged `CMD_PIPE_WRITE_DATA` buffering and SACK accounting during
/// `DisplaySink::begin_frame()` so `serve_client` stays focused on connection
/// lifetime, deadlines, and teardown ordering.
struct StagedPipeRx<'a> {
    stage: WireStage<'a>,
    ack_every: Option<u8>,
    next_seq: u8,
    staged_count: usize,
    since_ack: u8,
    acked_count: usize,
    parked_pkt: Option<DevicePacket>,
}

impl<'a> StagedPipeRx<'a> {
    fn new(buf: &'a mut [u8], ack_every: Option<u8>) -> Self {
        Self {
            stage: WireStage::new(buf),
            ack_every,
            next_seq: 0,
            staged_count: 0,
            since_ack: 0,
            acked_count: 0,
            parked_pkt: None,
        }
    }

    fn can_rx(&self) -> bool {
        self.ack_every.is_some() && self.parked_pkt.is_none() && self.stage.has_room()
    }

    fn record_packet(
        &mut self,
        pkt: DevicePacket,
        sack_buf: &mut [u8; MAX_DEVICE_REPLY_LEN],
    ) -> StagedRxAction {
        let bytes = pkt.as_slice();
        let is_in_order_pipe_data = bytes.len() >= 4
            && bytes[0] == 0
            && u32::from(bytes[1]) == wire::CMD_PIPE_WRITE_DATA
            && bytes[2] == self.next_seq;
        if is_in_order_pipe_data && self.stage.push(bytes) {
            let seq_acked = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            self.staged_count = self.staged_count.saturating_add(1);
            self.since_ack = self.since_ack.saturating_add(1);
            if self.since_ack >= self.ack_every.unwrap_or(u8::MAX) {
                let ack_mask =
                    od_proto::pipe_receiver::contiguous_sack_mask(self.staged_count as u32);
                if let Ok(len) =
                    ResponseEncoder::encode_pipe_data_ack(seq_acked, ack_mask, sack_buf)
                {
                    return StagedRxAction::SendSack { len };
                }
            }
            StagedRxAction::Staged
        } else {
            self.parked_pkt = Some(pkt);
            StagedRxAction::Parked
        }
    }

    fn mark_sack_sent(&mut self) {
        self.acked_count = self.staged_count;
        self.since_ack = 0;
    }

    fn is_already_acked(&self, is_staged_frame: bool, replay_idx: usize) -> bool {
        is_staged_frame && replay_idx < self.acked_count
    }

    fn next_frame(&self, cursor: &mut usize) -> Option<&[u8]> {
        self.stage.next_frame(cursor)
    }

    fn take_parked(&mut self) -> Option<DevicePacket> {
        self.parked_pkt.take()
    }
}

/// One cooperative client future backed by a display-wide shared receiver.
/// Dropping the future retires its connection generation.
struct BleControlAdapter<'a, S, P> {
    config: &'a ApplicationConfiguration<'a>,
    sink: &'a mut S,
    persistence: &'a mut P,
}

impl<S: DisplaySink, P: ConfigPersistence> od_device::control::DeviceControl
    for BleControlAdapter<'_, S, P>
{
    type Crypto = P::Crypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.persistence.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.persistence.board_crypto_mut()
    }

    fn ident(&self) -> od_device::control::DeviceIdentConfig {
        od_device::control::DeviceIdentConfig {
            display: self.config.display,
            target: self.config.target,
            panel_ic_type: self.config.panel_ic_type,
            board: self.config.board,
        }
    }
    fn current_config(&self) -> &[u8] {
        self.persistence.current_config()
    }
    async fn commit_config(
        &mut self,
        blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        if !self.sink.validate_config_commit(blob) {
            return Err(od_device::control::ControlCommitError::Failed);
        }
        self.persistence
            .commit_config(blob)
            .await
            .map_err(|e| match e {
                ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
                ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
            })
    }
    fn allow_write(&self) -> bool {
        self.persistence.allow_write()
    }
    fn clear_reboot_flag(&mut self) {
        self.persistence.clear_reboot_flag();
    }
    fn msd_payload(&self) -> Option<[u8; 14]> {
        Some(build_msd_payload_from(self.persistence.msd_telemetry()))
    }
    fn power_off(&mut self) -> bool {
        self.persistence.power_off()
    }
    fn reboot(&mut self) -> ! {
        self.persistence.reboot()
    }
}

#[allow(clippy::too_many_arguments)]
fn record_dispatch_timings(
    timings: &mut TransferTimings,
    pkt_len: u32,
    dispatch_us: u64,
    pkt_spi_us: u64,
    is_data_frame: bool,
    was_compressed: bool,
    sack_emitted: bool,
    pipe_ooo: bool,
    pipe_dup: bool,
) {
    let non_spi_us = dispatch_us.saturating_sub(pkt_spi_us);
    timings.frames_rx = timings.frames_rx.saturating_add(1);
    timings.bytes_rx = timings.bytes_rx.saturating_add(pkt_len);
    timings.ble_dispatch_us = timings.ble_dispatch_us.saturating_add(dispatch_us);
    timings.spi_write_us = timings.spi_write_us.saturating_add(pkt_spi_us);
    if is_data_frame && was_compressed {
        timings.inflate_us = timings.inflate_us.saturating_add(non_spi_us);
    } else {
        timings.proto_us = timings.proto_us.saturating_add(non_spi_us);
    }
    timings.inflate_and_proto_us = timings.inflate_us.saturating_add(timings.proto_us);
    if sack_emitted {
        timings.sacks_tx = timings.sacks_tx.saturating_add(1);
    }
    if pipe_ooo {
        timings.ooo_frames = timings.ooo_frames.saturating_add(1);
    }
    if pipe_dup {
        timings.dup_frames = timings.dup_frames.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_client<'stack, 'server, S, P, O, const FRAME: usize>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    config: ApplicationConfiguration<'_>,
    device: &RefCell<SharedDevice<FRAME>>,
    sink: &mut S,
    persistence: &mut P,
    ota_sink: &mut O,
    ota_rx: &mut OtaReceiver,
    monitor: &LinkMonitor,
    startup: &mut AdvStartupSupervisor,
    session_scratch: &mut [u8],
    wire_stage: &mut [u8],
) -> DisconnectState
where
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
{
    let display = config.display;
    let command_handle = command.handle;
    let Ok(mut client) = Client::connect(device) else {
        connection.raw().disconnect();
        return DisconnectState::Pending;
    };
    let mut config_writer = ConfigWriteReassembler::new();
    let mut auth = od_device::security::DeviceAuthSession::new(
        od_device::security::DeviceSecurityConfig::from_blob(persistence.current_config()),
    );
    #[cfg(feature = "sec2-ecdh")]
    let mut sec2 = {
        let sec_cfg =
            od_device::security::DeviceSecurityConfig::from_blob(persistence.current_config());
        let existing_key = sec_cfg.is_locked().then_some(&sec_cfg.encryption_key);
        let timeout_s = (sec_cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;
        let crypto = persistence.board_crypto();
        let mut s = od_device::security::LiveSec2Session::new(
            od_device::control::BoardCrypto::sec2_uid(crypto),
            od_device::control::BoardCrypto::sec2_dflags(crypto),
            timeout_s,
            existing_key,
            usize::from(connection.raw().att_mtu().saturating_sub(3)).min(98),
        );
        s.set_claim_mode(od_device::control::BoardCrypto::sec2_claim_mode(crypto));
        s
    };
    let mut timings = TransferTimings::default();
    let mut upload_start: Option<Instant> = None;
    let mut deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    let mut disconnect_state = DisconnectState::Pending;
    loop {
        persistence.on_ble_transfer_active(client.is_upload_active() || ota_rx.is_active());
        if Instant::now() >= deadline {
            ota_rx.abort_if_active(ota_sink).await;
            teardown_session(
                &mut client,
                sink,
                persistence,
                &mut timings,
                connection,
                true,
            )
            .await;
            break;
        }
        let wait_start = Instant::now();
        let event = if client.has_pending_sack() {
            match select3(
                connection.next(),
                Timer::after(PIPE_IDLE_SACK_DELAY),
                Timer::at(deadline),
            )
            .await
            {
                Either3::First(event) => {
                    if client.is_upload_active() {
                        timings.idle_wait_us = timings
                            .idle_wait_us
                            .saturating_add(wait_start.elapsed().as_micros());
                    }
                    event
                }
                Either3::Second(()) => {
                    timings.idle_wait_us = timings
                        .idle_wait_us
                        .saturating_add(wait_start.elapsed().as_micros());
                    let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
                    if let Ok(len) = client.encode_idle_sack(&mut sack_buf) {
                        if len > 0 {
                            timings.sacks_tx = timings.sacks_tx.saturating_add(1);
                            if !notify_or_teardown(
                                command,
                                connection,
                                &sack_buf[..len],
                                deadline,
                                &mut client,
                                sink,
                                persistence,
                                &mut timings,
                            )
                            .await
                            {
                                break;
                            }
                        }
                    }
                    continue;
                }
                Either3::Third(()) => {
                    ota_rx.abort_if_active(ota_sink).await;
                    teardown_session(
                        &mut client,
                        sink,
                        persistence,
                        &mut timings,
                        connection,
                        true,
                    )
                    .await;
                    break;
                }
            }
        } else {
            match select(connection.next(), Timer::at(deadline)).await {
                Either::First(event) => {
                    if client.is_upload_active() {
                        timings.idle_wait_us = timings
                            .idle_wait_us
                            .saturating_add(wait_start.elapsed().as_micros());
                    }
                    event
                }
                Either::Second(()) => {
                    ota_rx.abort_if_active(ota_sink).await;
                    teardown_session(
                        &mut client,
                        sink,
                        persistence,
                        &mut timings,
                        connection,
                        true,
                    )
                    .await;
                    break;
                }
            }
        };
        match event {
            GattConnectionEvent::Disconnected { .. } => {
                disconnect_state = DisconnectState::Observed;
                ota_rx.abort_if_active(ota_sink).await;
                teardown_session(
                    &mut client,
                    sink,
                    persistence,
                    &mut timings,
                    connection,
                    false,
                )
                .await;
                break;
            }
            GattConnectionEvent::Gatt {
                event: GattEvent::Write(event),
            } if event.handle() == command_handle => {
                let mut response = [0u8; MAX_DEVICE_REPLY_LEN];
                response[0] = wire::RESP_NACK as u8;
                let mut response_len = 2usize;
                let mut packet = None;
                let mut has_command = false;
                event.with_data(|_, data| {
                    if data.len() >= 2 {
                        has_command = true;
                        response[1] = data[1];
                        packet = DevicePacket::copy_from(data).ok();
                    }
                });
                if let Ok(reply) = event.accept_unprocessed() {
                    if matches!(
                        select(reply.send(), Timer::at(deadline)).await,
                        Either::Second(())
                    ) {
                        ota_rx.abort_if_active(ota_sink).await;
                        teardown_session(
                            &mut client,
                            sink,
                            persistence,
                            &mut timings,
                            connection,
                            true,
                        )
                        .await;
                        break;
                    }
                }
                set_transfer_activity(
                    monitor,
                    persistence,
                    client.is_upload_active() || ota_rx.is_active(),
                );
                let mut reply_protection = ReplyProtection::Plain;
                let mut enc_plain = [0u8; 256];
                let mut decrypted_plain_len: Option<usize> = None;
                if let Some(pkt) = &packet {
                    let bytes = pkt.as_slice();
                    let now_ms = Instant::now().as_millis();
                    if bytes.len() >= 2 && bytes[0] == 0 {
                        #[cfg(feature = "sec2-ecdh")]
                        if od_device::security::is_sec2_frame(bytes) {
                            let live_frag_max =
                                usize::from(connection.raw().att_mtu().saturating_sub(3))
                                    .min(CHARACTERISTIC_CAPACITY);
                            let busy = client.is_upload_active()
                                || ota_rx.is_active()
                                || config_writer.is_active();
                            let sec2_res = {
                                let mut sec2_ctrl = BleControlAdapter {
                                    config: &config,
                                    sink,
                                    persistence,
                                };
                                od_device::security::dispatch_sec2_transport_frame(
                                    &mut sec2,
                                    bytes,
                                    live_frag_max,
                                    busy,
                                    &mut sec2_ctrl,
                                    session_scratch,
                                    async |frag| {
                                        if try_notify_bounded(command, connection, frag, deadline)
                                            .await
                                        {
                                            Ok(())
                                        } else {
                                            Err(())
                                        }
                                    },
                                )
                                .await
                            };
                            match sec2_res {
                                Ok(
                                    od_device::security::LiveSec2Outcome::Claimed { .. }
                                    | od_device::security::LiveSec2Outcome::Authenticated { .. },
                                ) => {
                                    auth.mark_sec2_authenticated(now_ms);
                                }
                                Ok(_) => {}
                                Err(()) => {
                                    sec2.on_disconnect();
                                    ota_rx.abort_if_active(ota_sink).await;
                                    teardown_session(
                                        &mut client,
                                        sink,
                                        persistence,
                                        &mut timings,
                                        connection,
                                        true,
                                    )
                                    .await;
                                    break;
                                }
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        #[cfg(feature = "sec2-ecdh")]
                        let mut sec2_opened = false;
                        #[cfg(feature = "sec2-ecdh")]
                        if sec2.is_active() {
                            match sec2.open_record(
                                od_device::control::BoardCrypto::aes_engine(
                                    persistence.board_crypto(),
                                ),
                                bytes,
                                &mut enc_plain,
                            ) {
                                od_device::security::Sec2UnwrapOutcome::Plaintext => {}
                                od_device::security::Sec2UnwrapOutcome::Decrypted { plain_len } => {
                                    reply_protection = ReplyProtection::Sec2;
                                    decrypted_plain_len = Some(plain_len);
                                    sec2_opened = true;
                                }
                                od_device::security::Sec2UnwrapOutcome::Rejected {
                                    code,
                                    teardown,
                                } => {
                                    let nack = [wire::RESP_NACK as u8, bytes[1], code];
                                    let mut sealed_nack = [0u8; 32];
                                    if let Some(sn) = sec2.seal_reply(
                                        od_device::control::BoardCrypto::aes_engine(
                                            persistence.board_crypto(),
                                        ),
                                        &nack,
                                        &mut sealed_nack,
                                    ) {
                                        if !notify_or_teardown(
                                            command,
                                            connection,
                                            &sealed_nack[..sn],
                                            deadline,
                                            &mut client,
                                            sink,
                                            persistence,
                                            &mut timings,
                                        )
                                        .await
                                        {
                                            sec2.on_disconnect();
                                            break;
                                        }
                                    }
                                    if teardown {
                                        sec2.on_disconnect();
                                        ota_rx.abort_if_active(ota_sink).await;
                                        teardown_session(
                                            &mut client,
                                            sink,
                                            persistence,
                                            &mut timings,
                                            connection,
                                            true,
                                        )
                                        .await;
                                        break;
                                    }
                                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                    continue;
                                }
                            }
                        }
                        #[cfg(not(feature = "sec2-ecdh"))]
                        let sec2_opened = false;
                        if !sec2_opened {
                            let mut auth_buf = [0u8; 23];
                            if let Some(n) = auth.dispatch_auth_frame(
                                bytes,
                                now_ms,
                                |dest| {
                                    od_device::control::BoardCrypto::fill_auth_random(
                                        persistence.board_crypto_mut(),
                                        dest,
                                    )
                                },
                                &mut auth_buf,
                            ) {
                                if !notify_or_teardown(
                                    command,
                                    connection,
                                    &auth_buf[..n],
                                    deadline,
                                    &mut client,
                                    sink,
                                    persistence,
                                    &mut timings,
                                )
                                .await
                                {
                                    break;
                                }
                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                continue;
                            }
                            let mut enc_err = [0u8; 3];
                            match od_device::security::try_open_v1_command_session(
                                &mut auth,
                                od_device::control::BoardCrypto::aes_engine(
                                    persistence.board_crypto(),
                                ),
                                bytes,
                                now_ms,
                                &mut enc_plain,
                                &mut enc_err,
                            ) {
                                od_device::security::V1UnwrapOutcome::Plaintext => {
                                    let mut auth_reply = [0u8; 3];
                                    if let Some(n) =
                                        auth.check_frame_plaintext(bytes, now_ms, &mut auth_reply)
                                    {
                                        if !notify_or_teardown(
                                            command,
                                            connection,
                                            &auth_reply[..n],
                                            deadline,
                                            &mut client,
                                            sink,
                                            persistence,
                                            &mut timings,
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                        continue;
                                    }
                                }
                                od_device::security::V1UnwrapOutcome::Decrypted {
                                    opcode,
                                    plain_len,
                                } => {
                                    reply_protection = ReplyProtection::V1(opcode);
                                    decrypted_plain_len = Some(plain_len);
                                }
                                od_device::security::V1UnwrapOutcome::Rejected { reply_len } => {
                                    if !notify_or_teardown(
                                        command,
                                        connection,
                                        &enc_err[..reply_len],
                                        deadline,
                                        &mut client,
                                        sink,
                                        persistence,
                                        &mut timings,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                    continue;
                                }
                            }
                        }
                    }
                }
                if let Some(plain_len) = decrypted_plain_len {
                    packet = DevicePacket::copy_from(&enc_plain[..plain_len]).ok();
                }
                if let Some(pkt) = &packet {
                    let bytes = pkt.as_slice();
                    if bytes.len() >= 2 && bytes[0] == 0 {
                        // Stream encrypted multi-chunk CMD_CONFIG_READ replies chunk-by-chunk
                        // before clearing the reboot flag (A9).
                        if reply_protection.is_protected()
                            && bytes.len() == 2
                            && u32::from(bytes[1]) == wire::CMD_CONFIG_READ
                        {
                            if !stream_protected_config_read(
                                command,
                                connection,
                                &mut auth,
                                #[cfg(feature = "sec2-ecdh")]
                                &mut sec2,
                                reply_protection,
                                deadline,
                                &mut client,
                                sink,
                                persistence,
                                &mut timings,
                            )
                            .await
                            {
                                ota_rx.abort_if_active(ota_sink).await;
                                break;
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        if od_ota::wire::is_ota_command_frame(bytes) {
                            let mut ota_reply = [0u8; 32];
                            // Publish transfer activity before awaiting flash/OTA setup so
                            // background RC calibration and CPU clock policy see it immediately.
                            set_transfer_activity(monitor, persistence, true);
                            let action = client
                                .dispatch_ota_frame(
                                    bytes,
                                    ota_rx,
                                    ota_sink,
                                    &mut config_writer,
                                    session_scratch,
                                    persistence.allow_write(),
                                    &mut ota_reply,
                                )
                                .await
                                .unwrap_or(OtaAction::None);
                            set_transfer_activity(
                                monitor,
                                persistence,
                                client.is_upload_active() || ota_rx.is_active(),
                            );
                            match action {
                                OtaAction::None => {}
                                OtaAction::Reply(n) => {
                                    if !seal_and_notify_or_teardown(
                                        command,
                                        connection,
                                        &mut auth,
                                        #[cfg(feature = "sec2-ecdh")]
                                        &mut sec2,
                                        reply_protection,
                                        &ota_reply[..n],
                                        deadline,
                                        &mut client,
                                        sink,
                                        persistence,
                                        &mut timings,
                                    )
                                    .await
                                    {
                                        ota_rx.abort_if_active(ota_sink).await;
                                        break;
                                    }
                                }
                                OtaAction::RebootAfterReply(n) => {
                                    let mut sealed_ota = [0u8; 288];
                                    let tx_slice: Option<&[u8]> = if reply_protection.is_protected()
                                    {
                                        reply_protection
                                            .seal_into(
                                                &mut auth,
                                                #[cfg(feature = "sec2-ecdh")]
                                                &mut sec2,
                                                od_device::control::BoardCrypto::aes_engine(
                                                    persistence.board_crypto(),
                                                ),
                                                &ota_reply[..n],
                                                Instant::now().as_millis(),
                                                &mut sealed_ota,
                                            )
                                            .map(|sn| &sealed_ota[..sn])
                                    } else {
                                        Some(&ota_reply[..n])
                                    };
                                    if let Some(slice) = tx_slice {
                                        let _ = try_notify_bounded(
                                            command, connection, slice, deadline,
                                        )
                                        .await;
                                    }
                                    Timer::after(REBOOT_FLUSH_DELAY).await;
                                    persistence.reboot();
                                }
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        #[cfg(feature = "sleep-trace")]
                        if bytes[1] == CMD_SLEEP_TRACE {
                            let mut reply = [0; CHARACTERISTIC_CAPACITY];
                            let raw = connection.raw();
                            let att_cap = usize::from(raw.att_mtu().saturating_sub(3))
                                .min(CHARACTERISTIC_CAPACITY);
                            let budget = reply_protection.plaintext_budget(att_cap);
                            let limit = budget.min(reply.len());
                            let encrypted = raw.security_level().is_ok_and(|s| s.encrypted());
                            let busy = client.is_upload_active() || ota_rx.is_active();
                            if !encrypted && raw.is_bonded_peer() && !busy {
                                let _ = raw.request_security();
                            }
                            let len = if encrypted && !busy {
                                persistence.sleep_trace(&bytes[2..], &mut reply[..limit])
                            } else {
                                None
                            };
                            let nack = [
                                if encrypted {
                                    wire::RESP_NACK
                                } else {
                                    wire::RESP_AUTH_REQUIRED
                                } as u8,
                                CMD_SLEEP_TRACE,
                                limit as u8,
                                u8::from(busy),
                                u8::from(raw.is_bonded_peer()),
                            ];
                            let payload =
                                len.and_then(|n| reply[..limit].get(..n)).unwrap_or(&nack);
                            if !seal_and_notify_or_teardown(
                                command,
                                connection,
                                &mut auth,
                                #[cfg(feature = "sec2-ecdh")]
                                &mut sec2,
                                reply_protection,
                                payload,
                                deadline,
                                &mut client,
                                sink,
                                persistence,
                                &mut timings,
                            )
                            .await
                            {
                                ota_rx.abort_if_active(ota_sink).await;
                                break;
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        let mut adapter = BleControlAdapter {
                            config: &config,
                            sink,
                            persistence,
                        };
                        let mut ctrl_plain = [0u8; 64];
                        let mut ctrl_plain_len: Option<usize> = None;
                        let outcome = od_device::control::dispatch_control_frame(
                            bytes,
                            client.is_upload_active() || ota_rx.is_active(),
                            &mut adapter,
                            &mut config_writer,
                            session_scratch,
                            async |reply| {
                                if reply_protection.is_protected() {
                                    if reply.len() > ctrl_plain.len() {
                                        // Never fall back to unprotected plaintext on overflow (A8).
                                        return Err(());
                                    }
                                    ctrl_plain[..reply.len()].copy_from_slice(reply);
                                    ctrl_plain_len = Some(reply.len());
                                    return Ok(());
                                }
                                if try_notify_bounded(command, connection, reply, deadline).await {
                                    Ok(())
                                } else {
                                    Err(())
                                }
                            },
                        )
                        .await;
                        if reply_protection.is_protected() {
                            if let Some(len) = ctrl_plain_len.take() {
                                if !seal_and_notify_or_teardown(
                                    command,
                                    connection,
                                    &mut auth,
                                    #[cfg(feature = "sec2-ecdh")]
                                    &mut sec2,
                                    reply_protection,
                                    &ctrl_plain[..len],
                                    deadline,
                                    &mut client,
                                    sink,
                                    persistence,
                                    &mut timings,
                                )
                                .await
                                {
                                    ota_rx.abort_if_active(ota_sink).await;
                                    break;
                                }
                            }
                        }
                        match outcome {
                            Ok(od_device::control::ControlDispatchOutcome::Handled) => {
                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                continue;
                            }
                            Ok(od_device::control::ControlDispatchOutcome::Close) => {
                                Timer::after(REBOOT_FLUSH_DELAY).await;
                                ota_rx.abort_if_active(ota_sink).await;
                                teardown_session(
                                    &mut client,
                                    sink,
                                    persistence,
                                    &mut timings,
                                    connection,
                                    true,
                                )
                                .await;
                                break;
                            }
                            Ok(od_device::control::ControlDispatchOutcome::Reboot) => {
                                Timer::after(REBOOT_FLUSH_DELAY).await;
                                disconnect_and_confirm_before_reboot(
                                    connection,
                                    startup,
                                    persistence,
                                )
                                .await;
                                persistence.reboot();
                            }
                            Err(()) => {
                                ota_rx.abort_if_active(ota_sink).await;
                                teardown_session(
                                    &mut client,
                                    sink,
                                    persistence,
                                    &mut timings,
                                    connection,
                                    true,
                                )
                                .await;
                                break;
                            }
                            Ok(od_device::control::ControlDispatchOutcome::Unhandled) => {}
                        }
                    }
                }

                let mut begin_frame_pending = false;
                let mut deferred_begin_frame: Option<(DisplayConfiguration, Option<PartialRect>)> =
                    None;
                let mut refresh_pending = false;
                let mut refresh_mode = RefreshMode::Full;
                let mut partial_rect: Option<PartialRect> = None;
                let mut abort_pending = false;
                if let Some(packet) = packet {
                    let pkt_bytes = packet.as_slice();
                    let is_upload_start = pkt_bytes.len() >= 2
                        && pkt_bytes[0] == 0x00
                        && is_upload_start_opcode(pkt_bytes[1]);
                    if ota_rx.is_active() || (is_upload_start && !persistence.allow_write()) {
                        // While OTA is active it owns `session_scratch` for flash-page staging,
                        // so display packets must not run `client` or overwrite the buffer.
                        if is_upload_start {
                            response[0] = wire::RESP_NACK as u8;
                            response[1] = pkt_bytes[1];
                            if pkt_bytes[1] == wire::CMD_DRIVE_WRITE_START as u8 {
                                response[2] = wire::OD_ERR_DRIVE_PANEL_BUSY as u8;
                                response[3] = pkt_bytes.get(2).copied().unwrap_or(0);
                                response_len = 4;
                            } else {
                                response[2] = wire::OD_ERR_PANEL_BUSY as u8;
                                response_len = 3;
                            }
                        }
                    } else if pkt_bytes.len() >= 2
                        && pkt_bytes[0] == 0x00
                        && matches!(
                            u32::from(pkt_bytes[1]),
                            wire::CMD_DIRECT_WRITE_START
                                | wire::CMD_PARTIAL_WRITE_START
                                | wire::CMD_DRIVE_WRITE_START
                        )
                    {
                        config_writer.reset();
                        let pkt_len = pkt_bytes.len() as u32;
                        let pkt_start = Instant::now();
                        let temp_c = live_temp_c(persistence);
                        let (seq_scratch, chunk_scratch) = session_scratch
                            .split_at_mut(session_scratch.len().saturating_sub(256).max(1));
                        if let Ok(Some(outcome)) = client
                            .dispatch_upload_start_with_sink(
                                pkt_bytes,
                                persistence.current_config(),
                                temp_c,
                                display,
                                true,
                                seq_scratch,
                                chunk_scratch,
                                sink,
                            )
                            .await
                        {
                            let reply_bytes = outcome.reply.response();
                            response_len = reply_bytes.len();
                            response[..response_len].copy_from_slice(reply_bytes);
                            deferred_begin_frame = outcome.deferred_begin_frame;
                            abort_pending = outcome.reply.abort_pending;
                            if client.is_upload_active() {
                                timings.reset();
                                timings.start_conn_interval_us =
                                    connection.raw().params().conn_interval.as_micros() as u32;
                                if deferred_begin_frame.is_none() {
                                    upload_start = Some(pkt_start);
                                    timings.begin_frame_us = pkt_start.elapsed().as_micros();
                                }
                                timings.frames_rx = timings.frames_rx.saturating_add(1);
                                timings.bytes_rx = timings.bytes_rx.saturating_add(pkt_len);
                            } else if outcome.reply.begin_frame_pending {
                                persistence.on_transfer_timings(&timings);
                                timings.reset();
                                upload_start = None;
                            }
                            set_transfer_activity(monitor, persistence, client.is_upload_active());
                            if outcome.reply.is_ack() || response_len == 0 {
                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            }
                        }
                    } else {
                        config_writer.reset();
                        let pkt_len = pkt_bytes.len() as u32;
                        let pkt_op = pkt_bytes.get(1).copied().map(u32::from).unwrap_or(0);
                        let is_data_frame = matches!(
                            pkt_op,
                            wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA
                        );
                        let was_compressed = client.is_upload_compressed();
                        let pkt_start = Instant::now();
                        let (pkt_res, pkt_spi_us) = client
                            .process_packet_with_timed_sink(
                                &packet,
                                session_scratch,
                                sink,
                                Some(&mut timings),
                                pkt_start,
                            )
                            .await;
                        if let Ok(result) = pkt_res {
                            let dispatch_us = pkt_start.elapsed().as_micros();
                            let reply_bytes = result.response();
                            response_len = reply_bytes.len();
                            response[..response_len].copy_from_slice(reply_bytes);
                            begin_frame_pending = result.begin_frame_pending;
                            partial_rect = result.partial_rect;
                            if begin_frame_pending {
                                timings.reset();
                                upload_start = None;
                            }
                            if client.is_upload_active() || result.refresh_pending {
                                record_dispatch_timings(
                                    &mut timings,
                                    pkt_len,
                                    dispatch_us,
                                    pkt_spi_us,
                                    is_data_frame,
                                    was_compressed,
                                    response_len > 2 && result.is_ack(),
                                    result.pipe_ooo,
                                    result.pipe_dup,
                                );
                            }
                            if !result.is_ack() && response_len >= 2 {
                                let code = reply_bytes.get(2).copied().unwrap_or(0);
                                persistence.on_ble_status(format_args!(
                                    "nack op={pkt_op:#x} len={pkt_len} code={code:#x}"
                                ));
                            }
                            refresh_pending = result.refresh_pending;
                            refresh_mode = result.refresh_mode;
                            abort_pending = result.abort_pending;
                            set_transfer_activity(
                                monitor,
                                persistence,
                                client.is_upload_active() || refresh_pending,
                            );
                            if result.is_ack() || response_len == 0 {
                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            }
                        }
                    }
                }
                if begin_frame_pending {
                    set_transfer_activity(monitor, persistence, true);
                    timings.start_conn_interval_us =
                        connection.raw().params().conn_interval.as_micros() as u32;
                    if sink.validate_begin_frame(display, partial_rect).is_err() {
                        persistence.on_ble_status(format_args!(
                            "validate_begin_frame failed rect={partial_rect:?}"
                        ));
                        client.abort_upload();
                        set_transfer_activity(monitor, persistence, false);
                        sink.abort().await;
                        response[0] = wire::RESP_NACK as u8;
                        response_len = 2;
                        refresh_pending = false;
                        persistence.on_transfer_timings(&timings);
                        timings.reset();
                        upload_start = None;
                    } else {
                        sink.set_temperature_c(live_temp_c(persistence));
                        sink.preheat().await;
                        deferred_begin_frame = Some((display, partial_rect));
                    }
                }
                if abort_pending {
                    set_transfer_activity(monitor, persistence, false);
                    sink.abort().await;
                    if timings.has_activity() {
                        persistence.on_transfer_timings(&timings);
                        timings.reset();
                        upload_start = None;
                    }
                }
                if has_command
                    && response_len > 0
                    && !seal_and_notify_or_teardown(
                        command,
                        connection,
                        &mut auth,
                        #[cfg(feature = "sec2-ecdh")]
                        &mut sec2,
                        reply_protection,
                        &response[..response_len],
                        deadline,
                        &mut client,
                        sink,
                        persistence,
                        &mut timings,
                    )
                    .await
                {
                    ota_rx.abort_if_active(ota_sink).await;
                    break;
                }
                if let Some((bf_display, bf_rect)) = deferred_begin_frame {
                    let bf_start = Instant::now();
                    upload_start = Some(bf_start);
                    let ack_every = client.pipe_ack_every();
                    let mut staged_rx = StagedPipeRx::new(wire_stage, ack_every);
                    let mut peer_failed = false;

                    // `bf_fut` holds `&mut sink` for its entire lifetime, so Rust's
                    // borrow checker proves `write_chunk` and `refresh` cannot run
                    // before `begin_frame` completes.
                    let bf_res = {
                        let mut bf_fut = core::pin::pin!(sink.begin_frame(bf_display, bf_rect));
                        loop {
                            if !staged_rx.can_rx() {
                                break Some(bf_fut.await);
                            }
                            match select(
                                &mut bf_fut,
                                select(connection.next(), Timer::at(deadline)),
                            )
                            .await
                            {
                                Either::First(res) => break Some(res),
                                Either::Second(Either::Second(())) => {
                                    peer_failed = true;
                                    break None;
                                }
                                Either::Second(Either::First(
                                    GattConnectionEvent::Disconnected { .. },
                                )) => {
                                    disconnect_state = DisconnectState::Observed;
                                    peer_failed = true;
                                    break None;
                                }
                                Either::Second(Either::First(GattConnectionEvent::Gatt {
                                    event: GattEvent::Write(ev),
                                })) if ev.handle() == command_handle => {
                                    let mut rx_pkt = None;
                                    ev.with_data(|_, data| {
                                        rx_pkt = DevicePacket::copy_from(data).ok();
                                    });
                                    if let Ok(reply) = ev.accept_unprocessed() {
                                        if matches!(
                                            select(reply.send(), Timer::at(deadline)).await,
                                            Either::Second(())
                                        ) {
                                            peer_failed = true;
                                            break None;
                                        }
                                    }
                                    if let Some(pkt) = rx_pkt {
                                        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
                                        match staged_rx.record_packet(pkt, &mut sack_buf) {
                                            StagedRxAction::Parked => {}
                                            StagedRxAction::Staged => {
                                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                            }
                                            StagedRxAction::SendSack { len } => {
                                                deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                                if !try_notify_bounded(
                                                    command,
                                                    connection,
                                                    &sack_buf[..len],
                                                    deadline,
                                                )
                                                .await
                                                {
                                                    peer_failed = true;
                                                    break None;
                                                }
                                                timings.sacks_tx =
                                                    timings.sacks_tx.saturating_add(1);
                                                staged_rx.mark_sack_sent();
                                            }
                                        }
                                    }
                                }
                                Either::Second(Either::First(GattConnectionEvent::Gatt {
                                    event,
                                })) => {
                                    if let Ok(reply) = event.accept() {
                                        if matches!(
                                            select(reply.send(), Timer::at(deadline)).await,
                                            Either::Second(())
                                        ) {
                                            peer_failed = true;
                                            break None;
                                        }
                                    }
                                }
                                Either::Second(Either::First(
                                    GattConnectionEvent::PhyUpdated { tx_phy, rx_phy },
                                )) => {
                                    monitor.record_phy(tx_phy, rx_phy);
                                }
                                _ => {}
                            }
                        }
                    };
                    timings.begin_frame_us = bf_start.elapsed().as_micros();
                    if peer_failed {
                        ota_rx.abort_if_active(ota_sink).await;
                        teardown_session(
                            &mut client,
                            sink,
                            persistence,
                            &mut timings,
                            connection,
                            disconnect_state == DisconnectState::Pending,
                        )
                        .await;
                        break;
                    }
                    if matches!(bf_res, Some(Err(_)) | None) {
                        let data_op = if ack_every.is_some() {
                            wire::CMD_PIPE_WRITE_DATA as u8
                        } else {
                            wire::CMD_DIRECT_WRITE_DATA as u8
                        };
                        let fail_nack = [
                            wire::RESP_NACK as u8,
                            data_op,
                            wire::OD_ERR_PANEL_BUSY as u8,
                        ];
                        if !notify_or_teardown(
                            command,
                            connection,
                            &fail_nack,
                            deadline,
                            &mut client,
                            sink,
                            persistence,
                            &mut timings,
                        )
                        .await
                        {
                            break;
                        }
                        client.abort_upload();
                        set_transfer_activity(monitor, persistence, false);
                        sink.abort().await;
                        refresh_pending = false;
                        persistence.on_transfer_timings(&timings);
                        timings.reset();
                        upload_start = None;
                    } else {
                        // Replay all wire frames staged during `begin_frame()` (plus any
                        // single parked packet like `CMD_PIPE_WRITE_END`) through one shared
                        // inflate -> SPI dispatch site to avoid duplicating monomorphized
                        // async state machines in flash.
                        let mut replay_failed = false;
                        let mut cursor = 0usize;
                        let mut replay_idx: usize = 0;
                        let mut parked_slot = staged_rx.take_parked();
                        loop {
                            let (pkt, is_staged_frame) =
                                if let Some(frame_bytes) = staged_rx.next_frame(&mut cursor) {
                                    let Ok(pkt) = DevicePacket::copy_from(frame_bytes) else {
                                        replay_idx = replay_idx.saturating_add(1);
                                        continue;
                                    };
                                    (pkt, true)
                                } else if let Some(pkt) = parked_slot.take() {
                                    (pkt, false)
                                } else {
                                    break;
                                };
                            let pkt_bytes = pkt.as_slice();
                            let pkt_len = pkt_bytes.len() as u32;
                            let pkt_op = pkt_bytes.get(1).copied().map(u32::from).unwrap_or(0);
                            let is_data_frame = matches!(
                                pkt_op,
                                wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA
                            );
                            let was_compressed = client.is_upload_compressed();
                            let pkt_start = Instant::now();
                            let (pkt_res, pkt_spi_us) = client
                                .process_packet_with_timed_sink(
                                    &pkt,
                                    session_scratch,
                                    sink,
                                    None,
                                    pkt_start,
                                )
                                .await;
                            if let Ok(result) = pkt_res {
                                let dispatch_us = pkt_start.elapsed().as_micros();
                                let already_acked =
                                    staged_rx.is_already_acked(is_staged_frame, replay_idx);
                                let reply_bytes = result.response();
                                let mut sack_emitted = false;
                                if !reply_bytes.is_empty()
                                    && !(already_acked
                                        && result.is_ack()
                                        && !result.refresh_pending)
                                {
                                    if !notify_or_teardown(
                                        command,
                                        connection,
                                        reply_bytes,
                                        deadline,
                                        &mut client,
                                        sink,
                                        persistence,
                                        &mut timings,
                                    )
                                    .await
                                    {
                                        replay_failed = true;
                                        break;
                                    }
                                    sack_emitted = reply_bytes.len() > 2 && result.is_ack();
                                }
                                record_dispatch_timings(
                                    &mut timings,
                                    pkt_len,
                                    dispatch_us,
                                    pkt_spi_us,
                                    is_data_frame,
                                    was_compressed,
                                    sack_emitted,
                                    result.pipe_ooo,
                                    result.pipe_dup,
                                );
                                if result.refresh_pending {
                                    refresh_pending = true;
                                    refresh_mode = result.refresh_mode;
                                }
                                if result.abort_pending {
                                    set_transfer_activity(monitor, persistence, false);
                                    sink.abort().await;
                                }
                            }
                            if is_staged_frame {
                                replay_idx = replay_idx.saturating_add(1);
                            }
                        }
                        if replay_failed {
                            break;
                        }
                    }
                }
                if refresh_pending {
                    set_transfer_activity(monitor, persistence, true);
                    timings.conn_interval_us =
                        connection.raw().params().conn_interval.as_micros() as u32;
                    let ref_start = Instant::now();
                    if let Some(started) = upload_start {
                        timings.transfer_us =
                            ref_start.saturating_duration_since(started).as_micros();
                    }
                    let ok = sink.refresh(refresh_mode).await.is_ok();
                    timings.refresh_us = ref_start.elapsed().as_micros();
                    if let Some(started) = upload_start {
                        timings.total_us = started.elapsed().as_micros();
                    }
                    timings.completed = ok;
                    let info = monitor.snapshot();
                    timings.rssi_dbm = info.rssi_dbm;
                    timings.tx_phy = info.tx_phy;
                    timings.rx_phy = info.rx_phy;
                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    if let Ok(refresh_reply) = client.complete_refresh(ok) {
                        set_transfer_activity(monitor, persistence, false);
                        if !seal_and_notify_or_teardown(
                            command,
                            connection,
                            &mut auth,
                            #[cfg(feature = "sec2-ecdh")]
                            &mut sec2,
                            reply_protection,
                            refresh_reply.response(),
                            deadline,
                            &mut client,
                            sink,
                            persistence,
                            &mut timings,
                        )
                        .await
                        {
                            ota_rx.abort_if_active(ota_sink).await;
                            break;
                        }
                    }
                    persistence.on_transfer_timings(&timings);
                    timings.reset();
                    upload_start = None;
                }
            }
            GattConnectionEvent::Gatt { event } => {
                if let Ok(reply) = event.accept() {
                    if matches!(
                        select(reply.send(), Timer::at(deadline)).await,
                        Either::Second(())
                    ) {
                        ota_rx.abort_if_active(ota_sink).await;
                        teardown_session(
                            &mut client,
                            sink,
                            persistence,
                            &mut timings,
                            connection,
                            true,
                        )
                        .await;
                        break;
                    }
                }
            }
            GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                monitor.record_phy(tx_phy, rx_phy);
            }
            #[cfg(feature = "bonding")]
            GattConnectionEvent::PairingComplete {
                bond: Some(bond), ..
            } => {
                persistence.note_bond_used(&bond.identity).await;
                let _ = persist_pairing_bond(persistence, &bond).await;
            }
            _ => {}
        }
    }
    // Record LRU recency for bonded encrypted sessions on disconnect (in-RAM only, zero flash writes).
    #[cfg(feature = "bonding")]
    {
        let raw = connection.raw();
        if raw.is_bonded_peer() && raw.security_level().is_ok_and(|s| s.encrypted()) {
            let identity = Identity {
                addr: raw.peer_address(),
                irk: None,
            };
            persistence.note_bond_used(&identity).await;
        }
    }
    // Safety net: even if a future branch exits via a bare `break`, always
    // abort any active upload/panel rail and flush timings before returning
    // to `drain_disconnect`. Idempotent when `teardown_session` already ran.
    #[cfg(feature = "sec2-ecdh")]
    sec2.on_disconnect();
    ota_rx.abort_if_active(ota_sink).await;
    teardown_session(
        &mut client,
        sink,
        persistence,
        &mut timings,
        connection,
        false,
    )
    .await;
    disconnect_state
}

/// Transport-independent connection boundary. The generation is captured when
/// the connection is accepted and travels with every request.
fn live_temp_c<P: ConfigPersistence>(persistence: &P) -> i8 {
    od_device::temp_c_from_half_c(persistence.msd_telemetry().temperature_half_c)
}

struct Client<'a, const FRAME: usize> {
    device: &'a RefCell<SharedDevice<FRAME>>,
    generation: u32,
}

impl<'a, const FRAME: usize> Client<'a, FRAME> {
    fn connect(device: &'a RefCell<SharedDevice<FRAME>>) -> Result<Self, DeviceError> {
        let mut dev = device.borrow_mut();
        let _ = dev.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
        let generation = dev.connect()?;
        drop(dev);
        Ok(Self { device, generation })
    }

    #[allow(clippy::await_holding_refcell_ref, clippy::too_many_arguments)]
    async fn dispatch_upload_start_with_sink<S: DisplaySink>(
        &self,
        request: &[u8],
        config_blob: &[u8],
        temp_c: i8,
        default_display: DisplayConfiguration,
        defer_empty_drive_begin: bool,
        sequence_scratch: &mut [u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<Option<od_device::UploadStartOutcome>, DeviceError> {
        self.device
            .borrow_mut()
            .dispatch_upload_start_with_sink(
                self.generation,
                request,
                config_blob,
                temp_c,
                default_display,
                defer_empty_drive_begin,
                sequence_scratch,
                chunk_buf,
                sink,
            )
            .await
    }

    fn has_pending_sack(&self) -> bool {
        self.device.borrow().has_pending_sack(self.generation)
    }

    fn is_upload_active(&self) -> bool {
        self.device.borrow().is_upload_active()
    }

    fn is_upload_compressed(&self) -> bool {
        self.device.borrow().is_upload_compressed()
    }

    fn pipe_ack_every(&self) -> Option<u8> {
        self.device.borrow().pipe_ack_every()
    }

    fn encode_idle_sack(&self, out: &mut [u8]) -> Result<usize, DeviceError> {
        self.device
            .borrow_mut()
            .encode_idle_sack(self.generation, out)
    }

    #[cfg(test)]
    fn process_packet(&self, packet: &DevicePacket) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .on_request(self.generation, packet.as_slice())
    }

    // `serve_client` is the sole borrower during `MAX_CONNECTIONS == 1`, and the
    // async `sink` closure only drives `DisplaySink::write_chunk`. Keeping one
    // helper avoids duplicating `DeviceCore::on_request_with_async_sink` across
    // call sites in `serve_client`.
    #[allow(clippy::await_holding_refcell_ref)]
    async fn process_packet_with_timed_sink<S: DisplaySink>(
        &self,
        packet: &DevicePacket,
        chunk_buf: &mut [u8],
        sink: &mut S,
        mut timings: Option<&mut TransferTimings>,
        pkt_start: Instant,
    ) -> (Result<DeviceReply, DeviceError>, u64) {
        let mut first_spi_chunk = true;
        let mut pkt_spi_us = 0u64;
        let res = self
            .device
            .borrow_mut()
            .on_request_with_async_sink(
                self.generation,
                packet.as_slice(),
                chunk_buf,
                async |offset, packed| {
                    if first_spi_chunk {
                        first_spi_chunk = false;
                        if let Some(t) = timings.as_deref_mut() {
                            t.record_pkt_to_spi(pkt_start.elapsed().as_micros());
                        }
                    }
                    let spi_start = Instant::now();
                    let write_res = sink
                        .write_chunk(offset as usize, packed)
                        .await
                        .map_err(|_| ());
                    pkt_spi_us = pkt_spi_us.saturating_add(spi_start.elapsed().as_micros());
                    write_res
                },
            )
            .await;
        (res, pkt_spi_us)
    }

    #[allow(clippy::await_holding_refcell_ref, clippy::too_many_arguments)]
    async fn dispatch_ota_frame<O: OtaSink>(
        &self,
        frame: &[u8],
        ota_rx: &mut OtaReceiver,
        ota_sink: &mut O,
        config_writer: &mut ConfigWriteReassembler,
        session_scratch: &mut [u8],
        allow_write: bool,
        ota_reply: &mut [u8],
    ) -> Option<OtaAction> {
        let mut dev = self.device.borrow_mut();
        od_device::ota::dispatch_ota_frame(
            frame,
            &mut dev,
            ota_rx,
            ota_sink,
            config_writer,
            session_scratch,
            allow_write,
            ota_reply,
        )
        .await
    }

    fn abort_upload(&self) -> bool {
        self.device.borrow_mut().abort_upload(self.generation)
    }

    #[cfg(test)]
    fn handle_direct_or_partial_start(
        &self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.device
            .borrow_mut()
            .handle_direct_or_partial_start(self.generation, request)
    }

    #[cfg(test)]
    #[allow(clippy::await_holding_refcell_ref)]
    async fn feed_initial_drive_data_streaming(
        &self,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: impl core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<(), DeviceError> {
        self.device
            .borrow_mut()
            .feed_initial_drive_data_streaming(self.generation, initial_data, chunk_buf, sink)
            .await
    }

    fn complete_refresh(&self, success: bool) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .complete_refresh(self.generation, success)
    }

    fn disconnect(&mut self) -> bool {
        self.device.borrow_mut().disconnect(self.generation)
    }
}

impl<const FRAME: usize> Drop for Client<'_, FRAME> {
    fn drop(&mut self) {
        self.device.borrow_mut().disconnect(self.generation);
    }
}

#[cfg(test)]
mod tests {
    /// Value of the first AD structure of `ad_type` in `data`.
    fn ad_value(data: &[u8], ad_type: u8) -> Option<&[u8]> {
        let mut rest = data;
        while let [len, tail @ ..] = rest {
            let len = usize::from(*len);
            if len == 0 || tail.len() < len {
                return None;
            }
            let (structure, next) = tail.split_at(len);
            if structure[0] == ad_type {
                return Some(&structure[1..]);
            }
            rest = next;
        }
        None
    }

    #[test]
    fn only_button_presses_renew_fast_advertising() {
        let deadline = Instant::from_secs(10);
        let mut sample = MsdTelemetry {
            battery_mv: 3970,
            temperature_half_c: 52,
            ..Default::default()
        };
        sample.extra_dynamic_data[0] = 1;
        for seconds in [5, 10, 15] {
            assert_eq!(
                advertising_deadline(deadline, 0, sample, Instant::from_secs(seconds)),
                deadline
            );
        }
        let now = Instant::from_secs(16);
        sample.loop_counter = 1;
        assert_eq!(
            advertising_deadline(deadline, 0, sample, now),
            now + ADV_FAST_WINDOW
        );
        sample.loop_counter = 0;
        assert_eq!(
            advertising_deadline(deadline, u8::MAX, sample, now),
            now + ADV_FAST_WINDOW
        );
    }

    #[test]
    fn long_names_use_scan_response_and_shortened_advertised_name() {
        const SHORTENED_LOCAL_NAME: u8 = 0x08;
        const COMPLETE_LOCAL_NAME: u8 = 0x09;
        for (name, adv_complete) in [("OD-nRF52", true), ("Bedroom Mono", false)] {
            let (mut adv, mut scan) = ([0u8; 31], [0u8; 31]);
            let (adv_len, scan_len) =
                encode_advertising_data(name, MsdTelemetry::default(), &mut adv, &mut scan);
            let (adv, scan) = (&adv[..adv_len], &scan[..scan_len]);
            assert_eq!(ad_value(scan, COMPLETE_LOCAL_NAME), Some(name.as_bytes()));
            if adv_complete {
                assert_eq!(ad_value(adv, COMPLETE_LOCAL_NAME), Some(name.as_bytes()));
            } else {
                let short = ad_value(adv, SHORTENED_LOCAL_NAME).expect("shortened name");
                assert!(!short.is_empty() && name.as_bytes().starts_with(short));
                assert_eq!(ad_value(adv, COMPLETE_LOCAL_NAME), None);
            }
            assert!(
                ad_value(adv, 0xFF).is_some(),
                "manufacturer data stays in the advert"
            );
        }
    }

    use super::*;

    #[test]
    fn two_clients_share_receiver_and_retired_generation_is_rejected() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let device = RefCell::new(SharedDevice::<6>::new(display).unwrap());
        let a = Client::connect(&device).unwrap();
        let b = Client::connect(&device).unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let send = |client: &Client<'_, 6>, bytes: &[u8]| {
            client
                .process_packet(&DevicePacket::copy_from(bytes).unwrap())
                .unwrap()
        };
        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 1, 2, 3]);
        assert!(!send(&b, &start).is_ack());
        assert!(!send(&b, &[0, data, 9]).is_ack());
        assert!(!send(&b, &end).is_ack());
        send(&a, &[0, data, 4, 5, 6]);
        assert!(send(&a, &end).refresh_pending);
        assert!(a.complete_refresh(true).unwrap().image_complete);

        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 99, 98, 97]);
        let retired = a.generation;
        drop(a);
        assert_eq!(
            device.borrow_mut().on_request(retired, &start),
            Err(DeviceError::RetiredConnection)
        );
        let replacement = Client::connect(&device).unwrap();
        assert_ne!(retired, replacement.generation);
        assert!(send(&replacement, &start).is_ack());
        assert_eq!(
            device.borrow_mut().on_request(retired, &[0, data, 9]),
            Err(DeviceError::RetiredConnection)
        );
        send(&replacement, &[0, data, 6, 5, 4, 3, 2, 1]);
        assert!(send(&replacement, &end).refresh_pending);
        assert!(replacement.complete_refresh(true).unwrap().image_complete);

        // Partial START with partial disabled returns exact 3-byte FF 76 07.
        let partial_start = [
            0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x08, 0x00, 0x01,
        ];
        assert_eq!(
            send(&replacement, &partial_start).response(),
            &[0xFF, 0x76, 0x07]
        );

        // Premature END releases ownership so another client can acquire immediately.
        assert!(send(&replacement, &start).is_ack());
        assert!(!send(&replacement, &end).is_ack());
        assert!(send(&b, &start).is_ack());
    }

    #[test]
    fn ident_reply_round_trips_for_x4() {
        let cfg = ApplicationConfiguration {
            name: "OD-X4",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: wire::ColorScheme::Mono as u8,
                supports_partial: false,
            },
            target: FirmwareTarget::Esp32,
            panel_ic_type: 0x0027,
            board: Some("x4"),
            config_blob: &[],
            random_address: None,
        };
        let mut buf = [0u8; MAX_PROBE_REPLY_LEN];
        let len = encode_ident_reply(&cfg, &mut buf).unwrap();
        let decoded = od_proto::identity::DeviceIdentity::decode(&buf[..len]).unwrap();
        assert_eq!(decoded.target, FirmwareTarget::Esp32);
        assert_eq!(decoded.primary_panel(), Some((800, 480)));
        assert_eq!(decoded.displays()[0].panel_ic_type, 0x0027);
        assert_eq!(decoded.tail.unwrap().board, Some("x4"));
    }

    #[test]
    fn stored_panel_changes_identity_and_geometry_together() {
        use od_proto::config::FlexBuilder;
        use od_proto::generated::tlv_schema::DisplayConfig;
        let mut cfg = ApplicationConfiguration {
            name: "OD",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 0,
                supports_partial: false,
            },
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x003b,
            board: Some("en04"),
            config_blob: &[],
            random_address: None,
        };
        let mut panel = DisplayConfig::zeroed();
        panel.set_panel_ic_type(2);
        panel.set_pixel_width(400);
        let mut invalid = [0; 64];
        let mut builder = FlexBuilder::new(&mut invalid).unwrap();
        builder.push(&panel).unwrap();
        cfg.apply_config(builder.finish().unwrap());
        assert_eq!((cfg.panel_ic_type, cfg.display.width), (0x003b, 800));

        panel.set_pixel_height(300);
        let mut valid = [0; 64];
        let mut builder = FlexBuilder::new(&mut valid).unwrap();
        builder.push(&panel).unwrap();
        cfg.apply_config(builder.finish().unwrap());
        let mut buf = [0; MAX_PROBE_REPLY_LEN];
        let len = encode_ident_reply(&cfg, &mut buf).unwrap();
        let decoded = od_proto::identity::DeviceIdentity::decode(&buf[..len]).unwrap();
        assert_eq!(decoded.primary_panel(), Some((400, 300)));
        assert_eq!(decoded.displays()[0].panel_ic_type, 2);
    }

    #[test]
    fn config_chunks_reassemble_via_config_reader() {
        let mut raw_packets = [0u8; 256];
        let mut pos = 0usize;
        // 0x01 SystemConfig (22B)
        raw_packets[pos] = 0;
        raw_packets[pos + 1] = wire::OD_PKT_SYSTEM as u8;
        raw_packets[pos + 2] = wire::OD_IC_TYPE_ESP32C3 as u8;
        pos += 24;
        // 0x2C DataExtended (288B) -> total > 100B, spans multiple chunks
        let mut pkts = [0u8; 320];
        pkts[..pos].copy_from_slice(&raw_packets[..pos]);
        pkts[pos] = 0;
        pkts[pos + 1] = wire::OD_PKT_DATA_EXTENDED as u8;
        pos += 2 + 288;
        let mut blob = [0u8; 330];
        let blob_len = od_proto::config::encode_config(&pkts[..pos], &mut blob).unwrap();
        let blob = &blob[..blob_len];

        let mut storage = od_proto::config_read::ConfigReaderStorage::<512, 8>::new();
        let mut reader = storage.reader();
        let chunks = config_read_chunk_count(blob.len());
        assert!(chunks > 2);
        for idx in 0..chunks {
            let mut frame = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
            let flen = encode_config_chunk(blob, idx, &mut frame).unwrap();
            let progress = reader.push(&frame[..flen]).unwrap();
            if idx + 1 == chunks {
                assert_eq!(progress, od_proto::config_read::ReadProgress::Complete);
            }
        }
        assert_eq!(reader.completed(), Some(blob));
    }

    #[test]
    fn msd_payload_sets_reboot_flag_and_client_tracks_idle_sack() {
        assert_eq!(
            build_msd_payload(false)[MSD_STATUS_BYTE_INDEX]
                & (wire::OD_MSD_STATUS_REBOOT_FLAG as u8),
            0
        );
        assert_ne!(
            build_msd_payload(true)[MSD_STATUS_BYTE_INDEX]
                & (wire::OD_MSD_STATUS_REBOOT_FLAG as u8),
            0
        );

        let telemetry = MsdTelemetry {
            battery_mv: 3850,
            temperature_half_c: 47,
            button_data: 0x05,
            extra_dynamic_data: [0x42; MSD_EXTRA_DYNAMIC_LEN],
            loop_counter: 9,
            reboot_flag: true,
        };
        let payload = build_msd_payload_from(telemetry);
        let decoded = od_proto::identity::ManufacturerData::decode(
            od_proto::identity::MANUFACTURER_ID,
            &payload,
        )
        .unwrap();
        assert_eq!(decoded.battery_mv, 3850);
        assert_eq!(decoded.temperature_half_c, 47);
        assert_eq!(decoded.loop_counter, 9);
        match decoded.format {
            od_proto::identity::MsdFormat::V1 {
                dynamic_data,
                flags,
            } => {
                assert_eq!(dynamic_data[0], 0x05);
                assert_eq!(dynamic_data[1..], [0x42; MSD_EXTRA_DYNAMIC_LEN]);
                assert!(flags.reboot_flag());
            }
            _ => panic!("expected V1 MSD"),
        }

        let read_msd = build_read_msd_reply(telemetry);
        let decoded_gatt =
            od_proto::identity::ManufacturerData::decode_read_msd(&read_msd).unwrap();
        assert_eq!(decoded_gatt.battery_mv, 3850);
        assert_eq!(decoded_gatt.temperature_half_c, 47);
        assert_eq!(decoded_gatt.loop_counter, 9);

        let display = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let device = RefCell::new(SharedDevice::<16>::new(display).unwrap());
        let mut client = Client::connect(&device).unwrap();
        let mut pt = od_proto::pipe::PipeTransfer::new();
        let mut frame = [0u8; 64];
        let slen = pt
            .start(
                od_proto::pipe::PipeStartConfig {
                    flags: 0,
                    req_window: 8,
                    req_ack_every: 4,
                    client_max_frame: 16,
                    total_size: 16,
                    partial: None,
                },
                &mut frame,
            )
            .unwrap();
        let sreply = client
            .process_packet(&DevicePacket::copy_from(&frame[..slen]).unwrap())
            .unwrap();
        assert!(sreply.begin_frame_pending);
        assert!(client.is_upload_active());
        pt.handle_frame(sreply.response()).unwrap();
        let (_, dlen0) = pt.next_data_frame(&[0x33; 5], &mut frame).unwrap();
        let dreply0 = client
            .process_packet(&DevicePacket::copy_from(&frame[..dlen0]).unwrap())
            .unwrap();
        assert!(!dreply0.response().is_empty());
        assert!(!client.has_pending_sack());
        pt.handle_frame(dreply0.response()).unwrap();
        let (_, dlen1) = pt.next_data_frame(&[0x44; 5], &mut frame).unwrap();
        let dreply1 = client
            .process_packet(&DevicePacket::copy_from(&frame[..dlen1]).unwrap())
            .unwrap();
        assert!(dreply1.response().is_empty());
        assert!(client.has_pending_sack());
        let mut sack = [0u8; MAX_DEVICE_REPLY_LEN];
        let sack_len = client.encode_idle_sack(&mut sack).unwrap();
        assert!(sack_len > 0);
        assert!(!client.has_pending_sack());
        assert!(client.disconnect());
        assert!(!client.is_upload_active());
    }

    #[test]
    fn partial_start_calls_begin_frame_before_streaming_initial_data() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = core::pin::pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
            }
        }

        let display = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: true,
        };
        let device = RefCell::new(SharedDevice::<64>::new(display).unwrap());
        let client = Client::connect(&device).unwrap();

        // Establish baseline etag = 1 via a bare 8-byte direct upload.
        let r0 = client
            .process_packet(&DevicePacket::copy_from(&[0x00, 0x70]).unwrap())
            .unwrap();
        assert!(r0.begin_frame_pending);
        let mut data_pkt = [0u8; 10];
        data_pkt[0] = 0x00;
        data_pkt[1] = 0x71;
        let _ = client
            .process_packet(&DevicePacket::copy_from(&data_pkt).unwrap())
            .unwrap();
        let mut end_pkt = [0u8; 7];
        end_pkt[0] = 0x00;
        end_pkt[1] = 0x72;
        end_pkt[2] = 0x00;
        end_pkt[3..7].copy_from_slice(&1u32.to_be_bytes());
        let r_end = client
            .process_packet(&DevicePacket::copy_from(&end_pkt).unwrap())
            .unwrap();
        assert!(r_end.refresh_pending);
        client.complete_refresh(true).unwrap();

        // Now send 0x0075 PartialWriteStart with 4 bytes of inline initial_stream.
        let mut pkt = [0u8; 23];
        pkt[0] = 0x00;
        pkt[1] = wire::CMD_PARTIAL_WRITE_START as u8;
        pkt[2] = 0; // flags (uncompressed)
        pkt[3..7].copy_from_slice(&1u32.to_be_bytes()); // old_etag
        pkt[7..11].copy_from_slice(&2u32.to_be_bytes()); // new_etag
        pkt[11..13].copy_from_slice(&0u16.to_be_bytes()); // x
        pkt[13..15].copy_from_slice(&0u16.to_be_bytes()); // y
        pkt[15..17].copy_from_slice(&8u16.to_be_bytes()); // w=8
        pkt[17..19].copy_from_slice(&2u16.to_be_bytes()); // h=2 -> 2 planes * 2B = 4B
        pkt[19..23].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

        let (reply, initial_offset) = client.handle_direct_or_partial_start(&pkt).unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(initial_offset, 19);

        let began = true;
        let mut written = [0u8; 4];
        let mut written_len = 0usize;
        let mut chunk_buf = [0u8; 64];
        block_on(client.feed_initial_drive_data_streaming(
            &pkt[initial_offset..],
            &mut chunk_buf,
            async |offset, data| {
                assert!(began, "write_chunk must not run before begin_frame");
                let start = offset as usize;
                written[start..start + data.len()].copy_from_slice(data);
                written_len += data.len();
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!(written_len, 4);
        assert_eq!(written, [0xAA, 0xBB, 0xCC, 0xDD]);
    }

    #[test]
    fn read_ident_advertises_config_driven_and_escapes() {
        let cfg = ApplicationConfiguration {
            name: "OD-TEST",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: wire::ColorScheme::Mono as u8,
                supports_partial: true,
            },
            panel_ic_type: 0x0027,
            target: FirmwareTarget::Esp32,
            board: Some("xteink-x4"),
            config_blob: &[],
            random_address: None,
        };
        let mut out = [0u8; 128];
        let len = encode_ident_reply(&cfg, &mut out).unwrap();
        assert_eq!(out[0], wire::RESP_ACK as u8);
        assert_eq!(out[1], wire::CMD_READ_IDENT as u8);
        let ident = od_proto::identity::DeviceIdentity::decode(&out[..len]).unwrap();
        let tail = ident.tail.expect("identity tail present");
        assert_eq!(tail.flags, wire::OD_IDENT_FLAG_CONFIG_DRIVEN as u8);
        assert_eq!(tail.max_seq_steps, 255);
        assert_eq!(
            tail.escapes,
            (wire::OD_IDENT_ESC_WINDOW | wire::OD_IDENT_ESC_FILL) as u8
        );
    }

    #[test]
    fn adv_startup_supervisor_confirms_once_and_flags_repeated_startup_failures() {
        let t0 = Instant::from_secs(100);
        let t_stable = t0 + HEALTHY_STABLE_WINDOW;
        // Normal startup clears startup deadline on first advertise, waits out the stable
        // runtime interval, then confirms offline once confirmation settles.
        let mut sup = AdvStartupSupervisor::new(t0);
        assert_eq!(sup.startup_deadline(), Some(t0 + STARTUP_ADV_DEADLINE));
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_stable));
        sup.on_advertise_ok(t0);
        // Startup deadline clears immediately once advertising succeeds (normal waiting is unbounded).
        assert_eq!(sup.startup_deadline(), None);
        assert_eq!(sup.confirm_deadline(), Some(t_stable));
        // Before the stable runtime interval elapses, do not confirm yet.
        assert!(!sup.confirm_due(t0 + Duration::from_secs(1)));
        // An accept/advertise error clears last_adv_ok AND resets next_confirm_at so
        // confirmation requires a full fresh HEALTHY_STABLE_WINDOW of clean advertising.
        sup.invalidate_stable_window();
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_stable));
        sup.on_advertise_ok(t_stable);
        let t_stable_after_err = t_stable + HEALTHY_STABLE_WINDOW;
        assert_eq!(sup.confirm_deadline(), Some(t_stable_after_err));
        assert!(!sup.confirm_due(t_stable));
        assert!(sup.confirm_due(t_stable_after_err));
        // Unsettled confirmation (e.g. transient flash error or low battery) backs off before retrying.
        sup.on_confirm_result(false, t_stable_after_err);
        assert_eq!(
            sup.confirm_deadline(),
            Some(t_stable_after_err + HEALTHY_RETRY_INTERVAL)
        );
        assert!(!sup.confirm_due(t_stable_after_err + Duration::from_secs(1)));
        let t_retry = t_stable_after_err + HEALTHY_RETRY_INTERVAL;
        assert!(sup.confirm_due(t_retry));
        sup.on_confirm_result(true, t_retry);
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_retry + Duration::from_secs(2)));
        for _ in 0..MAX_STARTUP_ADV_FAILURES + 5 {
            assert_eq!(
                sup.on_advertise_err(t0 + STARTUP_ADV_DEADLINE),
                AdvStartupAction::None
            );
        }
        assert_eq!(sup.on_advertise_timeout(), AdvStartupAction::None);
        sup.on_advertise_ok(t_stable + Duration::from_secs(3));
        assert!(!sup.confirm_due(t_stable + Duration::from_secs(3)));

        // Transient startup errors below the bound still confirm once advertising succeeds & stabilizes.
        let mut transient = AdvStartupSupervisor::new(t0);
        for _ in 0..MAX_STARTUP_ADV_FAILURES - 1 {
            assert_eq!(transient.on_advertise_err(t0), AdvStartupAction::None);
        }
        transient.on_advertise_ok(t0);
        assert!(!transient.confirm_due(t0));
        assert!(transient.confirm_due(t_stable));

        // Repeated startup failures trigger FatalUnreachable without confirming healthy.
        let mut failing = AdvStartupSupervisor::new(t0);
        for _ in 0..MAX_STARTUP_ADV_FAILURES - 1 {
            assert_eq!(failing.on_advertise_err(t0), AdvStartupAction::None);
        }
        assert_eq!(
            failing.on_advertise_err(t0),
            AdvStartupAction::FatalUnreachable
        );
        assert!(!failing.confirm_due(t_stable));

        // Deadline expiry triggers FatalUnreachable independently of the error counter.
        let mut stalled = AdvStartupSupervisor::new(t0);
        assert_eq!(
            stalled.on_advertise_err(t0 + STARTUP_ADV_DEADLINE),
            AdvStartupAction::FatalUnreachable
        );
        assert_eq!(
            stalled.on_advertise_timeout(),
            AdvStartupAction::FatalUnreachable
        );
    }

    #[test]
    fn permanently_pending_advertise_times_out_before_first_start_only() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = core::pin::pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
                core::hint::spin_loop();
            }
        }

        let started = Instant::now();
        let sup = AdvStartupSupervisor::new(started);
        assert!(sup.startup_deadline().is_some());

        // Permanently pending advertise future must time out with an otherwise live executor.
        let short_deadline = started + Duration::from_millis(20);
        let res = block_on(await_advertise_with_startup_deadline(
            core::future::pending::<Result<(), ()>>(),
            Some(short_deadline),
        ));
        assert_eq!(res, Err(StartupAdvTimeout));
        assert_eq!(
            sup.on_advertise_timeout(),
            AdvStartupAction::FatalUnreachable
        );

        // Once advertising succeeds (deadline = None), a ready future completes without a deadline.
        let ready = block_on(await_advertise_with_startup_deadline(
            async { Ok::<u8, ()>(7) },
            None,
        ));
        assert_eq!(ready, Ok(Ok(7)));
    }

    #[test]
    fn disconnect_timeout_invalidates_due_confirmation_until_advertising_is_stable_again() {
        let start = Instant::from_secs(100);
        let due = start + HEALTHY_STABLE_WINDOW;
        let mut startup = AdvStartupSupervisor::new(start);
        startup.on_advertise_ok(start);
        ReadyToAdvertise {
            confirmed_offline: true,
        }
        .prepare_advertising(&mut startup);
        assert!(startup.confirm_due(due));
        ReadyToAdvertise {
            confirmed_offline: false,
        }
        .prepare_advertising(&mut startup);
        assert!(!startup.confirm_due(due));
        assert_eq!(startup.confirm_deadline(), None);
        startup.on_advertise_ok(due);
        assert!(!startup.confirm_due(due));
        assert!(startup.confirm_due(due + HEALTHY_STABLE_WINDOW));
    }

    #[test]
    fn wait_for_disconnect_requires_explicit_event_or_prior_observation() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = core::pin::pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
                core::hint::spin_loop();
            }
        }

        // Already-observed remote disconnect returns true immediately without polling next().
        let mut polls = 0usize;
        let observed = block_on(wait_for_disconnect_event(
            DisconnectState::Observed,
            Duration::from_millis(20),
            || {
                polls += 1;
                async { panic!("must not poll after Disconnected was already observed") }
            },
        ));
        assert!(observed);
        assert_eq!(polls, 0);

        // Local disconnect request (Pending) must ignore non-disconnect events and wait until
        // an explicit Disconnected event arrives.
        let mut seq = [false, false, true].into_iter();
        let mut consumed = 0usize;
        let confirmed = block_on(wait_for_disconnect_event(
            DisconnectState::Pending,
            Duration::from_millis(200),
            || {
                consumed += 1;
                let is_disc = seq.next().unwrap_or(false);
                async move { is_disc }
            },
        ));
        assert!(confirmed);
        assert_eq!(consumed, 3);

        // When no Disconnected event arrives before the deadline, return false (skip offline work).
        let timed_out = block_on(wait_for_disconnect_event(
            DisconnectState::Pending,
            Duration::from_millis(20),
            core::future::pending::<bool>,
        ));
        assert!(!timed_out);
    }

    #[test]
    fn od162_ble_control_adapter_exposes_real_board_ident_and_validates_commit() {
        use core::future::Future;
        use core::task::{Context, Poll, Waker};
        use od_device::control::DeviceControl;

        fn poll_once<F: Future>(fut: F) -> F::Output {
            let mut cx = Context::from_waker(Waker::noop());
            let mut fut = core::pin::pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => v,
                Poll::Pending => panic!("unexpectedly pending"),
            }
        }

        struct RejectingSink {
            allow_commit: bool,
        }
        impl DisplaySink for RejectingSink {
            type Error = ();
            fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
                self.allow_commit
            }
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial: Option<od_proto::drive_modes::PartialRect>,
            ) -> Result<(), ()> {
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                Ok(())
            }
            async fn abort(&mut self) {}
        }

        let cfg = ApplicationConfiguration {
            name: "X4-Test",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 4,
                supports_partial: false,
            },
            panel_ic_type: 0x05,
            target: FirmwareTarget::Esp32,
            board: Some("xteink-x4"),
            config_blob: &[],
            random_address: None,
        };
        let mut sink = RejectingSink {
            allow_commit: false,
        };
        let mut persistence = NoopConfigPersistence::new(&[]);
        let mut adapter = BleControlAdapter {
            config: &cfg,
            sink: &mut sink,
            persistence: &mut persistence,
        };
        let ident = adapter.ident();
        assert_eq!(ident.display.width, 800);
        assert_eq!(ident.display.height, 480);
        assert_eq!(ident.display.color_scheme, 4);
        assert_eq!(ident.target, FirmwareTarget::Esp32);
        assert_eq!(ident.panel_ic_type, 0x05);
        assert_eq!(ident.board, Some("xteink-x4"));
        assert_eq!(
            poll_once(adapter.commit_config(&[0x01, 0x02])),
            Err(od_device::control::ControlCommitError::Failed)
        );
    }

    #[test]
    fn od162_item15_ble_and_ip_adapters_share_single_board_crypto_identity_and_claim_owner() {
        use core::cell::RefCell;
        use od_device::control::{ident_security_flags, BoardCrypto, DeviceControl};
        use od_device::security::ClaimWindow;

        struct SharedBoardCrypto<'a> {
            uid: [u8; 8],
            dflags: u8,
            rng_counter: &'a RefCell<u8>,
            claim_window: &'a RefCell<ClaimWindow>,
            now_s: u32,
        }
        impl BoardCrypto for SharedBoardCrypto<'_> {
            fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
                let mut c = self.rng_counter.borrow_mut();
                for b in dest.iter_mut() {
                    *b = *c;
                    *c = c.wrapping_add(1);
                }
                true
            }
            fn sec2_uid(&self) -> [u8; 8] {
                self.uid
            }
            fn sec2_dflags(&self) -> u8 {
                self.dflags
            }
            fn sec2_claim_window_s(&self) -> u16 {
                self.claim_window.borrow().remaining_seconds(self.now_s)
            }
            fn sec2_claim_generation(&self) -> Option<u32> {
                self.claim_window.borrow().active_generation(self.now_s)
            }
            fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
                self.claim_window
                    .borrow_mut()
                    .try_reserve(self.now_s, generation)
            }
            fn release_sec2_claim_reservation(&mut self, token: u32) {
                self.claim_window.borrow_mut().release_reservation(token);
            }
            fn consume_sec2_claim_reservation(&mut self, token: u32) {
                self.claim_window.borrow_mut().consume_reservation(token);
            }
        }

        struct BlePersistenceWithCrypto<'a> {
            crypto: SharedBoardCrypto<'a>,
        }
        impl<'a> BleRuntimeHooks for BlePersistenceWithCrypto<'a> {
            type Crypto = SharedBoardCrypto<'a>;
            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }
            fn current_config(&self) -> &[u8] {
                &[]
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
            fn reboot_flag(&self) -> bool {
                false
            }
            fn clear_reboot_flag(&mut self) {}
        }
        impl<'a> ConfigPersistence for BlePersistenceWithCrypto<'a> {
            async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
                Ok(())
            }
            async fn mark_healthy(&mut self) {}
            #[cfg(feature = "bonding")]
            async fn load_bonds(&mut self) -> crate::bond::BondList {
                crate::bond::BondList::new()
            }
            #[cfg(feature = "bonding")]
            async fn save_bond(
                &mut self,
                _bond: &crate::BondInformation,
            ) -> Result<(), ConfigCommitError> {
                Err(ConfigCommitError::Failed)
            }
        }

        struct IpControlWithCrypto<'a> {
            ident: od_device::control::DeviceIdentConfig,
            crypto: SharedBoardCrypto<'a>,
        }
        impl<'a> DeviceControl for IpControlWithCrypto<'a> {
            type Crypto = SharedBoardCrypto<'a>;
            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }
            fn ident(&self) -> od_device::control::DeviceIdentConfig {
                self.ident
            }
            fn current_config(&self) -> &[u8] {
                &[]
            }
            async fn commit_config(
                &mut self,
                _blob: &[u8],
            ) -> Result<(), od_device::control::ControlCommitError> {
                Ok(())
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
        }

        struct ParitySink;
        impl DisplaySink for ParitySink {
            type Error = ();
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial: Option<od_proto::drive_modes::PartialRect>,
            ) -> Result<(), ()> {
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                Ok(())
            }
            async fn abort(&mut self) {}
        }

        let uid = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let dflags = 0xA5;
        let rng_counter = RefCell::new(1u8);
        let claim_window = RefCell::new(ClaimWindow::new());
        claim_window.borrow_mut().open(100, 60);

        let cfg = ApplicationConfiguration {
            name: "Parity-Test",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 0,
                supports_partial: true,
            },
            panel_ic_type: 0x0027,
            target: FirmwareTarget::Nrf52840,
            board: Some("xiao-nrf52"),
            config_blob: &[],
            random_address: None,
        };
        let mut sink = ParitySink;
        let mut ble_persistence = BlePersistenceWithCrypto {
            crypto: SharedBoardCrypto {
                uid,
                dflags,
                rng_counter: &rng_counter,
                claim_window: &claim_window,
                now_s: 110,
            },
        };
        let mut ble_ctrl = BleControlAdapter {
            config: &cfg,
            sink: &mut sink,
            persistence: &mut ble_persistence,
        };
        let mut ip_ctrl = IpControlWithCrypto {
            ident: ble_ctrl.ident(),
            crypto: SharedBoardCrypto {
                uid,
                dflags,
                rng_counter: &rng_counter,
                claim_window: &claim_window,
                now_s: 110,
            },
        };

        // Identical identity, dflags, security flags, and claim window across BLE and IP.
        assert_eq!(ble_ctrl.ident(), ip_ctrl.ident());
        assert_eq!(
            ble_ctrl.board_crypto().sec2_uid(),
            ip_ctrl.board_crypto().sec2_uid()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_uid(), uid);
        assert_eq!(
            ble_ctrl.board_crypto().sec2_dflags(),
            ip_ctrl.board_crypto().sec2_dflags()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_dflags(), dflags);
        assert_eq!(
            ident_security_flags(&ble_ctrl),
            ident_security_flags(&ip_ctrl)
        );
        assert_eq!(
            ble_ctrl.board_crypto().sec2_claim_window_s(),
            ip_ctrl.board_crypto().sec2_claim_window_s()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_claim_window_s(), 50);

        // Competing claim reservation across BLE and IP is arbitrated by the single physical owner.
        let gen = ble_ctrl
            .board_crypto()
            .sec2_claim_generation()
            .expect("claim window open");
        assert_eq!(ip_ctrl.board_crypto().sec2_claim_generation(), Some(gen));
        let token = ble_ctrl
            .board_crypto_mut()
            .try_reserve_sec2_claim(gen)
            .expect("BLE reserves open window");
        assert_eq!(
            ip_ctrl.board_crypto_mut().try_reserve_sec2_claim(gen),
            None,
            "IP must not double-reserve while BLE holds reservation"
        );
        ble_ctrl
            .board_crypto_mut()
            .consume_sec2_claim_reservation(token);
        assert!(!ble_ctrl.board_crypto().sec2_claim_mode());
        assert!(!ip_ctrl.board_crypto().sec2_claim_mode());
        assert_eq!(
            ident_security_flags(&ble_ctrl),
            ident_security_flags(&ip_ctrl)
        );
    }

    #[test]
    fn od162_record_dispatch_timings_tracks_inflate_proto_sack_ooo_and_dup() {
        let mut timings = TransferTimings::default();
        // Compressed data frame with SACK + OOO
        record_dispatch_timings(&mut timings, 244, 1000, 300, true, true, true, true, false);
        assert_eq!(timings.frames_rx, 1);
        assert_eq!(timings.bytes_rx, 244);
        assert_eq!(timings.ble_dispatch_us, 1000);
        assert_eq!(timings.spi_write_us, 300);
        assert_eq!(timings.inflate_us, 700);
        assert_eq!(timings.proto_us, 0);
        assert_eq!(timings.inflate_and_proto_us, 700);
        assert_eq!(timings.sacks_tx, 1);
        assert_eq!(timings.ooo_frames, 1);
        assert_eq!(timings.dup_frames, 0);

        // Uncompressed/control frame with dup, no SACK
        record_dispatch_timings(&mut timings, 12, 250, 0, false, true, false, false, true);
        assert_eq!(timings.frames_rx, 2);
        assert_eq!(timings.bytes_rx, 256);
        assert_eq!(timings.inflate_us, 700);
        assert_eq!(timings.proto_us, 250);
        assert_eq!(timings.inflate_and_proto_us, 950);
        assert_eq!(timings.sacks_tx, 1);
        assert_eq!(timings.ooo_frames, 1);
        assert_eq!(timings.dup_frames, 1);
    }

    #[test]
    fn od162_item11_staged_pipe_rx_stages_sacks_and_parks_ooo_or_control() {
        let mut stage_buf = [0u8; 2 * (2 + CHARACTERISTIC_CAPACITY)];
        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        // Non-pipe mode never accepts staged rx.
        let non_pipe = StagedPipeRx::new(&mut stage_buf, None);
        assert!(!non_pipe.can_rx());

        // Pipe mode with ack_every = 2.
        let mut rx = StagedPipeRx::new(&mut stage_buf, Some(2));
        assert!(rx.can_rx());

        let p0 =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA]).unwrap();
        let p1 =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 0xBB]).unwrap();
        let p_ooo =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 3, 0xDD]).unwrap();

        assert_eq!(rx.record_packet(p0, &mut sack_buf), StagedRxAction::Staged);
        assert!(!rx.is_already_acked(true, 0));
        assert!(rx.can_rx());

        let act = rx.record_packet(p1, &mut sack_buf);
        let StagedRxAction::SendSack { len } = act else {
            panic!("expected SendSack on 2nd in-order frame, got {act:?}");
        };
        assert_eq!(len, 7);
        assert_eq!(sack_buf[0], wire::RESP_ACK as u8);
        assert_eq!(sack_buf[1], wire::CMD_PIPE_WRITE_DATA as u8);
        assert_eq!(sack_buf[2], 1); // seq_acked = 1
                                    // Until mark_sack_sent() is called, frames are NOT considered acked.
        assert!(!rx.is_already_acked(true, 0));
        rx.mark_sack_sent();
        assert!(rx.is_already_acked(true, 0));
        assert!(rx.is_already_acked(true, 1));
        assert!(!rx.is_already_acked(false, 0));

        // Small 4-byte frames still leave room for another full CHARACTERISTIC_CAPACITY frame.
        assert!(rx.can_rx());

        // Even if called directly with an OOO frame, it is parked rather than staged.
        assert_eq!(
            rx.record_packet(p_ooo, &mut sack_buf),
            StagedRxAction::Parked
        );
        // Once a packet is parked, can_rx() must be false until replay drains it.
        assert!(!rx.can_rx());
        let parked = rx.take_parked().expect("OOO frame must be parked");
        assert_eq!(
            parked.as_slice(),
            &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 3, 0xDD]
        );
        assert!(rx.can_rx());

        // Exact-capacity boundary: 1 byte less than `2 + CHARACTERISTIC_CAPACITY` disables can_rx().
        let mut tiny_buf = [0u8; 2 + CHARACTERISTIC_CAPACITY - 1];
        let tiny_rx = StagedPipeRx::new(&mut tiny_buf, Some(1));
        assert!(!tiny_rx.can_rx());

        // Replay yields the 2 staged frames in order.
        let mut cursor = 0usize;
        assert_eq!(
            rx.next_frame(&mut cursor),
            Some(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA][..])
        );
        assert_eq!(
            rx.next_frame(&mut cursor),
            Some(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 0xBB][..])
        );
        assert_eq!(rx.next_frame(&mut cursor), None);
    }
}

#[cfg(kani)]
mod kani_dispatch_proofs {
    use super::*;

    #[kani::proof]
    fn proof_od162_record_dispatch_timings_accounting_and_no_overflow() {
        let mut timings = TransferTimings::default();
        timings.frames_rx = kani::any();
        timings.bytes_rx = kani::any();
        timings.ble_dispatch_us = kani::any();
        timings.spi_write_us = kani::any();
        timings.inflate_us = kani::any();
        timings.proto_us = kani::any();
        timings.sacks_tx = kani::any();
        timings.ooo_frames = kani::any();
        timings.dup_frames = kani::any();

        let prev_inflate = timings.inflate_us;
        let prev_proto = timings.proto_us;
        let prev_sacks = timings.sacks_tx;
        let prev_ooo = timings.ooo_frames;
        let prev_dup = timings.dup_frames;

        let pkt_len: u32 = kani::any();
        let dispatch_us: u64 = kani::any();
        let pkt_spi_us: u64 = kani::any();
        let is_data_frame: bool = kani::any();
        let was_compressed: bool = kani::any();
        let sack_emitted: bool = kani::any();
        let pipe_ooo: bool = kani::any();
        let pipe_dup: bool = kani::any();

        record_dispatch_timings(
            &mut timings,
            pkt_len,
            dispatch_us,
            pkt_spi_us,
            is_data_frame,
            was_compressed,
            sack_emitted,
            pipe_ooo,
            pipe_dup,
        );

        let non_spi = dispatch_us.saturating_sub(pkt_spi_us);
        if is_data_frame && was_compressed {
            assert!(timings.inflate_us == prev_inflate.saturating_add(non_spi));
            assert!(timings.proto_us == prev_proto);
        } else {
            assert!(timings.inflate_us == prev_inflate);
            assert!(timings.proto_us == prev_proto.saturating_add(non_spi));
        }
        assert!(
            timings.inflate_and_proto_us == timings.inflate_us.saturating_add(timings.proto_us)
        );
        assert!(timings.sacks_tx == prev_sacks.saturating_add(u32::from(sack_emitted)));
        assert!(timings.ooo_frames == prev_ooo.saturating_add(u32::from(pipe_ooo)));
        assert!(timings.dup_frames == prev_dup.saturating_add(u32::from(pipe_dup)));
    }

    /// Proves `StagedPipeRx` only advances `next_seq`/`staged_count`/`since_ack` on
    /// in-order `CMD_PIPE_WRITE_DATA`, never marks frames acked before `mark_sack_sent`,
    /// and parks non-sequential or non-pipe frames without corrupting staged counts.
    #[kani::proof]
    fn proof_od162_staged_pipe_rx_invariants() {
        let mut stage_buf = [0u8; 2 * (2 + CHARACTERISTIC_CAPACITY)];
        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let ack_every: u8 = kani::any();
        kani::assume(ack_every >= 1 && ack_every <= 4);
        let op: u8 = kani::any();
        let seq: u8 = kani::any();
        let mark_sent: bool = kani::any();

        let mut rx = StagedPipeRx::new(&mut stage_buf, Some(ack_every));
        rx.next_seq = kani::any();
        let start_seq = rx.next_seq;
        let pkt = DevicePacket::copy_from(&[0x00, op, seq, 0x42]).unwrap();
        let action = rx.record_packet(pkt, &mut sack_buf);

        let is_expected = u32::from(op) == wire::CMD_PIPE_WRITE_DATA && seq == start_seq;
        if is_expected {
            assert!(rx.next_seq == start_seq.wrapping_add(1));
            assert!(rx.staged_count == 1);
            assert!(rx.since_ack == 1);
            assert!(rx.parked_pkt.is_none());
            assert!(!rx.is_already_acked(true, 0));
            if ack_every == 1 {
                assert!(matches!(action, StagedRxAction::SendSack { len: 7 }));
                if mark_sent {
                    rx.mark_sack_sent();
                    assert!(rx.acked_count == 1);
                    assert!(rx.since_ack == 0);
                    assert!(rx.is_already_acked(true, 0));
                    assert!(!rx.is_already_acked(false, 0));
                }
            } else {
                assert!(matches!(action, StagedRxAction::Staged));
            }
        } else {
            assert!(matches!(action, StagedRxAction::Parked));
            assert!(rx.next_seq == start_seq);
            assert!(rx.staged_count == 0);
            assert!(rx.since_ack == 0);
            assert!(rx.acked_count == 0);
            assert!(!rx.can_rx());
            assert!(rx.parked_pkt.is_some());
        }
    }
}
