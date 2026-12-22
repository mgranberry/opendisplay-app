//! nRF52840 Unified Compressed BLE OTA sink backed by `od_nrf::ota` (`embassy-boot` +
//! `nrf_mpsl::Flash`, timeslot-safe NOR flash writes while BLE is connected).

use crate::reset_log::{self, Phase};
use od_device::ota::OtaConfirmOutcome;
use od_nrf::ota::{NrfOtaChannel, OtaProgressHooks, OtaProgressPhase};
use od_nrf::storage::SharedFlash;
use od_nrf::timeslot_flash::TimeslotFlash;

/// Active application slot size (444 KiB = `0x0000_3000..0x0007_2000`).
const ACTIVE_SLOT_SIZE: u32 = 444 * 1024;
const BUILD_IDENTITY: &[u8] = env!("OD_BUILD_IDENTITY").as_bytes();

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
    od_nrf::ota::NrfOtaSink<'a, TimeslotFlash<'static>, TimeslotFlash<'static>, ResetLogHooks>;

#[allow(dead_code)]
pub fn new_sink(flash: &SharedFlash) -> NrfOtaSink<'_> {
    new_sink_for_transport(flash, 1)
}

pub fn new_sink_for_transport(flash: &SharedFlash, transport_tag: u8) -> NrfOtaSink<'_> {
    od_nrf::ota::NrfOtaSink::new(
        &OTA_CHANNEL,
        Some(flash),
        flash,
        ACTIVE_SLOT_SIZE,
        BUILD_IDENTITY,
        transport_tag,
    )
}

#[cfg(feature = "thread")]
pub async fn load_ot_settings(_out: &mut [u8]) -> usize {
    0
}

#[cfg(feature = "thread")]
pub async fn save_ot_settings(_data: &[u8]) -> od_device_net::thread_config::OtSettingsSaveResult {
    od_device_net::thread_config::OtSettingsSaveResult::Unsupported
}

/// Erase one page while the BLE receiver fills its RAM staging buffer.
#[embassy_executor::task]
pub async fn erase_worker(flash: &'static SharedFlash) {
    od_nrf::ota::run_erase_worker::<TimeslotFlash<'static>, TimeslotFlash<'static>, ResetLogHooks>(
        &OTA_CHANNEL,
        flash,
        flash,
    )
    .await
}

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback),
/// retrying transient flash errors up to `OTA_CONFIRM_MAX_ATTEMPTS` times.
pub async fn mark_ota_booted(flash: &SharedFlash) -> OtaConfirmOutcome {
    od_nrf::ota::mark_ota_booted(flash, flash).await
}
