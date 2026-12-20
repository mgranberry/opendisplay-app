//! Best-effort same-image warm-reset evidence. The linker excludes .uninit
//! from startup zeroing. Never dereference retained addresses or use this
//! record for control flow. A power loss or bootloader can destroy it.
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

const MAGIC: u32 = 0x4f445201;
const IDLE: u32 = u32::MAX;

#[repr(C)]
struct Record {
    magic: AtomicU32,
    progress: AtomicU32,
    erase: AtomicU32,
    panicked: AtomicU32,
    fault_pc: AtomicU32,
}

#[link_section = ".uninit.od_reset"]
static LAST: Record = Record {
    magic: AtomicU32::new(0),
    progress: AtomicU32::new(0),
    erase: AtomicU32::new(0),
    panicked: AtomicU32::new(0),
    fault_pc: AtomicU32::new(0),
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
    LAST.progress.store(((phase as u32) << 24) | offset, SeqCst);
}

pub fn erase(offset: Option<u32>) {
    LAST.erase.store(offset.unwrap_or(IDLE), SeqCst);
}

// Reading PanicInfo::location retains all source paths and exceeds the slot.
pub fn panic() {
    LAST.panicked.store(1, SeqCst);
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
    } else {
        crate::usb_println!("resetreas={:#x} no retained record", reason.0);
    }
}
