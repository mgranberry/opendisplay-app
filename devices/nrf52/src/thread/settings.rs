//! OpenThread persistent settings (`NetworkInfo`, `ParentInfo`, `SrpEcdsaKey`,
//! `KeySlaacIidSecretKey`) RAM backing buffers and background persistence loop.

use core::future::poll_fn;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::Timer;
use od_device_net::thread_config::OtSettingsSaveResult;
use openthread::{RamSettings, RamSettingsChange, SettingsKey, SharedRamSettings};
use static_cell::StaticCell;

pub(super) const RAM_SETTINGS_LEN: usize = 512;
const SETTINGS_RETRY_SECS: u64 = 5;

pub(super) fn should_persist_ot_key(key: u16) -> bool {
    key == SettingsKey::NetworkInfo as u16
        || key == SettingsKey::ParentInfo as u16
        || key == SettingsKey::SrpEcdsaKey as u16
        || key == SettingsKey::KeySlaacIidSecretKey as u16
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

/// Allocates OpenThread settings buffers in static RAM (off async stacks) and
/// reloads any previously persisted SRP/SLAAC keys before OpenThread starts.
pub(super) async fn init_ram_settings() -> (
    RamSettings<'static, fn(RamSettingsChange) -> bool>,
    &'static mut [u8; RAM_SETTINGS_LEN],
    &'static mut [u8; RAM_SETTINGS_LEN],
    usize,
) {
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

    fn on_change(change: RamSettingsChange) -> bool {
        let key = match change {
            RamSettingsChange::Added { key, .. } | RamSettingsChange::Removed { key, .. } => key,
            RamSettingsChange::Clear => return true,
        };
        should_persist_ot_key(key)
    }

    let mut ram_settings =
        RamSettings::new_with_signal_change(&mut sbufs.settings_buf, on_change as fn(_) -> bool);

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
    (
        ram_settings,
        &mut sbufs.scratch,
        &mut sbufs.last_saved,
        initial_saved_len,
    )
}

/// Persists changes to tracked OpenThread settings keys into board storage,
/// retrying transient storage errors every 5 s.
pub(super) async fn run_settings_persist<T: FnMut(RamSettingsChange) -> bool>(
    shared_settings: &SharedRamSettings<'_, NoopRawMutex, T>,
    snap: &mut [u8; RAM_SETTINGS_LEN],
    last_saved: &mut [u8; RAM_SETTINGS_LEN],
    initial_saved_len: usize,
) -> ! {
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
}
