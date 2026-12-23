//! Seeed XIAO nRF52840 Plus Unified Compressed OTA sink backed by `od_nrf::ota`
//! (`embassy-boot`) with the DFU staging slot on onboard 2 MiB QSPI NOR flash
//! (`P25Q16H`) and `BOOTLOADER_STATE` on internal NVMC (`od_nrf::storage::SharedFlash`).

use crate::reset_log::{self, Phase};
use embassy_nrf::qspi::Qspi;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::once_lock::OnceLock;
use od_device::ota::OtaConfirmOutcome;
use od_nrf::ota::{NrfOtaChannel, OtaProgressHooks, OtaProgressPhase};
use od_nrf::qspi::DormantQspi;
use od_nrf::storage::SharedFlash;
use od_nrf::timeslot_flash::TimeslotFlash;
use static_cell::StaticCell;

/// Active application slot size (892 KiB = `0x0000_3000..0x000E_2000`).
const ACTIVE_SLOT_SIZE: u32 = 892 * 1024;
const BUILD_IDENTITY: &[u8] = env!("OD_BUILD_IDENTITY").as_bytes();

pub type SharedQspiDfu = Mutex<NoopRawMutex, DormantQspi<'static>>;

/// Single-core executor pointer wrapper so `&'static Mutex<NoopRawMutex, Qspi>`
/// can be registered once at boot and retrieved from OTA tasks on the same executor.
#[derive(Clone, Copy)]
struct SingleCoreQspiRef(&'static SharedQspiDfu);
// SAFETY: `od-device-xiao-nrf52` runs a single thread-mode Embassy executor on Cortex-M4;
// all OTA/flash tasks execute cooperatively on that single thread.
unsafe impl Sync for SingleCoreQspiRef {}

static QSPI_DFU_CELL: StaticCell<SharedQspiDfu> = StaticCell::new();
static QSPI_DFU_REF: OnceLock<SingleCoreQspiRef> = OnceLock::new();
static OTA_CHANNEL: NrfOtaChannel = NrfOtaChannel::new();

pub struct ResetLogHooks;

impl OtaProgressHooks for ResetLogHooks {
    fn progress(phase: OtaProgressPhase, offset: u32) {
        let mapped = match phase {
            OtaProgressPhase::Idle => Phase::Idle,
            OtaProgressPhase::Receiving => Phase::Receiving,
            OtaProgressPhase::WaitingForErase => Phase::WaitingForErase,
            OtaProgressPhase::Writing => Phase::Writing,
            OtaProgressPhase::Verifying => Phase::Verifying,
            OtaProgressPhase::MarkingUpdated => Phase::MarkingUpdated,
            OtaProgressPhase::UpdateReady => Phase::UpdateReady,
        };
        reset_log::progress(mapped, offset);
    }

    fn erase(offset: Option<u32>) {
        reset_log::erase(offset);
    }
}

pub type NrfOtaSink<'a> =
    od_nrf::ota::NrfOtaSink<'a, DormantQspi<'static>, TimeslotFlash<'static>, ResetLogHooks>;

#[allow(dead_code)]
pub fn new_sink(state_flash: &SharedFlash) -> NrfOtaSink<'_> {
    new_sink_for_transport(state_flash, 1)
}

pub fn new_sink_for_transport(state_flash: &SharedFlash, transport_tag: u8) -> NrfOtaSink<'_> {
    od_nrf::ota::NrfOtaSink::new(
        &OTA_CHANNEL,
        qspi_dfu(),
        state_flash,
        ACTIVE_SLOT_SIZE,
        BUILD_IDENTITY,
        transport_tag,
    )
}

/// Register the onboard QSPI NOR flash as the `embassy-boot` DFU staging store
/// and immediately place QSPI + `P25Q16H` into `<1 uA` dormant DPM state.
/// Must be called once during boot before spawning [`erase_worker`] or starting OTA.
pub fn init_qspi_dfu(qspi: Qspi<'static>) -> &'static SharedQspiDfu {
    let shared = QSPI_DFU_CELL.init(Mutex::new(DormantQspi::new(qspi)));
    let _ = QSPI_DFU_REF.init(SingleCoreQspiRef(shared));
    shared
}

fn qspi_dfu() -> Option<&'static SharedQspiDfu> {
    QSPI_DFU_REF.try_get().map(|r| r.0)
}

/// Last 4 KiB sector of the 2 MiB QSPI NOR (`0x001F_F000`, well above the 896 KiB DFU slot)
/// reserved for persistent OpenThread SRP ECDSA key & SLAAC IID settings.
#[cfg(feature = "thread")]
const OT_SETTINGS_QSPI_OFFSET: u32 = 0x001F_F000;
#[cfg(feature = "thread")]
const OT_SETTINGS_MAGIC: [u8; 4] = *b"OTST";
#[cfg(feature = "thread")]
const OT_SETTINGS_HDR_LEN: usize = 8;
#[cfg(feature = "thread")]
const OT_SETTINGS_MAX_PAYLOAD: usize = 512;

#[cfg(feature = "thread")]
#[repr(align(4))]
struct AlignedOtBuf([u8; OT_SETTINGS_HDR_LEN + OT_SETTINGS_MAX_PAYLOAD]);

/// Load persisted OpenThread settings blob from external QSPI NOR.
/// Returns `0` if absent, corrupt, or explicitly saved as empty (`T9`).
#[cfg(feature = "thread")]
pub async fn load_ot_settings(out: &mut [u8]) -> usize {
    let Some(qspi_mutex) = qspi_dfu() else {
        return 0;
    };
    let mut raw = AlignedOtBuf([0u8; OT_SETTINGS_HDR_LEN + OT_SETTINGS_MAX_PAYLOAD]);
    {
        let mut qspi = qspi_mutex.lock().await;
        if let Err(err) = qspi.read(OT_SETTINGS_QSPI_OFFSET, &mut raw.0).await {
            crate::usb_println!("thread: qspi read err={:?}", err);
            return 0;
        }
    }
    if raw.0[..4] != OT_SETTINGS_MAGIC {
        return 0;
    }
    let len = usize::from(u16::from_le_bytes([raw.0[4], raw.0[5]]));
    let stored_crc = u16::from_le_bytes([raw.0[6], raw.0[7]]);
    if len > OT_SETTINGS_MAX_PAYLOAD || len > out.len() {
        return 0;
    }
    let payload = &raw.0[OT_SETTINGS_HDR_LEN..OT_SETTINGS_HDR_LEN + len];
    if od_proto::config::crc16_ccitt_false(payload) != stored_crc {
        return 0;
    }
    if len > 0 {
        out[..len].copy_from_slice(payload);
    }
    len
}

/// Persist OpenThread settings blob (including an explicit empty state when
/// `data` is empty after deleting the final tracked key) into external QSPI
/// NOR (`0x001F_F000`) (`T9`).
#[cfg(feature = "thread")]
pub async fn save_ot_settings(data: &[u8]) -> od_device_net::thread_config::OtSettingsSaveResult {
    use od_device_net::thread_config::OtSettingsSaveResult;
    if data.len() > OT_SETTINGS_MAX_PAYLOAD {
        return OtSettingsSaveResult::Failed;
    }
    let Some(qspi_mutex) = qspi_dfu() else {
        return OtSettingsSaveResult::Failed;
    };
    let aligned_len = (OT_SETTINGS_HDR_LEN + data.len()).next_multiple_of(4);
    let mut raw = AlignedOtBuf([0xFFu8; OT_SETTINGS_HDR_LEN + OT_SETTINGS_MAX_PAYLOAD]);
    raw.0[..4].copy_from_slice(&OT_SETTINGS_MAGIC);
    raw.0[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
    let crc = od_proto::config::crc16_ccitt_false(data);
    raw.0[6..8].copy_from_slice(&crc.to_le_bytes());
    if !data.is_empty() {
        raw.0[OT_SETTINGS_HDR_LEN..OT_SETTINGS_HDR_LEN + data.len()].copy_from_slice(data);
    }

    let mut qspi = qspi_mutex.lock().await;
    if let Err(err) = qspi.erase(OT_SETTINGS_QSPI_OFFSET).await {
        crate::usb_println!("thread: qspi erase err={:?}", err);
        return OtSettingsSaveResult::Failed;
    }
    if let Err(err) = qspi
        .write(OT_SETTINGS_QSPI_OFFSET, &raw.0[..aligned_len])
        .await
    {
        crate::usb_println!("thread: qspi write err={:?}", err);
        return OtSettingsSaveResult::Failed;
    }
    OtSettingsSaveResult::Saved
}

/// Erase one 4 KiB QSPI sector ahead of incoming OTA writes.
#[embassy_executor::task]
pub async fn erase_worker(dfu_flash: &'static SharedQspiDfu, state_flash: &'static SharedFlash) {
    od_nrf::ota::run_erase_worker::<DormantQspi<'static>, TimeslotFlash<'static>, ResetLogHooks>(
        &OTA_CHANNEL,
        dfu_flash,
        state_flash,
    )
    .await
}

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback),
/// retrying transient flash errors up to `OTA_CONFIRM_MAX_ATTEMPTS` times.
pub async fn mark_ota_booted(state_flash: &SharedFlash) -> OtaConfirmOutcome {
    let Some(dfu_flash) = qspi_dfu() else {
        return OtaConfirmOutcome::Failed;
    };
    od_nrf::ota::mark_ota_booted(dfu_flash, state_flash).await
}
