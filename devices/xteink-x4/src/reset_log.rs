//! Best-effort retained crash, reset-reason, and OTA-progress evidence on
//! ESP32-C3 (`OD-191`).
//!
//! Storage tiers:
//! 1. **`RTC_FAST` (`LAST: [u32; 10]`)**: retains full 6-PC backtrace, OTA phase/offset,
//!    and erase offset across software resets (`panic! -> software_reset()`), WDT resets,
//!    automatic light sleep, and timed `DeepSleep` (`enter_timed_deep_sleep` keeps
//!    `RTC_FAST` powered; `power_off_latch` powers it down for lowest shelf current).
//! 2. **Always-on `LPWR.STORE6` / `LPWR.STORE7`**: flip-flops in the `RTC_CNTL` domain
//!    (unused by ESP-IDF and `esp-hal`, `0.0 uA` extra deep-sleep current) that retain
//!    an unread battery panic's top PC and OTA phase/offset across unlimited timed
//!    `DeepSleep` cycles until replayed over USB (`flush_latched_panic_to_usb`).
//!
//! Never dereference retained addresses or use these records for control flow;
//! full battery removal clears both `RTC_FAST` and `LPWR.STORE6/7`.

use esp_hal::peripherals::LPWR;

const MAGIC: u32 = 0x4F44_5834; // "ODX4"
const IDLE: u32 = u32::MAX;
const STORE6_PANIC_TAG: u32 = 0xA500_0000;
const STORE6_TAG_MASK: u32 = 0xFF00_0000;
pub const BT_SLOTS: usize = 6;

const IDX_MAGIC: usize = 0;
const IDX_PROGRESS: usize = 1;
const IDX_ERASE: usize = 2;
const IDX_PANICKED: usize = 3;
const IDX_BT_BASE: usize = 4;
const RECORD_WORDS: usize = IDX_BT_BASE + BT_SLOTS;

const PEND_SRC: usize = 0; // 0 = none, 1 = rtc_fast (full bt), 2 = lpwr_store (survived deep sleep)
const PEND_PROGRESS: usize = 1;
const PEND_ERASE: usize = 2;
const PEND_BT_BASE: usize = 3;
const PEND_WORDS: usize = PEND_BT_BASE + BT_SLOTS;

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut LAST: [u32; RECORD_WORDS] = [0; RECORD_WORDS];

static mut PENDING: [u32; PEND_WORDS] = [0; PEND_WORDS];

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
    unsafe {
        core::ptr::addr_of!(LAST)
            .cast::<u32>()
            .add(idx)
            .read_volatile()
    }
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

#[inline]
fn read_pending(idx: usize) -> u32 {
    // SAFETY: `idx < PEND_WORDS`; single-core cooperative access without creating references.
    unsafe {
        core::ptr::addr_of!(PENDING)
            .cast::<u32>()
            .add(idx)
            .read_volatile()
    }
}

#[inline]
fn write_pending(idx: usize, val: u32) {
    // SAFETY: `idx < PEND_WORDS`; single-core cooperative access without creating references.
    unsafe {
        core::ptr::addr_of_mut!(PENDING)
            .cast::<u32>()
            .add(idx)
            .write_volatile(val);
    }
}

pub fn progress(phase: Phase, offset: u32) {
    write_slot(
        IDX_PROGRESS,
        ((phase as u32) << 24) | (offset & 0x00FF_FFFF),
    );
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

    // Also latch top PC + active OTA phase/offset into always-on `LPWR.STORE6/7`
    // so battery-only panics remain diagnosable even if the post-panic boot enters
    // timed `DeepSleep` (which powers down `RTC_FAST`) before USB is plugged in.
    let prog = if read_slot(IDX_MAGIC) == MAGIC {
        read_slot(IDX_PROGRESS)
    } else {
        0
    };
    let phase_nibble = (prog >> 24) & 0x0F;
    let offset_16b = ((prog & 0x00FF_FFFF) >> 4) & 0x000F_FFFF;
    let summary = STORE6_PANIC_TAG | (phase_nibble << 20) | offset_16b;
    let top_pc = bt_pcs.first().copied().unwrap_or(0) as u32;
    let lpwr = LPWR::regs();
    lpwr.store6().write(|w| unsafe { w.bits(summary) });
    lpwr.store7().write(|w| unsafe { w.bits(top_pc) });
}

pub fn report_and_arm() {
    let reason_code = esp_hal::system::reset_reason().map_or(0u8, |r| r as u8);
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

    let lpwr = LPWR::regs();
    let store6 = lpwr.store6().read().bits();
    let store7 = lpwr.store7().read().bits();
    let has_store_panic = (store6 & STORE6_TAG_MASK) == STORE6_PANIC_TAG;

    if valid && panicked != 0 {
        write_pending(PEND_SRC, 1);
        write_pending(PEND_PROGRESS, progress);
        write_pending(PEND_ERASE, erase);
        let mut j = 0usize;
        while j < BT_SLOTS {
            write_pending(PEND_BT_BASE + j, bt[j]);
            j += 1;
        }
    } else if has_store_panic {
        let phase = (store6 >> 20) & 0x0F;
        let offset = (store6 & 0x000F_FFFF) << 4;
        write_pending(PEND_SRC, 2);
        write_pending(PEND_PROGRESS, (phase << 24) | offset);
        write_pending(PEND_ERASE, IDLE);
        write_pending(PEND_BT_BASE, store7);
        let mut j = 1usize;
        while j < BT_SLOTS {
            write_pending(PEND_BT_BASE + j, 0);
            j += 1;
        }
    }

    if valid {
        esp_println::println!(
            "reset_reason={:#x} ota_phase={} offset={} erase={:#x} panicked={}",
            reason_code,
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
        esp_println::println!(
            "reset_reason={:#x} no_rtc_fast_record latched_panic={}",
            reason_code,
            u8::from(has_store_panic)
        );
    }
}

/// Replay and clear any unread battery-only panic record once USB VBUS has been
/// attached long enough for the host CDC/JTAG console to enumerate.
pub fn flush_latched_panic_to_usb() {
    let src = read_pending(PEND_SRC);
    if src == 0 {
        return;
    }
    let progress = read_pending(PEND_PROGRESS);
    let erase = read_pending(PEND_ERASE);
    let mut bt = [0u32; BT_SLOTS];
    let mut i = 0usize;
    while i < BT_SLOTS {
        bt[i] = read_pending(PEND_BT_BASE + i);
        write_pending(PEND_BT_BASE + i, 0);
        i += 1;
    }
    write_pending(PEND_SRC, 0);
    write_pending(PEND_PROGRESS, 0);
    write_pending(PEND_ERASE, IDLE);

    let lpwr = LPWR::regs();
    lpwr.store6().write(|w| unsafe { w.bits(0) });
    lpwr.store7().write(|w| unsafe { w.bits(0) });

    let src_label = if src == 1 { "rtc_fast" } else { "lpwr_store" };
    esp_println::println!(
        "retained_panic src={} ota_phase={} offset={} erase={:#x} bt={:#x},{:#x},{:#x},{:#x},{:#x},{:#x}",
        src_label,
        progress >> 24,
        progress & 0x00FF_FFFF,
        erase,
        bt[0],
        bt[1],
        bt[2],
        bt[3],
        bt[4],
        bt[5]
    );
}
