//! Two-stage adaptive radio poll cadence for Thread Sleepy End Devices (SED)
//! and Wi-Fi power-save modes (`OD-137`).
//!
//! - **Idle**: slow parent poll (`2–5 s`, targeting ~10–15 µA System ON sleep on nRF52840).
//! - **Active**: fast poll (`10–20 ms`) during active commands/uploads/refreshes.
//! - **Grace**: keeps fast poll for `grace_ms` after `REFRESH_COMPLETE` so follow-up
//!   queries or back-to-back updates don't hit a slow-poll stall, then relaxes to Idle.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioCadenceConfig {
    pub idle_poll_ms: u32,
    pub active_poll_ms: u32,
    pub grace_ms: u32,
}

impl Default for RadioCadenceConfig {
    fn default() -> Self {
        Self {
            idle_poll_ms: 3_000,
            active_poll_ms: 15,
            grace_ms: 2_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioCadenceState {
    Idle,
    Active,
    Grace { until_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioCadence {
    config: RadioCadenceConfig,
    state: RadioCadenceState,
}

impl RadioCadence {
    pub const fn new(config: RadioCadenceConfig) -> Self {
        Self {
            config,
            state: RadioCadenceState::Idle,
        }
    }

    pub const fn state(&self) -> RadioCadenceState {
        self.state
    }

    /// Returns the millisecond deadline at which [`RadioCadenceState::Grace`]
    /// relaxes to [`RadioCadenceState::Idle`], if currently in grace.
    pub const fn grace_deadline_ms(&self) -> Option<u64> {
        match self.state {
            RadioCadenceState::Grace { until_ms } => Some(until_ms),
            RadioCadenceState::Idle | RadioCadenceState::Active => None,
        }
    }

    /// Evaluates whether the radio should remain in high-energy mode at
    /// `now_ms`, automatically relaxing expired [`RadioCadenceState::Grace`]
    /// to [`RadioCadenceState::Idle`].
    pub fn is_high_energy(&mut self, now_ms: u64) -> bool {
        let _ = self.poll_interval_ms(now_ms);
        !matches!(self.state, RadioCadenceState::Idle)
    }

    /// Evaluates the desired poll period at `now_ms`, automatically relaxing
    /// from [`RadioCadenceState::Grace`] to [`RadioCadenceState::Idle`] once
    /// `now_ms >= until_ms`.
    pub fn poll_interval_ms(&mut self, now_ms: u64) -> u32 {
        if let RadioCadenceState::Grace { until_ms } = self.state {
            if now_ms >= until_ms {
                self.state = RadioCadenceState::Idle;
            }
        }
        match self.state {
            RadioCadenceState::Idle => self.config.idle_poll_ms,
            RadioCadenceState::Active | RadioCadenceState::Grace { .. } => {
                self.config.active_poll_ms
            }
        }
    }

    /// Records inbound command/transfer activity; enters fast poll immediately.
    pub fn on_activity(&mut self, now_ms: u64, upload_active: bool) -> u32 {
        self.state = if upload_active {
            RadioCadenceState::Active
        } else {
            RadioCadenceState::Grace {
                until_ms: now_ms.saturating_add(u64::from(self.config.grace_ms)),
            }
        };
        self.config.active_poll_ms
    }

    /// Enters the post-transfer grace window (e.g., after `REFRESH_COMPLETE`).
    pub fn on_transfer_done(&mut self, now_ms: u64) -> u32 {
        if self.config.grace_ms == 0 {
            self.state = RadioCadenceState::Idle;
            self.config.idle_poll_ms
        } else {
            self.state = RadioCadenceState::Grace {
                until_ms: now_ms.saturating_add(u64::from(self.config.grace_ms)),
            };
            self.config.active_poll_ms
        }
    }

    /// Immediately relaxes to slow idle poll before a blocking display refresh
    /// (the transfer is complete and the peer is only awaiting refresh completion).
    pub fn on_refresh_start(&mut self) -> u32 {
        self.state = RadioCadenceState::Idle;
        self.config.idle_poll_ms
    }

    /// Immediately relaxes to slow idle poll (e.g., after clean TCP FIN teardown).
    pub fn on_disconnect(&mut self) -> u32 {
        self.state = RadioCadenceState::Idle;
        self.config.idle_poll_ms
    }
}

/// Transport-level high-energy radio state controller (e.g. Thread active
/// `rx_on_when_idle` wakelock). Kept separate from [`DisplaySink`] so display
/// drivers never own radio power state.
pub trait RadioEnergyController {
    /// Transitions the radio between high-energy active mode (`true`) and
    /// low-power sleepy/CSL mode (`false`).
    fn set_high_energy(&mut self, active: bool);
}

impl RadioEnergyController for () {
    fn set_high_energy(&mut self, _active: bool) {}
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_radio_cadence_transitions() {
        let idle: u32 = kani::any();
        let active: u32 = kani::any();
        let grace: u32 = kani::any();
        kani::assume(active > 0 && active < idle);
        kani::assume(grace > 0 && grace <= 60_000);

        let now_ms: u64 = kani::any();
        kani::assume(now_ms <= u64::MAX - u64::from(grace));

        let mut cadence = RadioCadence::new(RadioCadenceConfig {
            idle_poll_ms: idle,
            active_poll_ms: active,
            grace_ms: grace,
        });
        assert!(cadence.poll_interval_ms(now_ms) == idle);
        assert!(!cadence.is_high_energy(now_ms));
        assert!(cadence.grace_deadline_ms().is_none());

        // Active upload pins fast poll regardless of elapsed time.
        assert!(cadence.on_activity(now_ms, true) == active);
        assert!(cadence.poll_interval_ms(now_ms.saturating_add(u64::from(grace))) == active);
        assert!(cadence.is_high_energy(now_ms.saturating_add(u64::from(grace))));
        assert!(cadence.grace_deadline_ms().is_none());

        // Pre-refresh relaxation drops immediately to Idle without waiting for grace.
        assert!(cadence.on_refresh_start() == idle);
        assert!(cadence.state() == RadioCadenceState::Idle);
        assert!(!cadence.is_high_energy(now_ms));
        kani::cover!(cadence.state() == RadioCadenceState::Idle);

        // Transfer completion enters grace, stays fast before deadline, relaxes at deadline.
        assert!(cadence.on_transfer_done(now_ms) == active);
        assert!(cadence.grace_deadline_ms() == Some(now_ms + u64::from(grace)));
        let before = now_ms + u64::from(grace) - 1;
        assert!(cadence.poll_interval_ms(before) == active);
        assert!(cadence.is_high_energy(before));
        let at_deadline = now_ms + u64::from(grace);
        assert!(cadence.poll_interval_ms(at_deadline) == idle);
        assert!(cadence.state() == RadioCadenceState::Idle);
        assert!(!cadence.is_high_energy(at_deadline));
        assert!(cadence.grace_deadline_ms().is_none());
        kani::cover!(cadence.grace_deadline_ms().is_none());
    }
}
