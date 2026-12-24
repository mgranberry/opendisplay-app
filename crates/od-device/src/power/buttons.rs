//! Power-latch button debouncing, ADC resistor-ladder debouncing, MSD button encoding,
//! and unified board input polling (`OD-194`).

/// Default debounce duration (ms) for [`PowerLatchButton`].
pub const PWR_LATCH_DEBOUNCE_MS: u32 = 50;

/// Default long-press duration (ms) for [`PowerLatchButton`] clean shutdown.
pub const PWR_LATCH_SHUTDOWN_MS: u32 = 3000;

/// Duration (ms) a momentary button press remains latched in MSD `button_data`.
pub const BUTTON_PRESS_LATCH_MS: u32 = 2000;

/// Sentinel button ID meaning no button is pressed on an ADC resistor ladder.
pub const BUTTON_NONE: u8 = 0;

/// Lower 3 bits of OpenDisplay MSD `button_data`: button ID (`0..=7`).
pub const MSD_BUTTON_ID_MASK: u8 = 0x07;

/// 4-bit per-button press counter mask in OpenDisplay MSD `button_data` (`0..=15`).
pub const MSD_BUTTON_PRESS_COUNT_MASK: u8 = 0x0F;

/// Bit shift for per-button press counter in OpenDisplay MSD `button_data` (bits `3..=6`).
pub const MSD_BUTTON_PRESS_COUNT_SHIFT: u8 = 3;

/// Bit shift for current pressed state in OpenDisplay MSD `button_data` (bit `7`: `1` = pressed, `0` = released).
pub const MSD_BUTTON_STATE_SHIFT: u8 = 7;

/// Encode an OpenDisplay BLE MSD `button_data` byte:
/// `(button_id & 0x07) | ((press_count & 0x0F) << 3) | ((pressed as u8) << 7)`.
pub const fn encode_msd_button_byte(button_id: u8, press_count: u8, pressed: bool) -> u8 {
    (button_id & MSD_BUTTON_ID_MASK)
        | ((press_count & MSD_BUTTON_PRESS_COUNT_MASK) << MSD_BUTTON_PRESS_COUNT_SHIFT)
        | ((pressed as u8) << MSD_BUTTON_STATE_SHIFT)
}

/// Outcome of polling [`PowerLatchButton`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerButtonAction {
    None,
    ShortPress,
    LongPressShutdown,
}

/// Hardware-agnostic state machine for `OD_DEVICE_FLAG_PWR_LATCH` (`pwr_pin_3`).
///
/// Requires the power button to be released at least once after boot before arming
/// short-press or 3-second long-press shutdown, preventing a boot-hold from turning
/// the device off before the user lets go.
#[derive(Clone, Copy, Debug)]
pub struct PowerLatchButton {
    debounce_ms: u32,
    long_press_ms: u32,
    released_since_boot: bool,
    pressed_ms: u32,
    shutdown_fired: bool,
}

impl Default for PowerLatchButton {
    fn default() -> Self {
        Self::new(PWR_LATCH_DEBOUNCE_MS, PWR_LATCH_SHUTDOWN_MS)
    }
}

impl PowerLatchButton {
    pub const fn new(debounce_ms: u32, long_press_ms: u32) -> Self {
        Self::with_initial_pressed(debounce_ms, long_press_ms, true)
    }

    /// Create a power-latch button seeded with its boot-time pressed state.
    ///
    /// When `pressed_at_boot` is `false`, the button is already released at boot
    /// and armed immediately so the very first press is never swallowed as a boot-hold.
    /// When `pressed_at_boot` is `true`, the button requires one release before arming
    /// so holding power through boot cannot trigger a 3-second shutdown.
    pub const fn with_initial_pressed(
        debounce_ms: u32,
        long_press_ms: u32,
        pressed_at_boot: bool,
    ) -> Self {
        Self {
            debounce_ms,
            long_press_ms,
            released_since_boot: !pressed_at_boot,
            pressed_ms: 0,
            shutdown_fired: false,
        }
    }

    pub const fn is_pressed(&self) -> bool {
        self.released_since_boot && self.pressed_ms >= self.debounce_ms
    }

    /// Returns `true` when the power button is actively being held (even before
    /// debounce completes), so adaptive pollers immediately boost to fast cadence.
    pub const fn has_pending_activity(&self) -> bool {
        self.pressed_ms > 0
    }

    pub fn poll(&mut self, pressed: bool, dt_ms: u32) -> PowerButtonAction {
        if !self.released_since_boot {
            if !pressed {
                self.released_since_boot = true;
            }
            return PowerButtonAction::None;
        }
        if pressed {
            self.pressed_ms = self.pressed_ms.saturating_add(dt_ms);
            if self.pressed_ms >= self.long_press_ms && !self.shutdown_fired {
                self.shutdown_fired = true;
                return PowerButtonAction::LongPressShutdown;
            }
            return PowerButtonAction::None;
        }
        let action = if self.pressed_ms >= self.debounce_ms && !self.shutdown_fired {
            PowerButtonAction::ShortPress
        } else {
            PowerButtonAction::None
        };
        self.pressed_ms = 0;
        self.shutdown_fired = false;
        action
    }
}

/// Inclusive raw ADC band for one button on a resistor ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdcLadderBand {
    pub min_raw: u16,
    pub max_raw: u16,
    pub button_id: u8,
}

/// Hysteresis + consecutive-sample debouncer for ADC resistor-ladder buttons.
#[derive(Clone, Copy, Debug)]
pub struct AdcLadderDebouncer {
    bands: &'static [AdcLadderBand],
    hysteresis: u16,
    debounce_samples: u8,
    active_button: u8,
    candidate_button: u8,
    candidate_count: u8,
}

impl AdcLadderDebouncer {
    pub const fn new(
        bands: &'static [AdcLadderBand],
        hysteresis: u16,
        debounce_samples: u8,
    ) -> Self {
        let req = if debounce_samples == 0 {
            1
        } else {
            debounce_samples
        };
        Self {
            bands,
            hysteresis,
            debounce_samples: req,
            active_button: BUTTON_NONE,
            candidate_button: BUTTON_NONE,
            candidate_count: 0,
        }
    }

    pub const fn active(&self) -> u8 {
        self.active_button
    }

    /// Returns `true` when a button is active or a candidate transition is in progress
    /// (awaiting debounce confirmation), so adaptive pollers boost to fast cadence
    /// immediately on the first sample instead of waiting a full slow-poll interval.
    pub const fn has_pending_activity(&self) -> bool {
        self.active_button != BUTTON_NONE || self.candidate_count > 0
    }

    fn classify(&self, raw: u16) -> u8 {
        if self.active_button != BUTTON_NONE {
            for band in self.bands {
                if band.button_id == self.active_button {
                    let lo = band.min_raw.saturating_sub(self.hysteresis);
                    let hi = band.max_raw.saturating_add(self.hysteresis);
                    if raw >= lo && raw <= hi {
                        return self.active_button;
                    }
                    break;
                }
            }
        }
        for band in self.bands {
            if raw >= band.min_raw && raw <= band.max_raw {
                return band.button_id;
            }
        }
        BUTTON_NONE
    }

    /// Feed a raw ADC reading. Returns `Some(button_id)` on a debounced rising edge
    /// to a non-zero button, or `None` otherwise.
    pub fn update(&mut self, raw: u16) -> Option<u8> {
        let classified = self.classify(raw);
        if classified == self.active_button {
            self.candidate_button = classified;
            self.candidate_count = 0;
            return None;
        }
        if classified != self.candidate_button {
            self.candidate_button = classified;
            self.candidate_count = 1;
        } else {
            self.candidate_count = self.candidate_count.saturating_add(1);
        }
        if self.candidate_count >= self.debounce_samples {
            self.active_button = classified;
            self.candidate_count = 0;
            if classified != BUTTON_NONE {
                return Some(classified);
            }
        }
        None
    }
}

/// Result of one [`BoardInputPoller::poll`] tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardPollOutcome<const N: usize> {
    pub power_action: PowerButtonAction,
    pub ladder_edges: [Option<u8>; N],
    /// Raw bitmask of currently active inputs (bits 0..=6 = buttons, bit 7 = aux/USB).
    pub active_mask: u8,
    /// OpenDisplay packed MSD `button_data` byte (`id[2:0] | count[6:3] | state[7]`).
    pub msd_button_byte: u8,
    pub pressed_edge: bool,
    /// `true` when any button is active, pressed, or mid-debounce (candidate sample seen).
    /// Pass this to [`AdaptivePollCadence::next_interval_ms`] so slow-poll mode immediately
    /// drops to fast cadence on the first sample of a button press.
    pub pending_activity: bool,
    pub sample_power_now: bool,
}

/// Shared poller combining [`PowerLatchButton`], `N` [`AdcLadderDebouncer`] channels,
/// OpenDisplay MSD button event encoding, and periodic power-sampling cadence.
pub struct BoardInputPoller<const N: usize> {
    power_button: PowerLatchButton,
    ladders: [AdcLadderDebouncer; N],
    power_sample_every_ticks: u32,
    ticks: u32,
    prev_active_mask: u8,
    aux_initialized: bool,
    press_counts: [u8; 8],
    msd_button_byte: u8,
}

impl<const N: usize> BoardInputPoller<N> {
    pub const fn new(
        power_button: PowerLatchButton,
        ladders: [AdcLadderDebouncer; N],
        power_sample_every_ticks: u32,
    ) -> Self {
        Self {
            power_button,
            ladders,
            power_sample_every_ticks: if power_sample_every_ticks == 0 {
                1
            } else {
                power_sample_every_ticks
            },
            ticks: 0,
            prev_active_mask: 0,
            aux_initialized: false,
            press_counts: [0; 8],
            msd_button_byte: 0,
        }
    }

    pub fn poll(
        &mut self,
        pwr_pin_high: bool,
        pwr_inverted: bool,
        ladder_raws: [u16; N],
        aux_mask: u8,
        dt_ms: u32,
    ) -> BoardPollOutcome<N> {
        self.ticks = self.ticks.wrapping_add(1);
        let pwr_pressed = if pwr_inverted {
            !pwr_pin_high
        } else {
            pwr_pin_high
        };
        let power_action = self.power_button.poll(pwr_pressed, dt_ms);

        let mut active_mask = u8::from(self.power_button.is_pressed()) | (aux_mask & 0x80);
        if !self.aux_initialized {
            // Seed initial USB/aux state without emitting a spurious boot press edge.
            self.prev_active_mask = (self.prev_active_mask & 0x7F) | (aux_mask & 0x80);
            self.aux_initialized = true;
        }
        let mut ladder_edges = [None; N];
        let mut pending_activity = self.power_button.has_pending_activity() || pwr_pressed;

        for i in 0..N {
            ladder_edges[i] = self.ladders[i].update(ladder_raws[i]);
            if self.ladders[i].has_pending_activity() {
                pending_activity = true;
            }
            let active = self.ladders[i].active();
            if active != BUTTON_NONE && active < 8 {
                active_mask |= 1 << active;
            }
        }

        let mut pressed_edge = false;
        let rising = active_mask & !self.prev_active_mask;
        let falling = self.prev_active_mask & !active_mask;

        for id in 0..8u8 {
            let bit = 1u8 << id;
            if (rising & bit) != 0 {
                self.press_counts[id as usize] =
                    self.press_counts[id as usize].wrapping_add(1) & MSD_BUTTON_PRESS_COUNT_MASK;
                self.msd_button_byte =
                    encode_msd_button_byte(id, self.press_counts[id as usize], true);
                if id < 7 {
                    pressed_edge = true;
                }
            } else if (falling & bit) != 0 {
                self.msd_button_byte =
                    encode_msd_button_byte(id, self.press_counts[id as usize], false);
            }
        }
        self.prev_active_mask = active_mask;

        BoardPollOutcome {
            power_action,
            ladder_edges,
            active_mask,
            msd_button_byte: self.msd_button_byte,
            pressed_edge,
            pending_activity: pending_activity || pressed_edge || (active_mask & 0x7F) != 0,
            sample_power_now: self.ticks.is_multiple_of(self.power_sample_every_ticks),
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that when `pressed_at_boot = true`, holding the power button across arbitrary
    /// bounded ticks prior to the first release NEVER emits `ShortPress` or
    /// `LongPressShutdown`, and once released it arms cleanly for both short and long press.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_power_latch_button_boot_hold_immunity_and_actions() {
        let mut btn = PowerLatchButton::with_initial_pressed(
            PWR_LATCH_DEBOUNCE_MS,
            PWR_LATCH_SHUTDOWN_MS,
            true,
        );

        // Arbitrary boot-hold ticks while still pressed: never emits any action or is_pressed.
        let mut i = 0u8;
        while i < 4 {
            let dt: u32 = kani::any();
            let act = btn.poll(true, dt);
            assert!(act == PowerButtonAction::None);
            assert!(!btn.is_pressed());
            i += 1;
        }

        // First release arms the button without firing ShortPress.
        assert!(btn.poll(false, kani::any()) == PowerButtonAction::None);
        assert!(!btn.is_pressed());

        // Subsequent press/release sequence: verify exact debounce and long-press boundaries.
        let hold_ms: u32 = kani::any();
        let a_hold = btn.poll(true, hold_ms);
        if hold_ms >= PWR_LATCH_SHUTDOWN_MS {
            assert!(a_hold == PowerButtonAction::LongPressShutdown);
            // Holding longer must not re-fire shutdown, nor fire ShortPress on release.
            assert!(btn.poll(true, kani::any()) == PowerButtonAction::None);
            assert!(btn.poll(false, kani::any()) == PowerButtonAction::None);
        } else {
            assert!(a_hold == PowerButtonAction::None);
            let a_rel = btn.poll(false, 10);
            if hold_ms >= PWR_LATCH_DEBOUNCE_MS {
                assert!(a_rel == PowerButtonAction::ShortPress);
            } else {
                assert!(a_rel == PowerButtonAction::None);
            }
        }

        kani::cover!(hold_ms == PWR_LATCH_SHUTDOWN_MS, "exact long press");
        kani::cover!(hold_ms == PWR_LATCH_DEBOUNCE_MS, "exact short press");
        kani::cover!(hold_ms < PWR_LATCH_DEBOUNCE_MS, "bounce ignored");
    }
}
