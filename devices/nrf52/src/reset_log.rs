//! Best-effort same-image warm-reset evidence. The linker excludes .uninit
//! from startup zeroing. Never dereference retained addresses or use this
//! record for control flow. A power loss or bootloader can destroy it.
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

const MAGIC: u32 = 0x4f445202;
const IDLE: u32 = u32::MAX;
const APP_FLASH_START: u32 = 0x0000_3000;
#[cfg(not(od_board_qspi_dfu))]
const APP_FLASH_END: u32 = 0x0007_2000;
#[cfg(od_board_qspi_dfu)]
const APP_FLASH_END: u32 = 0x000E_2000;
const RAM_START: u32 = 0x2000_0000;
const RAM_END: u32 = 0x2004_0000;
const STACK_SCAN_WORDS: usize = 80;
const BT_SLOTS: usize = 6;

#[repr(C)]
struct Record {
    magic: AtomicU32,
    progress: AtomicU32,
    erase: AtomicU32,
    panicked: AtomicU32,
    fault_pc: AtomicU32,
    panic_ipsr: AtomicU32,
    panic_nvmc: AtomicU32,
    panic_lr: AtomicU32,
    panic_bt: [AtomicU32; BT_SLOTS],
}

#[link_section = ".uninit.od_reset"]
static LAST: Record = Record {
    magic: AtomicU32::new(0),
    progress: AtomicU32::new(0),
    erase: AtomicU32::new(0),
    panicked: AtomicU32::new(0),
    fault_pc: AtomicU32::new(0),
    panic_ipsr: AtomicU32::new(0),
    panic_nvmc: AtomicU32::new(0),
    panic_lr: AtomicU32::new(0),
    panic_bt: [
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0),
    ],
};

#[repr(u8)]
#[derive(Debug)]
pub enum Phase {
    Idle,
    Receiving,
    WaitingForErase,
    Writing,
    Verifying,
    MarkingUpdated,
    UpdateReady,
}

pub fn progress(phase: Phase, offset: u32) {
    LAST.progress
        .store(((phase as u32) << 24) | (offset & 0x00FF_FFFF), SeqCst);
}

pub fn erase(offset: Option<u32>) {
    LAST.erase.store(offset.unwrap_or(IDLE), SeqCst);
}

// Reading PanicInfo::location retains all source paths and exceeds the slot.
// Capture IPSR, NVMC.CONFIG, LR, and the first few Thumb flash return addresses
// from the current stack instead so `addr2line` resolves the exact call site.
pub fn panic(lr: u32, sp: u32, ipsr: u32, nvmc_cfg: u32) {
    LAST.panicked.store(1, SeqCst);
    LAST.panic_ipsr.store(ipsr, SeqCst);
    LAST.panic_nvmc.store(nvmc_cfg, SeqCst);
    LAST.panic_lr.store(lr, SeqCst);

    let mut found = 0usize;
    let mut prev = lr;
    let start = sp & !3;
    if (RAM_START..RAM_END).contains(&start) {
        let max_words = ((RAM_END - start) / 4).min(STACK_SCAN_WORDS as u32) as usize;
        for i in 0..max_words {
            let addr = start + (i as u32) * 4;
            // SAFETY: `addr` is 4-byte aligned and bounded within nRF52840 RAM
            // (`0x2000_0000..0x2004_0000`), and interrupts are already disabled in `panic`.
            let word = unsafe { core::ptr::read_volatile(addr as *const u32) };
            if (word & 1) == 1 && (APP_FLASH_START..APP_FLASH_END).contains(&word) && word != prev {
                LAST.panic_bt[found].store(word, SeqCst);
                prev = word;
                found += 1;
                if found == BT_SLOTS {
                    break;
                }
            }
        }
    }
    for slot in &LAST.panic_bt[found..] {
        slot.store(0, SeqCst);
    }
}

pub fn hard_fault(pc: u32) {
    LAST.fault_pc.store(pc, SeqCst);
}

pub fn report_and_arm() {
    let reg = embassy_nrf::pac::POWER.resetreas();
    let reason = reg.read();
    reg.write_value(reason); // Clear latched reasons (write one to clear).
    let valid = LAST.magic.swap(0, SeqCst) == MAGIC;
    let progress = LAST.progress.swap(0, SeqCst);
    let erase = LAST.erase.swap(IDLE, SeqCst);
    let panicked = LAST.panicked.swap(0, SeqCst);
    let pc = LAST.fault_pc.swap(0, SeqCst);
    let ipsr = LAST.panic_ipsr.swap(0, SeqCst);
    let nvmc = LAST.panic_nvmc.swap(0, SeqCst);
    let lr = LAST.panic_lr.swap(0, SeqCst);
    let mut bt = [0u32; BT_SLOTS];
    for (dst, src) in bt.iter_mut().zip(LAST.panic_bt.iter()) {
        *dst = src.swap(0, SeqCst);
    }
    LAST.magic.store(MAGIC, SeqCst);
    if valid {
        crate::usb_println!(
            "resetreas={:#x} ota_phase={} offset={} erase={:#x} panicked={} fault_pc={:#x}",
            reason.0,
            progress >> 24,
            progress & 0xff_ffff,
            erase,
            panicked,
            pc
        );
        if panicked != 0 {
            crate::usb_println!(
                "panic_site ipsr={:#x} nvmc={:#x} lr={:#x} bt={:#x},{:#x},{:#x},{:#x},{:#x},{:#x}",
                ipsr,
                nvmc,
                lr,
                bt[0],
                bt[1],
                bt[2],
                bt[3],
                bt[4],
                bt[5]
            );
        }
    } else {
        crate::usb_println!("resetreas={:#x} no retained record", reason.0);
    }
}
