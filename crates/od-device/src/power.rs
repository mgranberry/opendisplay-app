//! Hardware-agnostic RAII sleep-lock shared by embedded targets (`nRF52`, `ESP32`).

use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::task::{Poll, Waker};

/// Minimum battery voltage (mV) allowed for risky flash writes or panel refreshes.
pub const LOW_BATTERY_GUARD_MV: u16 = 3300;

/// Returns `true` if flash writes / EPD refreshes are safe under current power conditions.
/// Always allows when USB-powered or when battery voltage has not been measured yet (`0`).
pub const fn is_battery_safe_for_write(battery_mv: u16, usb_powered: bool) -> bool {
    usb_powered || battery_mv == 0 || battery_mv >= LOW_BATTERY_GUARD_MV
}

/// Sleep depth inhibited by a [`SleepGuard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepLevel {
    /// Inhibits both light/modem sleep and deep sleep (e.g. active SPI DMA or flash writes).
    Light,
    /// Inhibits deep sleep while allowing light/modem sleep (e.g. BLE connected, EPD `BUSY`, USB).
    Deep,
}

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    no_light: u16,
    no_deep: u16,
}

/// Cooperative, zero-allocation RAII sleep inhibitor for single-executor embedded runtimes.
pub struct SleepLock {
    counts: Cell<Counts>,
    deep_waker: RefCell<Option<Waker>>,
}

impl Default for SleepLock {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepLock {
    pub const fn new() -> Self {
        Self {
            counts: Cell::new(Counts {
                no_light: 0,
                no_deep: 0,
            }),
            deep_waker: RefCell::new(None),
        }
    }

    /// Inhibit deep sleep while still allowing CPU WFI / light / modem sleep.
    pub fn acquire_no_deep_sleep(&self) -> SleepGuard<'_> {
        let mut c = self.counts.get();
        c.no_deep = c.no_deep.saturating_add(1);
        self.counts.set(c);
        SleepGuard {
            lock: self,
            level: SleepLevel::Deep,
        }
    }

    /// Inhibit both light sleep and deep sleep.
    pub fn acquire_no_light_sleep(&self) -> SleepGuard<'_> {
        let mut c = self.counts.get();
        c.no_light = c.no_light.saturating_add(1);
        self.counts.set(c);
        SleepGuard {
            lock: self,
            level: SleepLevel::Light,
        }
    }

    /// Returns `true` when no [`SleepLevel::Light`] guard is held.
    pub fn can_light_sleep(&self) -> bool {
        self.counts.get().no_light == 0
    }

    /// Returns `true` when neither [`SleepLevel::Light`] nor [`SleepLevel::Deep`] is held.
    pub fn can_deep_sleep(&self) -> bool {
        let c = self.counts.get();
        c.no_light == 0 && c.no_deep == 0
    }

    /// Zero-polling async wait until [`Self::can_deep_sleep`] becomes `true`.
    pub async fn wait_can_deep_sleep(&self) {
        poll_fn(|cx| {
            if self.can_deep_sleep() {
                Poll::Ready(())
            } else {
                *self.deep_waker.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    fn release(&self, level: SleepLevel) {
        let mut c = self.counts.get();
        match level {
            SleepLevel::Light => c.no_light = c.no_light.saturating_sub(1),
            SleepLevel::Deep => c.no_deep = c.no_deep.saturating_sub(1),
        }
        self.counts.set(c);
        if c.no_light == 0 && c.no_deep == 0 {
            if let Some(w) = self.deep_waker.borrow_mut().take() {
                w.wake();
            }
        }
    }
}

/// RAII guard that releases a [`SleepLock`] hold on drop.
pub struct SleepGuard<'a> {
    lock: &'a SleepLock,
    level: SleepLevel,
}

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.lock.release(self.level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_guards_control_light_and_deep_sleep() {
        let lock = SleepLock::new();
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());

        let g_deep = lock.acquire_no_deep_sleep();
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        {
            let _g_light = lock.acquire_no_light_sleep();
            assert!(!lock.can_light_sleep());
            assert!(!lock.can_deep_sleep());
        }

        // Light lock dropped; deep lock still held.
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        drop(g_deep);
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());
    }

    #[test]
    fn battery_write_guard_checks_usb_and_threshold() {
        assert!(is_battery_safe_for_write(0, false));
        assert!(is_battery_safe_for_write(2900, true));
        assert!(!is_battery_safe_for_write(3299, false));
        assert!(is_battery_safe_for_write(3300, false));
        assert!(is_battery_safe_for_write(4150, false));
    }
}
