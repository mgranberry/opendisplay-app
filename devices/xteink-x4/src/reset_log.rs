//! Best-effort retained crash, reset-reason, and OTA-progress evidence in
//! ESP32-C3 `RTC_FAST` persistent RAM (`OD-191`).
//!
//! Survives software resets, watchdog resets, and deep sleep. Never dereference
//! retained addresses or use this record for control flow; full battery removal
//! clears `RTC_FAST`.

const MAGIC: u32 = 0x4F44_5834; // "ODX4"
const IDLE: u32 = u32::MAX;
pub const BT_SLOTS: usize = 6;

const IDX_MAGIC: usize = 0;
const IDX_PROGRESS: usize = 1;
const IDX_ERASE: usize = 2;
const IDX_PANICKED: usize = 3;
const IDX_BT_BASE: usize = 4;
const RECORD_WORDS: usize = IDX_BT_BASE + BT_SLOTS;

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut LAST: [u32; RECORD_WORDS] = [0; RECORD_WORDS];

#[repr(u8)]
#[derive(Clone, Copy, Debug)]
pub enum Phase {
    Idle = 0,
    Receiving = 1,
    Writing = 3,
    MarkingUpdated = 5,
    UpdateReady = 6,
}

#[inline]
fn read_slot(idx: usize) -> u32 {
    // SAFETY: `idx < RECORD_WORDS`; single-core RISC-V volatile word read
    // without creating a shared or mutable Rust reference to `static mut LAST`.
    unsafe { core::ptr::addr_of!(LAST).cast::<u32>().add(idx).read_volatile() }
}

#[inline]
fn write_slot(idx: usize, val: u32) {
    // SAFETY: `idx < RECORD_WORDS`; single-core RISC-V volatile word write
    // without creating a mutable Rust reference to `static mut LAST`.
    unsafe {
        core::ptr::addr_of_mut!(LAST)
            .cast::<u32>()
            .add(idx)
            .write_volatile(val);
    }
}

pub fn progress(phase: Phase, offset: u32) {
    write_slot(IDX_PROGRESS, ((phase as u32) << 24) | (offset & 0x00FF_FFFF));
}

pub fn erase(offset: Option<u32>) {
    write_slot(IDX_ERASE, offset.unwrap_or(IDLE));
}

pub fn panic(bt_pcs: &[usize]) {
    write_slot(IDX_PANICKED, 1);
    let mut i = 0usize;
    while i < BT_SLOTS {
        let pc = bt_pcs.get(i).copied().unwrap_or(0) as u32;
        write_slot(IDX_BT_BASE + i, pc);
        i += 1;
    }
}

pub fn report_and_arm() {
    let reason = esp_hal::system::reset_reason();
    let valid = read_slot(IDX_MAGIC) == MAGIC;
    let progress = read_slot(IDX_PROGRESS);
    let erase = read_slot(IDX_ERASE);
    let panicked = read_slot(IDX_PANICKED);
    let mut bt = [0u32; BT_SLOTS];
    let mut i = 0usize;
    while i < BT_SLOTS {
        bt[i] = read_slot(IDX_BT_BASE + i);
        write_slot(IDX_BT_BASE + i, 0);
        i += 1;
    }
    write_slot(IDX_PROGRESS, 0);
    write_slot(IDX_ERASE, IDLE);
    write_slot(IDX_PANICKED, 0);
    write_slot(IDX_MAGIC, MAGIC);

    if valid {
        esp_println::println!(
            "reset_reason={:?} ota_phase={} offset={} erase={:#x} panicked={}",
            reason,
            progress >> 24,
            progress & 0x00FF_FFFF,
            erase,
            panicked
        );
        if panicked != 0 {
            esp_println::println!(
                "panic_bt={:#x},{:#x},{:#x},{:#x},{:#x},{:#x}",
                bt[0],
                bt[1],
                bt[2],
                bt[3],
                bt[4],
                bt[5]
            );
        }
    } else {
        esp_println::println!("reset_reason={:?} no retained record", reason);
    }
}
