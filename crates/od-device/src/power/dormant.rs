//! RAII peripheral dormancy wrapper (`DormantPeripheral`/`ActivePeripheral`) and
//! cross-chip idle-power audit report (`IdleLeakFlags`/`IdleAuditReport`) (`OD-192`, `OD-194`).

pub use miser::dormant::RailPowerGuard;

/// Hardware-specific sleep/wake hooks for [`DormantPeripheral`].
///
/// Implement this zero-sized marker trait for any HAL peripheral whose `Drop`
/// performs low-power teardown (`Qspi`, `Spim`, `Saadc`, `Twim`, `Tsens`, etc.)
/// so long-lived / `'static` instances stay in `<1 uA` dormancy whenever no
/// operation is actively holding an [`ActivePeripheral`] guard.
pub trait PeripheralDormancy<P> {
    /// Set to `true` when `P`'s own `Drop` requires the peripheral to be awake
    /// (for example, `embassy_nrf::qspi::Qspi::drop` polls `STATUS.DPM` while
    /// `ENABLE == 1`).
    const WAKE_ON_DROP: bool = false;

    /// Place `inner` into its low-power dormant state (disable peripheral,
    /// disconnect `PSEL`/muxes, enter external flash DPM, apply silicon errata).
    fn enter_dormant(inner: &mut P);

    /// Wake `inner` from dormancy before an active operation begins.
    fn wake(inner: &mut P);
}

/// Allocation-free RAII wrapper that keeps a long-lived hardware peripheral
/// dormant whenever no [`ActivePeripheral`] guard is held.
///
/// [`DormantPeripheral::new`] immediately calls [`PeripheralDormancy::enter_dormant`]
/// so a peripheral cannot be forgotten awake at boot. Callers can only access
/// `&mut P` through [`DormantPeripheral::acquire`], whose returned
/// [`ActivePeripheral`] guard unconditionally restores dormancy on `Drop`
/// (including on early `?` returns and cancelled async futures).
///
/// ```compile_fail
/// use od_device::power::{ActivePeripheral, PeripheralDormancy};
///
/// struct Dummy;
/// struct Hooks;
/// impl PeripheralDormancy<Dummy> for Hooks {
///     fn enter_dormant(_: &mut Dummy) {}
///     fn wake(_: &mut Dummy) {}
/// }
///
/// fn forge<'a>(guard: ActivePeripheral<'a, Dummy, Hooks>) {
///     let _dup = guard.clone();
/// }
/// ```
///
/// ```
/// use od_device::power::{DormantPeripheral, PeripheralDormancy};
///
/// struct Dummy { awake: bool }
/// struct Hooks;
/// impl PeripheralDormancy<Dummy> for Hooks {
///     fn enter_dormant(d: &mut Dummy) { d.awake = false; }
///     fn wake(d: &mut Dummy) { d.awake = true; }
/// }
///
/// let mut p = DormantPeripheral::<Dummy, Hooks>::new(Dummy { awake: true });
/// assert!(p.is_dormant());
/// {
///     let mut active = p.acquire();
///     assert!(active.awake);
/// }
/// assert!(p.is_dormant());
/// assert!(!p.inner_ref().awake);
/// ```
pub struct DormantPeripheral<P, H: PeripheralDormancy<P>> {
    inner: P,
    dormant: bool,
    _hooks: core::marker::PhantomData<H>,
}

/// RAII wake guard returned by [`DormantPeripheral::acquire`].
///
/// Non-`Clone`, non-`Copy`, and `#[must_use]`: dropping this guard immediately
/// calls [`PeripheralDormancy::enter_dormant`].
#[must_use = "dropping ActivePeripheral immediately returns the peripheral to dormant state"]
pub struct ActivePeripheral<'a, P, H: PeripheralDormancy<P>> {
    owner: &'a mut DormantPeripheral<P, H>,
}

impl<P, H: PeripheralDormancy<P>> DormantPeripheral<P, H> {
    /// Wrap `inner` and immediately place it into its dormant state.
    pub fn new(mut inner: P) -> Self {
        H::enter_dormant(&mut inner);
        Self {
            inner,
            dormant: true,
            _hooks: core::marker::PhantomData,
        }
    }

    /// Returns `true` while the peripheral is in its dormant state.
    pub const fn is_dormant(&self) -> bool {
        self.dormant
    }

    /// Read-only access to the wrapped peripheral for metadata queries
    /// (such as flash `capacity()`) that do not touch powered hardware.
    pub const fn inner_ref(&self) -> &P {
        &self.inner
    }

    /// Wake the peripheral and return an RAII guard that restores dormancy on `Drop`.
    pub fn acquire(&mut self) -> ActivePeripheral<'_, P, H> {
        if self.dormant {
            H::wake(&mut self.inner);
            self.dormant = false;
        }
        ActivePeripheral { owner: self }
    }
}

impl<P, H: PeripheralDormancy<P>> Drop for DormantPeripheral<P, H> {
    fn drop(&mut self) {
        if H::WAKE_ON_DROP && self.dormant {
            H::wake(&mut self.inner);
            self.dormant = false;
        }
    }
}

impl<P, H: PeripheralDormancy<P>> core::ops::Deref for ActivePeripheral<'_, P, H> {
    type Target = P;

    fn deref(&self) -> &Self::Target {
        &self.owner.inner
    }
}

impl<P, H: PeripheralDormancy<P>> core::ops::DerefMut for ActivePeripheral<'_, P, H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.owner.inner
    }
}

impl<P, H: PeripheralDormancy<P>> Drop for ActivePeripheral<'_, P, H> {
    fn drop(&mut self) {
        if !self.owner.dormant {
            H::enter_dormant(&mut self.owner.inner);
            self.owner.dormant = true;
        }
    }
}

/// Cross-chip idle-power peripheral leak bitmask (`OD-192`).
///
/// Each bit flags a peripheral class left powered, clocked, or configured in a
/// high-current mode after startup `power_off_idle()` or during idle diagnostics.
/// Probing is one-shot (register read only, 0 µA ongoing cost).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleLeakFlags(u16);

impl IdleLeakFlags {
    /// External QSPI / SPI NOR flash controller left enabled or out of Deep Power-Down.
    pub const EXT_FLASH: Self = Self(1 << 0);
    /// E-paper SPI controller left enabled or pin-muxed while panel is idle.
    pub const EPD_SPI: Self = Self(1 << 1);
    /// SAR / incremental ADC left enabled while idle.
    pub const ADC: Self = Self(1 << 2);
    /// Internal temperature sensor left powered on continuously.
    pub const TEMP_SENSOR: Self = Self(1 << 3);
    /// High-frequency crystal / PLL clock left active off USB.
    pub const HF_CLOCK: Self = Self(1 << 4);
    /// High-accuracy clocked GPIO event channel (e.g. nRF `GPIOTE.Event`) left armed.
    pub const GPIO_HIGH_ACC: Self = Self(1 << 5);
    /// Auxiliary serial/I2C bus (`UARTE`/`TWIM`/`I2C`) left enabled while idle.
    pub const AUX_BUS: Self = Self(1 << 6);
    /// USB controller left enabled while VBUS is absent.
    pub const USB_OFF_VBUS: Self = Self(1 << 7);
    /// On-chip DC/DC buck regulator disabled (falling back to LDO).
    pub const DCDC_OFF: Self = Self(1 << 8);

    /// Empty (clean) leak mask.
    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Constructs flags from a raw `u16` bitmask.
    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Returns the raw `u16` bitmask.
    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` when zero leaks are flagged.
    #[inline]
    pub const fn is_clean(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Sets all bits in `other`.
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Conditionally sets `flag` when `active` is `true`.
    #[inline]
    pub fn set(&mut self, flag: Self, active: bool) {
        if active {
            self.0 |= flag.0;
        }
    }
}

impl core::ops::BitOr for IdleLeakFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for IdleLeakFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl core::fmt::Display for IdleLeakFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_clean() {
            return f.write_str("clean");
        }
        const NAMES: [(IdleLeakFlags, &str); 9] = [
            (IdleLeakFlags::EXT_FLASH, "EXT_FLASH"),
            (IdleLeakFlags::EPD_SPI, "EPD_SPI"),
            (IdleLeakFlags::ADC, "ADC"),
            (IdleLeakFlags::TEMP_SENSOR, "TEMP_SENSOR"),
            (IdleLeakFlags::HF_CLOCK, "HF_CLOCK"),
            (IdleLeakFlags::GPIO_HIGH_ACC, "GPIO_HIGH_ACC"),
            (IdleLeakFlags::AUX_BUS, "AUX_BUS"),
            (IdleLeakFlags::USB_OFF_VBUS, "USB_OFF_VBUS"),
            (IdleLeakFlags::DCDC_OFF, "DCDC_OFF"),
        ];
        let mut first = true;
        for (flag, name) in NAMES {
            if self.contains(flag) {
                if !first {
                    f.write_str(",")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// Portable one-shot idle-power peripheral audit snapshot (`OD-192`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleAuditReport {
    /// Standardized cross-chip leak bits.
    pub leaks: IdleLeakFlags,
    /// Platform-specific raw register detail mask (e.g., per-instance SPIM/GPIOTE bits).
    pub raw_detail: u32,
}

impl IdleAuditReport {
    /// Returns `true` when zero idle power leaks were detected.
    #[inline]
    pub const fn is_clean(&self) -> bool {
        self.leaks.is_clean()
    }
}

impl core::fmt::Display for IdleAuditReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_clean() {
            write!(f, "idle_audit: clean (raw={:#x})", self.raw_detail)
        } else {
            write!(
                f,
                "idle_audit: LEAKS=[{}] (bits={:#06x} raw={:#x})",
                self.leaks,
                self.leaks.bits(),
                self.raw_detail
            )
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use core::cell::Cell;

    #[kani::proof]
    fn proof_dormant_peripheral_raii_sleep_mux_and_wake_on_drop() {
        struct SymbolicHw<'a> {
            awake: bool,
            mux_connected: bool,
            dropped_state: &'a Cell<Option<(bool, bool)>>,
        }

        impl Drop for SymbolicHw<'_> {
            fn drop(&mut self) {
                self.dropped_state
                    .set(Some((self.awake, self.mux_connected)));
            }
        }

        struct StayDormantOnDrop;
        impl PeripheralDormancy<SymbolicHw<'_>> for StayDormantOnDrop {
            const WAKE_ON_DROP: bool = false;

            fn enter_dormant(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = false;
                hw.awake = false;
            }

            fn wake(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = true;
                hw.awake = true;
            }
        }

        struct WakeBeforeDrop;
        impl PeripheralDormancy<SymbolicHw<'_>> for WakeBeforeDrop {
            const WAKE_ON_DROP: bool = true;

            fn enter_dormant(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = false;
                hw.awake = false;
            }

            fn wake(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = true;
                hw.awake = true;
            }
        }

        let init_awake: bool = kani::any();
        let init_mux: bool = kani::any();
        let acquire_first: bool = kani::any();
        let acquire_second: bool = kani::any();
        let wake_on_drop: bool = kani::any();

        let dropped_state: Cell<Option<(bool, bool)>> = Cell::new(None);
        let init_hw = SymbolicHw {
            awake: init_awake,
            mux_connected: init_mux,
            dropped_state: &dropped_state,
        };

        if !wake_on_drop {
            let mut p = DormantPeripheral::<SymbolicHw<'_>, StayDormantOnDrop>::new(init_hw);
            // Base case: always dormant and mux-isolated immediately after construction.
            assert!(p.is_dormant());
            assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);

            if acquire_first {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            if acquire_second {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            drop(p);
            assert!(dropped_state.get() == Some((false, false)));
        } else {
            let mut p = DormantPeripheral::<SymbolicHw<'_>, WakeBeforeDrop>::new(init_hw);
            assert!(p.is_dormant());
            assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);

            if acquire_first {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            if acquire_second {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            drop(p);
            // Inner HAL Drop (e.g. Qspi::drop polling STATUS.DPM) sees an awake peripheral.
            assert!(dropped_state.get() == Some((true, true)));
        }

        kani::cover!(init_awake && init_mux);
        kani::cover!(!wake_on_drop && !acquire_first && !acquire_second);
        kani::cover!(!wake_on_drop && acquire_first && acquire_second);
        kani::cover!(wake_on_drop && acquire_first);
    }
}
