//! Cooperative light/deep sleep lock (`SleepLock`/`SleepGuard`, delegated to [`miser::sleep_lock`]),
//! reset-boundary handoff (`PreparedSleep`/`PreparedShutdown`/`Ready`, delegated to [`miser::handoff`]),
//! quiet-window scavenging (`ScavengeSession`, delegated to [`miser::scavenge`]),
//! and OD-139 leakage A/B diagnostic schedule (`OD-194`).
//!
//! ```compile_fail
//! use od_device::power::{SleepGuard, SleepLock};
//! fn require_clone<T: Clone>(_: T) {}
//! let lock = SleepLock::new();
//! let g1: SleepGuard<'_> = lock.acquire_no_light_sleep().unwrap();
//! require_clone(g1);
//! ```
//!
//! ```
//! use od_device::power::SleepLock;
//! let lock = SleepLock::new();
//! let guard = lock.acquire_no_light_sleep().unwrap();
//! assert!(!lock.can_light_sleep());
//! drop(guard);
//! assert!(lock.can_light_sleep());
//! ```

pub use miser::handoff::{
    PreparedShutdown, PreparedSleep, Ready, SleepHold, StatelessReady, VolatileState, WakeAccess,
};
pub use miser::scavenge::{ScavengeConfig, ScavengeSession};
pub use miser::sleep_lock::{
    DeepSleepDenyReason, DeepSleepPermit, DeepSleepWakeContext, LatchedSleepLock, SleepGuard,
    SleepLevel, SleepLock, SleepLockCapacityError, SleepLockToken,
};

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
    step_secs: u32,
    transition_uptime_s: u32,
    applied_step: Option<u8>,
}

impl LeakageSchedule {
    /// 5 hours per arm (`18,000 s`), leaving 60 min of allowance above `leakage.sql`'s
    /// 240-minute (4-hour) minimum for the initial 10-minute boot skip and delayed transitions.
    pub const DEFAULT_STEP_SECS: u32 = 5 * 3600;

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

    pub const fn new(step_secs: u32) -> Self {
        Self {
            step_secs: if step_secs == 0 { 1 } else { step_secs },
            transition_uptime_s: 0,
            applied_step: None,
        }
    }

    /// Check whether a new arm should be applied at `uptime_s`. Only transitions
    /// when `idle` is `true` so SPI and panel pins are never modified mid-transfer.
    /// Measures `step_secs` from the actual previous transition time so a delayed
    /// transition never shortens the following arm.
    pub fn maybe_advance(&mut self, uptime_s: u32, idle: bool) -> Option<(u8, LeakageArm)> {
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

    pub const fn transition_uptime_s(&self) -> u32 {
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
            let Ok(g) = lock.acquire_no_light_sleep() else {
                panic!("empty SleepLock must grant light guard 1");
            };
            Some(g)
        } else {
            None
        };
        let g_l2 = if hold_light_2 {
            let Ok(g) = lock.acquire_no_light_sleep() else {
                panic!("SleepLock must grant light guard 2");
            };
            Some(g)
        } else {
            None
        };
        let g_d1 = if hold_deep_1 {
            let Ok(g) = lock.acquire_no_deep_sleep() else {
                panic!("empty SleepLock must grant deep guard 1");
            };
            Some(g)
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
