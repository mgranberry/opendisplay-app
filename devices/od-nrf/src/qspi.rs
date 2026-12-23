//! Low-power wrapper over `embassy_nrf::qspi::Qspi` backed by
//! [`od_device::power::DormantPeripheral`].
//!
//! `embassy-nrf`'s `Qspi::new()` activates the peripheral (`TASKS_ACTIVATE`)
//! and clears `IFCONFIG1.DPMEN`, only entering DPM and calling
//! `TASKS_DEACTIVATE` inside `Drop`. [`DormantQspi`] delegates lifecycle
//! enforcement to `od_device::power::DormantPeripheral` so QSPI stays
//! deactivated (with nRF52840 Anomaly 122 applied) and the external NOR flash
//! stays in Deep Power-Down (`0xB9`) whenever no operation is in flight.

use embassy_nrf::pac;
use embassy_nrf::qspi::{Error, Qspi};
use embedded_storage::nor_flash::ErrorType;
use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};
use od_device::power::{DormantPeripheral, PeripheralDormancy};

/// JEDEC Release from Deep Power-Down opcode (`P25Q16H` / `MX25R`).
const JEDEC_CMD_RELEASE_DPD: u8 = 0xAB;
/// Bounded poll limit while waiting for `QSPI.STATUS.DPM` to assert.
const DPM_POLL_LIMIT: u32 = 100_000;
/// nRF52840 Anomaly 122 documented power-down workaround register address.
const NRF52840_QSPI_ERRATA_122_ADDR: usize = 0x4002_9054;

/// nRF52840 QSPI dormancy hooks for [`DormantPeripheral`].
pub struct QspiDormancy;

impl<'d> PeripheralDormancy<Qspi<'d>> for QspiDormancy {
    // `embassy-nrf`'s `Qspi::drop` polls `STATUS.DPM` while `ENABLE == 1`.
    const WAKE_ON_DROP: bool = true;

    fn enter_dormant(_inner: &mut Qspi<'d>) {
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
    }

    fn wake(inner: &mut Qspi<'d>) {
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
        let _ = inner.blocking_custom_instruction(JEDEC_CMD_RELEASE_DPD, &[], &mut []);
        cortex_m::asm::delay(3200);
    }
}

/// Wrapper around `Qspi<'d>` that keeps QSPI deactivated and the external flash
/// in Deep Power-Down between operations.
pub struct DormantQspi<'d>(DormantPeripheral<Qspi<'d>, QspiDormancy>);

impl<'d> DormantQspi<'d> {
    /// Wrap an initialized `Qspi` and immediately place both the external flash
    /// and the nRF52840 QSPI peripheral into `<1 uA` dormant state.
    pub fn new(inner: Qspi<'d>) -> Self {
        Self(DormantPeripheral::new(inner))
    }

    /// Read from external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn read(&mut self, address: u32, data: &mut [u8]) -> Result<(), Error> {
        let mut qspi = self.0.acquire();
        qspi.read(address, data).await
    }

    /// Write to external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn write(&mut self, address: u32, data: &[u8]) -> Result<(), Error> {
        let mut qspi = self.0.acquire();
        qspi.write(address, data).await
    }

    /// Erase a 4 KiB sector in external QSPI NOR flash, waking QSPI only for this operation.
    pub async fn erase(&mut self, address: u32) -> Result<(), Error> {
        let mut qspi = self.0.acquire();
        qspi.erase(address).await
    }
}

impl ErrorType for DormantQspi<'_> {
    type Error = Error;
}

impl ReadNorFlash for DormantQspi<'_> {
    const READ_SIZE: usize = <Qspi<'_> as ReadNorFlash>::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let mut qspi = self.0.acquire();
        ReadNorFlash::read(&mut *qspi, offset, bytes).await
    }

    fn capacity(&self) -> usize {
        ReadNorFlash::capacity(self.0.inner_ref())
    }
}

impl NorFlash for DormantQspi<'_> {
    const WRITE_SIZE: usize = <Qspi<'_> as NorFlash>::WRITE_SIZE;
    const ERASE_SIZE: usize = <Qspi<'_> as NorFlash>::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        let mut qspi = self.0.acquire();
        NorFlash::erase(&mut *qspi, from, to).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let mut qspi = self.0.acquire();
        NorFlash::write(&mut *qspi, offset, bytes).await
    }
}
