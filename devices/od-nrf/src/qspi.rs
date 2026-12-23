//! Low-power wrapper over `embassy_nrf::qspi::Qspi` that keeps the nRF52840
//! QSPI peripheral deactivated (with Anomaly 122 applied) and the external NOR
//! flash in Deep Power-Down (`0xB9`) whenever no flash operation is in flight.
//!
//! `embassy-nrf`'s `Qspi::new()` activates the peripheral (`TASKS_ACTIVATE`)
//! and clears `IFCONFIG1.DPMEN`, only entering DPM and calling
//! `TASKS_DEACTIVATE` inside `Drop`. Storing a `Qspi<'static>` in a `StaticCell`
//! therefore leaves ~400-600 uA of QSPI + flash idle current running
//! continuously. [`DormantQspi`] wakes QSPI on demand under an RAII guard so
//! normal returns and cancelled async futures both restore `<1 uA` dormancy.

use embassy_nrf::pac;
use embassy_nrf::qspi::{Error, Qspi};
use embedded_storage::nor_flash::ErrorType;
use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};

/// JEDEC Release from Deep Power-Down opcode (`P25Q16H` / `MX25R`).
const JEDEC_CMD_RELEASE_DPD: u8 = 0xAB;
/// Bounded poll limit while waiting for `QSPI.STATUS.DPM` to assert.
const DPM_POLL_LIMIT: u32 = 100_000;
/// nRF52840 Anomaly 122 documented power-down workaround register address.
const NRF52840_QSPI_ERRATA_122_ADDR: usize = 0x4002_9054;

/// Wrapper around `Qspi<'d>` that keeps QSPI deactivated and the external flash
/// in Deep Power-Down between operations.
pub struct DormantQspi<'d> {
    inner: Qspi<'d>,
    dormant: bool,
}

struct WakeGuard<'a, 'd>(&'a mut DormantQspi<'d>);

impl Drop for WakeGuard<'_, '_> {
    fn drop(&mut self) {
        self.0.enter_dormant();
    }
}

impl<'d> DormantQspi<'d> {
    /// Wrap an initialized `Qspi` and immediately place both the external flash
    /// and the nRF52840 QSPI peripheral into `<1 uA` dormant state.
    pub fn new(inner: Qspi<'d>) -> Self {
        let mut me = Self {
            inner,
            dormant: false,
        };
        me.enter_dormant();
        me
    }

    /// Put the external flash into hardware DPM (`0xB9`), deactivate the QSPI
    /// peripheral, apply nRF52840 Anomaly 122, and disable `QSPI.ENABLE`.
    pub fn enter_dormant(&mut self) {
        if self.dormant {
            return;
        }
        let r = pac::QSPI;
        if r.ifconfig0().read().dpmenable() {
            r.ifconfig1().modify(|w| w.set_dpmen(true));
            let mut spins = 0u32;
            while !r.status().read().dpm() && spins < DPM_POLL_LIMIT {
                spins += 1;
            }
            // Extra settle margin matching `embassy-nrf` `Drop for Qspi`.
            cortex_m::asm::delay(4096);
        }
        r.tasks_deactivate().write_value(1);
        // SAFETY: Documented nRF52840 Errata 122 power-down register write
        // immediately after `TASKS_DEACTIVATE`.
        unsafe { core::ptr::write_volatile(NRF52840_QSPI_ERRATA_122_ADDR as *mut u32, 1) };
        r.enable().write(|w| w.set_enable(false));
        self.dormant = true;
    }

    /// Re-enable and activate QSPI and release the external flash from DPM.
    fn wake(&mut self) {
        if !self.dormant {
            return;
        }
        let r = pac::QSPI;
        // Clear READY interrupt during synchronous activation wait; async
        // `embassy-nrf` ops re-enable it before starting EasyDMA transfers.
        r.intenclr().write(|w| w.set_ready(true));
        r.ifconfig1().modify(|w| w.set_dpmen(false));
        r.enable().write(|w| w.set_enable(true));
        r.events_ready().write_value(0);
        r.tasks_activate().write_value(1);
        while r.events_ready().read() == 0 {}
        r.events_ready().write_value(0);
        // `ENABLE = 0` resets QSPI's internal DPM state machine, so explicitly
        // issue `0xAB` (Release from Deep Power-Down) + >30 us `tRES1` delay.
        let _ = self
            .inner
            .blocking_custom_instruction(JEDEC_CMD_RELEASE_DPD, &[], &mut []);
        cortex_m::asm::delay(3200);
        self.dormant = false;
    }

    fn wake_guard(&mut self) -> WakeGuard<'_, 'd> {
        self.wake();
        WakeGuard(self)
    }

    /// Read from external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn read(&mut self, address: u32, data: &mut [u8]) -> Result<(), Error> {
        let guard = self.wake_guard();
        guard.0.inner.read(address, data).await
    }

    /// Write to external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn write(&mut self, address: u32, data: &[u8]) -> Result<(), Error> {
        let guard = self.wake_guard();
        guard.0.inner.write(address, data).await
    }

    /// Erase a 4 KiB sector in external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn erase(&mut self, address: u32) -> Result<(), Error> {
        let guard = self.wake_guard();
        guard.0.inner.erase(address).await
    }
}

impl Drop for DormantQspi<'_> {
    fn drop(&mut self) {
        // `embassy-nrf`'s `Qspi::drop` polls `STATUS.DPM` while `ENABLE == 1`;
        // wake before delegating if a caller ever drops `DormantQspi`.
        if self.dormant {
            self.wake();
        }
    }
}

impl ErrorType for DormantQspi<'_> {
    type Error = Error;
}

impl ReadNorFlash for DormantQspi<'_> {
    const READ_SIZE: usize = <Qspi<'_> as ReadNorFlash>::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let guard = self.wake_guard();
        ReadNorFlash::read(&mut guard.0.inner, offset, bytes).await
    }

    fn capacity(&self) -> usize {
        ReadNorFlash::capacity(&self.inner)
    }
}

impl NorFlash for DormantQspi<'_> {
    const WRITE_SIZE: usize = <Qspi<'_> as NorFlash>::WRITE_SIZE;
    const ERASE_SIZE: usize = <Qspi<'_> as NorFlash>::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        let guard = self.wake_guard();
        NorFlash::erase(&mut guard.0.inner, from, to).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let guard = self.wake_guard();
        NorFlash::write(&mut guard.0.inner, offset, bytes).await
    }
}
