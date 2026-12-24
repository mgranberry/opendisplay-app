//! Cooperative light/deep sleep lock (`SleepLock`/`SleepGuard`) and OD-139 leakage
//! A/B diagnostic schedule (`OD-194`).

use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::task::{Poll, Waker};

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
///
/// ```compile_fail
/// use od_device::power::{SleepGuard, SleepLock};
/// let lock = SleepLock::new();
/// let g1: SleepGuard<'_> = lock.acquire_no_light_sleep();
/// let _g2 = g1.clone();
/// ```
///
/// ```compile_fail
/// use od_device::power::{SleepGuard, SleepLevel, SleepLock};
/// let lock = SleepLock::new();
/// let _forged = SleepGuard { lock: &lock, level: SleepLevel::Light };
/// ```
///
/// ```
/// use od_device::power::SleepLock;
/// let lock = SleepLock::new();
/// let guard = lock.acquire_no_light_sleep();
/// assert!(!lock.can_light_sleep());
/// drop(guard);
/// assert!(lock.can_light_sleep());
/// ```
#[must_use = "dropping a SleepGuard immediately releases its sleep inhibition"]
pub struct SleepGuard<'a> {
    lock: &'a SleepLock,
    level: SleepLevel,
}

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.lock.release(self.level);
    }
}

/// Input-pull configuration arm for the OD-139 GPIO7 (MISO) / GPIO6 (BUSY)
/// single-image leakage schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LeakageArm {
    /// GPIO7 no pull, GPIO6 no pull.
    Control = 0,
    /// GPIO7 weak pull-up, GPIO6 no pull.
    MisoPullUp = 1,
    /// GPIO7 no pull, GPIO6 weak pull-down.
    BusyPullDown = 2,
    /// GPIO7 weak pull-up, GPIO6 weak pull-down.
    Both = 3,
}

impl LeakageArm {
    pub const fn miso_pull_up(self) -> bool {
        matches!(self, Self::MisoPullUp | Self::Both)
    }

    pub const fn busy_pull_down(self) -> bool {
        matches!(self, Self::BusyPullDown | Self::Both)
    }
}

/// Timed input-pull schedule for single-image leakage screening without OTA/reboot
/// discontinuities. Starts with two identical controls to measure repeatability,
/// then flanks each pull arm with adjacent controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeakageSchedule {
    step_secs: u64,
    applied_step: Option<u8>,
    transition_uptime_s: u64,
}

impl LeakageSchedule {
    /// 5 hours per arm (`18,000 s`), leaving 60 min of allowance above `leakage.sql`'s
    /// 240-minute (4-hour) minimum for the initial 10-minute boot skip and delayed transitions.
    pub const DEFAULT_STEP_SECS: u64 = 5 * 3600;

    /// Arm order: two controls for repeatability, then MISO, BUSY, and Both each
    /// flanked by adjacent controls (8 steps = 40 h full cycle).
    pub const SEQUENCE: [LeakageArm; 8] = [
        LeakageArm::Control,
        LeakageArm::Control,
        LeakageArm::MisoPullUp,
        LeakageArm::Control,
        LeakageArm::BusyPullDown,
        LeakageArm::Control,
        LeakageArm::Both,
        LeakageArm::Control,
    ];

    pub const fn new(step_secs: u64) -> Self {
        Self {
            step_secs: if step_secs == 0 { 1 } else { step_secs },
            applied_step: None,
            transition_uptime_s: 0,
        }
    }

    /// Check whether a new arm should be applied at `uptime_s`. Only transitions
    /// when `idle` is `true` so SPI and panel pins are never modified mid-transfer.
    /// Measures `step_secs` from the actual previous transition time so a delayed
    /// transition never shortens the following arm.
    pub fn maybe_advance(&mut self, uptime_s: u64, idle: bool) -> Option<(u8, LeakageArm)> {
        if !idle {
            return None;
        }
        let next_step = match self.applied_step {
            None => 0u8,
            Some(cur) => {
                if uptime_s.saturating_sub(self.transition_uptime_s) < self.step_secs {
                    return None;
                }
                cur.wrapping_add(1)
            }
        };
        self.applied_step = Some(next_step);
        self.transition_uptime_s = uptime_s;
        Some((
            next_step,
            Self::SEQUENCE[usize::from(next_step) % Self::SEQUENCE.len()],
        ))
    }

    pub const fn current_step(&self) -> u8 {
        match self.applied_step {
            Some(s) => s,
            None => 0,
        }
    }

    pub const fn current_arm(&self) -> LeakageArm {
        match self.applied_step {
            Some(s) => Self::SEQUENCE[(s as usize) % Self::SEQUENCE.len()],
            None => LeakageArm::Control,
        }
    }

    pub const fn transition_uptime_s(&self) -> u64 {
        self.transition_uptime_s
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that nested `SleepGuard` acquisitions accurately gate `can_light_sleep()` and
    /// `can_deep_sleep()`, and dropping guards in either order restores sleep eligibility
    /// without underflow.
    #[kani::proof]
    fn proof_sleep_lock_nested_light_and_deep_guards() {
        let lock = SleepLock::new();
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());

        let hold_light_1: bool = kani::any();
        let hold_light_2: bool = kani::any();
        let hold_deep_1: bool = kani::any();
        let drop_light_first: bool = kani::any();

        let g_l1 = if hold_light_1 {
            Some(lock.acquire_no_light_sleep())
        } else {
            None
        };
        let g_l2 = if hold_light_2 {
            Some(lock.acquire_no_light_sleep())
        } else {
            None
        };
        let g_d1 = if hold_deep_1 {
            Some(lock.acquire_no_deep_sleep())
        } else {
            None
        };

        let any_light = hold_light_1 || hold_light_2;
        let any_deep = hold_deep_1;
        assert!(lock.can_light_sleep() == !any_light);
        assert!(lock.can_deep_sleep() == (!any_light && !any_deep));

        if drop_light_first {
            drop(g_l1);
            assert!(lock.can_light_sleep() == !hold_light_2);
            assert!(lock.can_deep_sleep() == (!hold_light_2 && !hold_deep_1));
            drop(g_l2);
            assert!(lock.can_light_sleep());
            assert!(lock.can_deep_sleep() == !hold_deep_1);
            drop(g_d1);
        } else {
            drop(g_d1);
            assert!(lock.can_light_sleep() == !any_light);
            assert!(lock.can_deep_sleep() == !any_light);
            drop(g_l2);
            assert!(lock.can_light_sleep() == !hold_light_1);
            assert!(lock.can_deep_sleep() == !hold_light_1);
            drop(g_l1);
        }

        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());
        kani::cover!(hold_light_1 && hold_light_2 && hold_deep_1, "all nested");
        kani::cover!(!hold_light_1 && !hold_light_2 && hold_deep_1, "deep only");
    }
}
