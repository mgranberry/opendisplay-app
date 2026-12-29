#![no_std]

//! Shared Trouble BLE application for the named device targets.

mod advertising;
#[cfg(feature = "bonding")]
pub mod bond;
#[cfg(feature = "central")]
pub mod central;
mod gatt_reply;
mod link_tuning;
#[cfg(feature = "bonding")]
pub mod offline_erase;
mod persistence;
mod session;
pub mod staged_rx;

pub use advertising::notify_msd_telemetry_changed;
pub use link_tuning::LinkController;
pub use persistence::{
    AsyncBondSector, BleRuntimeHooks, ConfigCommitError, ConfigPersistence, NoopConfigPersistence,
    SharedConfigPersistence,
};

use advertising::{
    accept_next_connection, drain_disconnect, AdvStartupSupervisor, DisconnectState,
    ReadyToAdvertise,
};
use link_tuning::{tune_link, LinkMonitor};
use session::serve_client;

use core::cell::RefCell;
use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_time::Instant;
#[cfg(feature = "ota-rodie")]
use od_device::ota::OtaReceiver;
use od_device::ota::{NoopOtaSink, OtaSink};
#[cfg(feature = "ota-smp")]
use od_device::smp_ota::SmpOtaReceiver;
use od_device::{DeviceLogger, DisplayConfiguration, DisplaySink, LoggingSink, SharedDevice};
#[cfg(feature = "ota-smp")]
use od_ota::smp::{SmpReassembler, SMP_MAX_PACKET_LEN};
#[cfg(test)]
use od_proto::config_read::NEXT_DATA_LEN;
use od_proto::identity::FirmwareTarget;
use od_proto::response::EncodeError;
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
pub(crate) const CHARACTERISTIC_CAPACITY: usize = 244;

/// Private OD-139 read, pinned in `specs/rodie_extensions.yaml` and `devices/xteink-x4/SLEEP-TRIAL.md`.
#[cfg(feature = "sleep-trace")]
pub use od_proto::generated::rodie_extensions::CMD_SLEEP_TRACE;
pub(crate) const OPENDISPLAY_BLE_SERVICE_UUID_16: u16 = 0x2446;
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
pub use od_device::control::{
    build_msd_payload, build_msd_payload_from, MsdTelemetry, TransferTimings, TransferTransport,
    MSD_CHIP_TEMPERATURE_INDEX, MSD_EXTRA_DYNAMIC_LEN, MSD_PAYLOAD_LEN, MSD_STATUS_BYTE_INDEX,
};

pub fn build_read_msd_reply(telemetry: MsdTelemetry) -> [u8; 4 + MSD_PAYLOAD_LEN] {
    let mut reply = [0u8; 4 + MSD_PAYLOAD_LEN];
    let _ = od_device::control::encode_msd_reply(&build_msd_payload_from(telemetry), &mut reply);
    reply
}

#[cfg(not(feature = "ota-smp"))]
#[gatt_server]
pub(crate) struct Server {
    display: DisplayService,
}

#[cfg(feature = "ota-smp")]
#[gatt_server]
pub(crate) struct Server {
    display: DisplayService,
    smp: SmpService,
}

#[gatt_service(uuid = "2446")]
struct DisplayService {
    #[characteristic(uuid = "2446", write, write_without_response, notify)]
    command: heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
}

#[cfg(feature = "ota-smp")]
#[gatt_service(uuid = "8d53dc1d-1db7-4cd3-868b-8a527460aa84")]
struct SmpService {
    #[characteristic(
        uuid = "da2e7828-fbce-4e01-ae9e-261174997c48",
        write,
        write_without_response,
        notify
    )]
    characteristic: heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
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

/// Complete the post-`drain_disconnect` lifecycle boundary for a BLE serving loop.
///
/// Only a confirmed `GattConnectionEvent::Disconnected` (`confirmed_offline == true`)
/// may clear `on_ble_connected(false)` (releasing sleep and `CMD_POWER_OFF` shutdown
/// guards) and authorize `on_ble_offline()` flash maintenance. When `drain_disconnect()`
/// exceeds its 35 s BLE supervision-timeout budget (`confirmed_offline == false`), the
/// controller slot may be wedged and link state is unconfirmed: fail closed by keeping
/// `ble_connected` latched, skipping `on_ble_offline()`, and reporting a fatal BLE error
/// (`on_ble_fatal`) so production boards reboot out of the wedged controller state.
async fn finish_ble_session<P, DrainFut>(persistence: &mut P, drain: DrainFut) -> ReadyToAdvertise
where
    P: ConfigPersistence,
    DrainFut: core::future::Future<Output = ReadyToAdvertise>,
{
    let ready = drain.await;
    if ready.confirmed_offline {
        persistence.on_ble_connected(false);
        persistence.on_ble_offline().await;
    } else {
        persistence.on_ble_fatal(format_args!(
            "disconnect drain timed out without HCI DisconnectionComplete"
        ));
    }
    ready
}

fn select_tuned_disconnect_state(outcome: Either<DisconnectState, ()>) -> DisconnectState {
    match outcome {
        Either::First(state) => state,
        Either::Second(()) => DisconnectState::Pending,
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
    #[cfg(feature = "ota-rodie")]
    let ota_rx = {
        static OTA_RX_PLAIN: StaticCell<OtaReceiver> = StaticCell::new();
        OTA_RX_PLAIN.init_with(OtaReceiver::default)
    };
    #[cfg(feature = "ota-smp")]
    let (smp_rx, smp_reassembler) = {
        static SMP_RX_PLAIN: StaticCell<SmpOtaReceiver> = StaticCell::new();
        static SMP_REASM_PLAIN: StaticCell<SmpReassembler<SMP_MAX_PACKET_LEN>> = StaticCell::new();
        (
            SMP_RX_PLAIN.init_with(SmpOtaReceiver::default),
            SMP_REASM_PLAIN.init_with(SmpReassembler::new),
        )
    };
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
                #[cfg(feature = "ota-smp")]
                &server.smp.characteristic,
                config,
                &device,
                &mut sink,
                &mut persistence,
                &mut ota_sink,
                #[cfg(feature = "ota-rodie")]
                ota_rx,
                #[cfg(feature = "ota-smp")]
                smp_rx,
                #[cfg(feature = "ota-smp")]
                smp_reassembler,
                &monitor,
                &mut startup,
                session_scratch,
                wire_stage,
            )
            .await;
            ready = finish_ble_session(
                &mut persistence,
                drain_disconnect(connection, active, disconnect_state),
            )
            .await;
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
    #[cfg(feature = "ota-rodie")]
    let ota_rx = {
        static OTA_RX_TUNED: StaticCell<OtaReceiver> = StaticCell::new();
        OTA_RX_TUNED.init_with(OtaReceiver::default)
    };
    #[cfg(feature = "ota-smp")]
    let (smp_rx, smp_reassembler) = {
        static SMP_RX_TUNED: StaticCell<SmpOtaReceiver> = StaticCell::new();
        static SMP_REASM_TUNED: StaticCell<SmpReassembler<SMP_MAX_PACKET_LEN>> = StaticCell::new();
        (
            SMP_RX_TUNED.init_with(SmpOtaReceiver::default),
            SMP_REASM_TUNED.init_with(SmpReassembler::new),
        )
    };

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
        let disconnect_state = select_tuned_disconnect_state(
            select(
                serve_client::<_, _, _, FRAME>(
                    &connection,
                    &server.display.command,
                    #[cfg(feature = "ota-smp")]
                    &server.smp.characteristic,
                    config,
                    device,
                    &mut sink,
                    &mut persistence,
                    &mut ota_sink,
                    #[cfg(feature = "ota-rodie")]
                    ota_rx,
                    #[cfg(feature = "ota-smp")]
                    smp_rx,
                    #[cfg(feature = "ota-smp")]
                    smp_reassembler,
                    &monitor,
                    &mut startup,
                    session_scratch,
                    wire_stage,
                ),
                tune_link(connection.raw(), stack, &monitor),
            )
            .await,
        );
        ready = finish_ble_session(
            &mut persistence,
            drain_disconnect(connection, active, disconnect_state),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_device::MAX_DEVICE_REPLY_LEN;
    use od_proto::generated::wire_constants as wire;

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
        let mut client = session::Client::connect(&device).unwrap();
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
        let sreply = device.borrow_mut().on_request(1, &frame[..slen]).unwrap();
        assert!(sreply.begin_frame_pending);
        assert!(device.borrow().is_upload_active());
        pt.handle_frame(sreply.response()).unwrap();
        let (_, dlen0) = pt.next_data_frame(&[0x33; 5], &mut frame).unwrap();
        let dreply0 = device.borrow_mut().on_request(1, &frame[..dlen0]).unwrap();
        assert!(!dreply0.response().is_empty());
        assert!(!device.borrow().has_pending_sack(1));
        pt.handle_frame(dreply0.response()).unwrap();
        let (_, dlen1) = pt.next_data_frame(&[0x44; 5], &mut frame).unwrap();
        let dreply1 = device.borrow_mut().on_request(1, &frame[..dlen1]).unwrap();
        assert!(dreply1.response().is_empty());
        assert!(device.borrow().has_pending_sack(1));
        let mut sack = [0u8; MAX_DEVICE_REPLY_LEN];
        let sack_len = device.borrow_mut().encode_idle_sack(1, &mut sack).unwrap();
        assert!(sack_len > 0);
        assert!(!device.borrow().has_pending_sack(1));
        assert!(client.disconnect());
        assert!(!device.borrow().is_upload_active());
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
    fn disconnect_drain_timeout_keeps_connected_guard_latched_on_both_serving_paths() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        use od_device::control::NoopBoardCrypto;
        use od_device::power::{BoardTelemetry, LatchedSleepLock, SleepLevel, SleepLock};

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

        struct RecordingPersistence<'a> {
            crypto: NoopBoardCrypto,
            telemetry: BoardTelemetry,
            ble_connected_guard: LatchedSleepLock<'a>,
            connected_events: [bool; 8],
            connected_event_len: usize,
            offline_calls: usize,
            fatal_calls: usize,
        }

        impl<'a> RecordingPersistence<'a> {
            fn new(sleep_lock: &'a SleepLock) -> Self {
                Self {
                    crypto: NoopBoardCrypto,
                    telemetry: BoardTelemetry::new(),
                    ble_connected_guard: LatchedSleepLock::new(sleep_lock, SleepLevel::Deep),
                    connected_events: [false; 8],
                    connected_event_len: 0,
                    offline_calls: 0,
                    fatal_calls: 0,
                }
            }

            fn events(&self) -> &[bool] {
                &self.connected_events[..self.connected_event_len]
            }
        }

        impl BleRuntimeHooks for RecordingPersistence<'_> {
            type Crypto = NoopBoardCrypto;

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
                unreachable!("reboot not expected in disconnect drain test")
            }

            fn on_ble_connected(&mut self, connected: bool) {
                self.connected_events[self.connected_event_len] = connected;
                self.connected_event_len += 1;
                self.telemetry.set_ble_connected(connected);
                let _ = self.ble_connected_guard.sync(connected);
            }

            fn reboot_flag(&self) -> bool {
                false
            }

            fn clear_reboot_flag(&mut self) {}

            fn on_ble_fatal(&mut self, _msg: core::fmt::Arguments<'_>) {
                self.fatal_calls += 1;
            }
        }

        impl ConfigPersistence for RecordingPersistence<'_> {
            async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
                Ok(())
            }

            async fn mark_healthy(&mut self) {}

            async fn on_ble_offline(&mut self) {
                assert!(
                    !self.telemetry.is_ble_connected(),
                    "on_ble_connected(false) must run before on_ble_offline()"
                );
                self.offline_calls += 1;
            }

            #[cfg(feature = "bonding")]
            async fn load_bonds(&mut self) -> BondList {
                BondList::new()
            }

            #[cfg(feature = "bonding")]
            async fn save_bond(&mut self, _bond: &trouble_host::BondInformation) -> bool {
                true
            }
        }

        // 1. Untuned serving path (`run_with_sink_impl`): drain timeout (`confirmed_offline == false`)
        //    must fail closed — invoke `on_ble_fatal`, keep nRF52 sleep guard held and X4 telemetry
        //    connected, skip `on_ble_offline()`, and block `confirm_advertising_healthy()` even if
        //    advertising restarts for > 3 s.
        let sleep_lock = SleepLock::new();
        let mut untuned = RecordingPersistence::new(&sleep_lock);
        untuned.on_ble_connected(true);
        assert!(!sleep_lock.can_deep_sleep());
        assert!(untuned.telemetry.is_ble_connected());

        let ready = block_on(finish_ble_session(&mut untuned, async {
            ReadyToAdvertise {
                confirmed_offline: false,
            }
        }));
        assert!(!ready.confirmed_offline);
        assert_eq!(untuned.events(), &[true]);
        assert_eq!(untuned.offline_calls, 0);
        assert_eq!(untuned.fatal_calls, 1);
        assert!(
            !sleep_lock.can_deep_sleep(),
            "drain timeout must keep connected sleep guard latched"
        );
        assert!(
            untuned.telemetry.is_ble_connected(),
            "drain timeout must keep connected telemetry latched"
        );
        let t0 = Instant::from_secs(100);
        let mut startup = AdvStartupSupervisor::new(t0);
        startup.on_advertise_ok(t0);
        ready.prepare_advertising(&mut startup);
        startup.on_advertise_ok(t0 + embassy_time::Duration::from_secs(1));
        assert!(
            !startup.confirm_due(t0 + embassy_time::Duration::from_secs(10)),
            "confirm_advertising_healthy must stay blocked after unconfirmed disconnect"
        );
        // Explicitly release the linear sleep-lock guard before dropping the test harness.
        untuned.ble_connected_guard.release();

        // 2. Tuned serving path (`run_peripheral_loop`): `select(serve_client, tune_link)`
        //    exiting via `tune_link` maps to `DisconnectState::Pending`; a subsequent drain
        //    timeout (`confirmed_offline == false`) must likewise fail closed.
        assert_eq!(
            select_tuned_disconnect_state(Either::Second(())),
            DisconnectState::Pending
        );
        assert_eq!(
            select_tuned_disconnect_state(Either::First(DisconnectState::Observed)),
            DisconnectState::Observed
        );

        let sleep_lock_tuned = SleepLock::new();
        let mut tuned = RecordingPersistence::new(&sleep_lock_tuned);
        tuned.on_ble_connected(true);
        let ready = block_on(finish_ble_session(&mut tuned, async {
            ReadyToAdvertise {
                confirmed_offline: false,
            }
        }));
        assert!(!ready.confirmed_offline);
        assert_eq!(tuned.events(), &[true]);
        assert_eq!(tuned.offline_calls, 0);
        assert_eq!(tuned.fatal_calls, 1);
        assert!(!sleep_lock_tuned.can_deep_sleep());
        assert!(tuned.telemetry.is_ble_connected());
        let mut startup_tuned = AdvStartupSupervisor::new(t0);
        startup_tuned.on_advertise_ok(t0);
        ready.prepare_advertising(&mut startup_tuned);
        startup_tuned.on_advertise_ok(t0 + embassy_time::Duration::from_secs(1));
        assert!(!startup_tuned.confirm_due(t0 + embassy_time::Duration::from_secs(10)));

        // 3. Once a subsequent disconnect IS explicitly confirmed (`confirmed_offline == true`),
        //    `on_ble_connected(false)` releases the sleep guard before `on_ble_offline()` runs,
        //    and `prepare_advertising` clears the unconfirmed-disconnect latch.
        tuned.on_ble_connected(true);
        let ready = block_on(finish_ble_session(&mut tuned, async {
            ReadyToAdvertise {
                confirmed_offline: true,
            }
        }));
        assert!(ready.confirmed_offline);
        assert_eq!(tuned.events(), &[true, true, false]);
        assert_eq!(tuned.offline_calls, 1);
        assert_eq!(tuned.fatal_calls, 1);
        assert!(sleep_lock_tuned.can_deep_sleep());
        assert!(!tuned.telemetry.is_ble_connected());
        ready.prepare_advertising(&mut startup_tuned);
        let t_recover = t0 + embassy_time::Duration::from_secs(20);
        startup_tuned.on_advertise_ok(t_recover);
        assert!(startup_tuned.confirm_due(t_recover + embassy_time::Duration::from_secs(5)));
    }
}
