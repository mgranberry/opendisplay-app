//! Seeed XIAO nRF52840 Plus Unified Compressed OTA sink backed by `embassy-boot`
//! with the DFU staging slot on onboard 2 MiB QSPI NOR flash (`P25Q16H`) and
//! `BOOTLOADER_STATE` on internal NVMC (`od_nrf::storage::SharedFlash`).

use crate::reset_log::{self, Phase};
use embassy_boot::{AlignedBuffer, FirmwareUpdater, FirmwareUpdaterConfig, State};
use embassy_nrf::qspi::Qspi;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::mutex::Mutex;
use embassy_sync::once_lock::OnceLock;
use embassy_sync::signal::Signal;
use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};
use od_device::ota::{
    confirm_ota_async_with_retries, OtaBootState, OtaConfirmOutcome, OtaEraseRequest,
    OtaEraseResponse, OtaSink, OtaSlotGuard, OtaSlotLease, OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_nrf::storage::SharedFlash;
use od_ota::wire::{OtaErrorCode, OtaTarget};
use static_cell::StaticCell;

/// Active application slot size (892 KiB = `0x0000_3000..0x000E_2000`).
const ACTIVE_SLOT_SIZE: u32 = 892 * 1024;
/// QSPI / NVMC erase sector size (4 KiB).
const ERASE_SIZE: u32 = 4096;
/// Batch one 4 KiB sector per write.
const STAGE_LEN: usize = ERASE_SIZE as usize;
const READBACK_LEN: usize = 256;

pub type SharedQspiDfu = Mutex<NoopRawMutex, Qspi<'static>>;

/// Single-core executor pointer wrapper so `&'static Mutex<NoopRawMutex, Qspi>`
/// can be registered once at boot and retrieved from OTA tasks on the same executor.
#[derive(Clone, Copy)]
struct SingleCoreQspiRef(&'static SharedQspiDfu);
// SAFETY: `od-device-xiao-nrf52` runs a single thread-mode Embassy executor on Cortex-M4;
// all OTA/flash tasks execute cooperatively on that single thread.
unsafe impl Sync for SingleCoreQspiRef {}

static QSPI_DFU_CELL: StaticCell<SharedQspiDfu> = StaticCell::new();
static QSPI_DFU_REF: OnceLock<SingleCoreQspiRef> = OnceLock::new();

static OTA_SLOT: OtaSlotGuard = OtaSlotGuard::new();
static ERASE_REQUEST: Signal<CriticalSectionRawMutex, OtaEraseRequest> = Signal::new();
static ERASE_RESULT: Signal<CriticalSectionRawMutex, OtaEraseResponse> = Signal::new();

/// Register the onboard QSPI NOR flash as the `embassy-boot` DFU staging store.
/// Must be called once during boot before spawning [`erase_worker`] or starting OTA.
pub fn init_qspi_dfu(qspi: Qspi<'static>) -> &'static SharedQspiDfu {
    let shared = QSPI_DFU_CELL.init(Mutex::new(qspi));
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
    loop {
        let req = ERASE_REQUEST.wait().await;
        reset_log::erase(Some(req.offset));
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, state_flash).dfu;
        let result = dfu
            .erase(req.offset, req.offset + ERASE_SIZE)
            .await
            .map_err(|_| OtaErrorCode::FlashError);
        reset_log::erase(None);
        ERASE_RESULT.signal(OtaEraseResponse {
            generation: req.generation,
            offset: req.offset,
            result,
        });
    }
}

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback),
/// retrying transient flash errors up to [`OTA_CONFIRM_MAX_ATTEMPTS`] times.
pub async fn mark_ota_booted(state_flash: &SharedFlash) -> OtaConfirmOutcome {
    let Some(dfu_flash) = qspi_dfu() else {
        return OtaConfirmOutcome::Failed;
    };
    confirm_ota_async_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, async || {
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        match updater.get_state().await {
            Ok(State::Boot) => OtaConfirmOutcome::AlreadyValid,
            Ok(_) => match updater.mark_booted().await {
                Ok(()) => OtaConfirmOutcome::Confirmed,
                Err(_) => OtaConfirmOutcome::Failed,
            },
            Err(_) => OtaConfirmOutcome::Failed,
        }
    })
    .await
}

/// `embassy-boot` OTA sink writing staged firmware to external QSPI NOR (`P25Q16H`).
pub struct NrfOtaSink<'a> {
    state_flash: &'a SharedFlash,
    transport_tag: u8,
    active_lease: Option<OtaSlotLease<'static>>,
    stage_len: usize,
    stage_base: u32,
    image_len: u32,
    next_erase: u32,
    erase_pending: bool,
    staged_ready: bool,
}

impl<'a> NrfOtaSink<'a> {
    #[allow(dead_code)]
    pub fn new(state_flash: &'a SharedFlash) -> Self {
        Self::new_for_transport(state_flash, 1)
    }

    pub fn new_for_transport(state_flash: &'a SharedFlash, transport_tag: u8) -> Self {
        Self {
            state_flash,
            transport_tag,
            active_lease: None,
            stage_len: 0,
            stage_base: 0,
            image_len: 0,
            next_erase: 0,
            erase_pending: false,
            staged_ready: false,
        }
    }

    fn schedule_erase(&mut self) {
        if let Some(lease) = self.active_lease.as_ref() {
            if self.next_erase < self.image_len && !self.erase_pending {
                self.erase_pending = true;
                ERASE_REQUEST.signal(lease.erase_request(self.next_erase));
            }
        }
    }

    async fn wait_for_erase(&mut self) -> Result<(), OtaErrorCode> {
        if self.erase_pending {
            let lease = self.active_lease.as_ref().ok_or(OtaErrorCode::BadState)?;
            let expected_offset = self.next_erase;
            let result = loop {
                let resp = ERASE_RESULT.wait().await;
                if let Some(matched) = lease.match_erase_response(resp, expected_offset) {
                    break matched;
                }
            };
            self.erase_pending = false;
            result?;
            self.next_erase += ERASE_SIZE;
        }
        Ok(())
    }

    async fn flush_stage(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.stage_len == 0 {
            return Ok(());
        }
        if stage.len() < STAGE_LEN || self.stage_len > STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        let dfu_flash = qspi_dfu().ok_or(OtaErrorCode::FlashError)?;
        let aligned_len = self.stage_len.next_multiple_of(4);
        stage[self.stage_len..aligned_len].fill(0xFF);

        if self.next_erase <= self.stage_base {
            reset_log::progress(Phase::WaitingForErase, self.stage_base);
            self.wait_for_erase().await?;
        }
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash).dfu;
        reset_log::progress(Phase::Writing, self.stage_base);
        dfu.write(self.stage_base, &stage[..aligned_len])
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        reset_log::progress(Phase::Verifying, self.stage_base);
        #[repr(align(4))]
        struct AlignedReadback([u8; READBACK_LEN]);
        let mut written = AlignedReadback([0u8; READBACK_LEN]);
        for (index, expected) in stage[..aligned_len].chunks(READBACK_LEN).enumerate() {
            let offset = self.stage_base + (index * READBACK_LEN) as u32;
            let readback = &mut written.0[..expected.len()];
            dfu.read(offset, readback)
                .await
                .map_err(|_| OtaErrorCode::FlashError)?;
            if readback != expected {
                return Err(OtaErrorCode::FlashError);
            }
        }

        self.stage_base += self.stage_len as u32;
        self.stage_len = 0;
        Ok(())
    }
}

impl OtaSink for NrfOtaSink<'_> {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Nrf52840)
    }

    fn slot_size(&self) -> u32 {
        ACTIVE_SLOT_SIZE
    }

    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
        if total_len > ACTIVE_SLOT_SIZE {
            return Err(OtaErrorCode::ImageTooLarge);
        }
        if total_len == 0 {
            return Err(OtaErrorCode::LengthMismatch);
        }
        let lease = OTA_SLOT
            .try_acquire_lease(self.transport_tag)
            .ok_or(OtaErrorCode::Busy)?;
        // Any early `?` return or cancellation drops `lease` and releases `OTA_SLOT`.
        let dfu_flash = qspi_dfu().ok_or(OtaErrorCode::FlashError)?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        let state = updater
            .get_state()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        if state != State::Boot {
            return Err(OtaErrorCode::BadState);
        }
        self.active_lease = Some(lease);
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = total_len;
        self.staged_ready = false;
        reset_log::progress(Phase::Receiving, 0);
        self.next_erase = 0;
        self.schedule_erase();
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        mut data: &[u8],
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        if stage.len() < STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        if offset != self.stage_base + self.stage_len as u32 {
            return Err(OtaErrorCode::BadState);
        }
        if self.image_len == 0 {
            return Err(OtaErrorCode::BadState);
        }
        if data.len() > (self.image_len - offset) as usize {
            return Err(OtaErrorCode::LengthMismatch);
        }
        while !data.is_empty() {
            let take = (STAGE_LEN - self.stage_len).min(data.len());
            stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
            self.stage_len += take;
            data = &data[take..];
            reset_log::progress(Phase::Receiving, self.stage_base + self.stage_len as u32);
            if self.stage_len == STAGE_LEN {
                self.flush_stage(stage).await?;
                reset_log::progress(Phase::Receiving, self.stage_base);
                self.schedule_erase();
            }
        }
        Ok(())
    }

    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        self.finish_staged(stage).await?;
        self.mark_staged_pending().await
    }

    async fn finish_staged(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.image_len == 0 || self.stage_base + self.stage_len as u32 != self.image_len {
            return Err(OtaErrorCode::LengthMismatch);
        }
        self.flush_stage(stage).await?;
        let _ = self.wait_for_erase().await;
        self.image_len = 0;
        self.staged_ready = true;
        self.active_lease = None;
        Ok(())
    }

    async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
        if !self.staged_ready {
            return Err(OtaErrorCode::BadState);
        }
        let dfu_flash = qspi_dfu().ok_or(OtaErrorCode::FlashError)?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        reset_log::progress(Phase::MarkingUpdated, self.stage_base);
        updater
            .mark_updated()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        reset_log::progress(Phase::UpdateReady, self.stage_base);
        Ok(())
    }

    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        Ok(mark_ota_booted(self.state_flash).await)
    }

    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        let dfu_flash = qspi_dfu().ok_or(OtaErrorCode::FlashError)?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        match updater.get_state().await {
            Ok(State::Boot) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: false,
            }),
            Ok(State::Swap | State::DfuDetach) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: true,
            }),
            Ok(State::Revert) => Ok(OtaBootState {
                active_confirmed: false,
                active_pending_verify: true,
                inactive_pending: false,
            }),
            Err(_) => Err(OtaErrorCode::FlashError),
        }
    }

    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        self.abort().await;
        Ok(())
    }

    async fn abort(&mut self) {
        reset_log::progress(Phase::Idle, 0);
        let _ = self.wait_for_erase().await;
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = 0;
        self.staged_ready = false;
        // Release `OTA_SLOT` only after draining any in-flight erase above.
        self.active_lease = None;
    }
}
