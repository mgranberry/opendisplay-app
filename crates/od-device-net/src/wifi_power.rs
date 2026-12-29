//! Allocation-free `no_std` Wi-Fi STA power-save and Wi-Fi 6 Individual TWT
//! policy (`OD-158`), shared across ESP32-C3 (Wi-Fi 4), ESP32-C6 (Wi-Fi 6 TWT),
//! and future Wi-Fi boards.
//!
//! Policy contract:
//! - **USB / external power**: stay in [`WifiPowerState::HighPerformance`]
//!   (`PowerSaveMode::None`, full TX power, TWT torn down) for minimum latency
//!   and peak throughput.
//! - **Battery, active transfer or grace window**: temporarily boost to
//!   [`WifiPowerState::HighPerformance`] so image uploads and OTAs run at full
//!   speed, then step down once idle for `grace_ms`.
//! - **Battery, idle**: enter [`WifiPowerState::TwtSleep`] when the hardware
//!   and AP support Wi-Fi 6 Individual TWT, otherwise fall back cleanly to
//!   [`WifiPowerState::ModemSleepMax`] (`PowerSaveMode::Maximum` + configured
//!   `listen_interval` beacons) with reduced battery TX power.

/// Target Wi-Fi STA modem power-save state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiPowerState {
    /// Modem awake continuously (`WIFI_PS_NONE`), TWT inactive.
    HighPerformance,
    /// DTIM-1 modem sleep (`WIFI_PS_MIN_MODEM`), TWT inactive.
    ModemSleepMin,
    /// Multi-beacon modem sleep (`WIFI_PS_MAX_MODEM` + `listen_interval`), TWT inactive.
    ModemSleepMax,
    /// Wi-Fi 6 Individual TWT negotiated on top of `WIFI_PS_MAX_MODEM`.
    TwtSleep,
}

impl WifiPowerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HighPerformance => "high",
            Self::ModemSleepMin => "ps-min",
            Self::ModemSleepMax => "ps-max",
            Self::TwtSleep => "twt",
        }
    }
}

/// Wi-Fi 6 Individual TWT (802.11ax iTWT) negotiation parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiTwtParams {
    /// Target interval between TWT service periods in milliseconds (default 10 s).
    pub wake_interval_ms: u32,
    /// Minimum wake duration per TWT service period in milliseconds (default 64 ms).
    pub min_wake_duration_ms: u16,
    /// Setup handshake timeout in milliseconds (default 5 s).
    pub timeout_ms: u16,
    /// Trigger-enabled TWT (AP triggers UL frames during service period).
    pub trigger_enabled: bool,
    /// Unannounced TWT (STA does not need to send PS-Poll/QoS-Null on wake).
    pub unannounced: bool,
}

impl Default for WifiTwtParams {
    fn default() -> Self {
        Self {
            wake_interval_ms: 10_000,
            min_wake_duration_ms: 64,
            timeout_ms: 5_000,
            trigger_enabled: true,
            unannounced: true,
        }
    }
}

/// Static configuration for [`WifiPowerPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiPowerConfig {
    /// Post-transfer high-power grace period before stepping down on battery (ms).
    pub grace_ms: u32,
    /// Wi-Fi 6 Individual TWT parameters used when hardware + AP support TWT.
    pub twt: WifiTwtParams,
    /// Beacon listen interval used by `WIFI_PS_MAX_MODEM` (10 beacons ≈ 1.024 s).
    pub listen_interval: u16,
    /// Max Wi-Fi TX power in 0.25 dBm units when USB-powered (`78` = 19.5 dBm).
    pub usb_tx_power_qdbm: i8,
    /// Max Wi-Fi TX power in 0.25 dBm units on battery (`40` = 10.0 dBm).
    pub battery_tx_power_qdbm: i8,
}

impl Default for WifiPowerConfig {
    fn default() -> Self {
        Self {
            listen_interval: 10,
            grace_ms: 5_000,
            usb_tx_power_qdbm: 78,
            battery_tx_power_qdbm: 40,
            twt: WifiTwtParams::default(),
        }
    }
}

/// Clockless Wi-Fi power-save state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiPowerPolicy {
    cfg: WifiPowerConfig,
    hw_supports_twt: bool,
    ap_rejected_twt: bool,
    last_activity_ms: Option<u64>,
}

impl WifiPowerPolicy {
    pub const fn new(cfg: WifiPowerConfig, hw_supports_twt: bool) -> Self {
        Self {
            cfg,
            hw_supports_twt,
            ap_rejected_twt: false,
            last_activity_ms: None,
        }
    }

    pub const fn config(&self) -> WifiPowerConfig {
        self.cfg
    }

    /// Records network session activity at `now_ms`, arming the post-transfer grace window.
    pub fn on_activity(&mut self, now_ms: u64) {
        self.last_activity_ms = Some(now_ms);
    }

    /// Marks the current AP association as not supporting Individual TWT so we
    /// fall back to [`WifiPowerState::ModemSleepMax`] without retrying until reconnect.
    pub fn on_twt_rejected(&mut self) {
        self.ap_rejected_twt = true;
    }

    /// Resets per-association state on Wi-Fi disconnect.
    pub fn on_disconnected(&mut self) {
        self.ap_rejected_twt = false;
    }

    /// Computes the desired Wi-Fi power-save state at `now_ms`.
    pub fn target_state(
        &self,
        usb_powered: bool,
        session_active: bool,
        now_ms: u64,
    ) -> WifiPowerState {
        if usb_powered || session_active {
            return WifiPowerState::HighPerformance;
        }
        if let Some(last) = self.last_activity_ms {
            if now_ms.saturating_sub(last) < u64::from(self.cfg.grace_ms) {
                return WifiPowerState::HighPerformance;
            }
        }
        if self.hw_supports_twt && !self.ap_rejected_twt {
            WifiPowerState::TwtSleep
        } else {
            WifiPowerState::ModemSleepMax
        }
    }

    /// Returns the desired max TX power (in 0.25 dBm steps).
    pub const fn target_tx_power_qdbm(&self, usb_powered: bool) -> i8 {
        if usb_powered {
            self.cfg.usb_tx_power_qdbm
        } else {
            self.cfg.battery_tx_power_qdbm
        }
    }

    /// Returns the remaining milliseconds until the battery grace window expires,
    /// if currently held in [`WifiPowerState::HighPerformance`] only by grace.
    pub fn grace_remaining_ms(
        &self,
        usb_powered: bool,
        session_active: bool,
        now_ms: u64,
    ) -> Option<u64> {
        if usb_powered || session_active {
            return None;
        }
        let last = self.last_activity_ms?;
        let elapsed = now_ms.saturating_sub(last);
        let grace = u64::from(self.cfg.grace_ms);
        if elapsed < grace {
            Some(grace - elapsed)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_stays_high_power_and_battery_steps_down_after_grace() {
        let mut p = WifiPowerPolicy::new(WifiPowerConfig::default(), false);
        assert_eq!(
            p.target_state(true, false, 0),
            WifiPowerState::HighPerformance
        );
        assert_eq!(p.target_tx_power_qdbm(true), 78);

        assert_eq!(
            p.target_state(false, false, 0),
            WifiPowerState::ModemSleepMax
        );
        assert_eq!(p.target_tx_power_qdbm(false), 40);

        p.on_activity(1_000);
        assert_eq!(
            p.target_state(false, true, 1_000),
            WifiPowerState::HighPerformance
        );
        assert_eq!(
            p.target_state(false, false, 5_999),
            WifiPowerState::HighPerformance
        );
        assert_eq!(p.grace_remaining_ms(false, false, 5_999), Some(1));
        assert_eq!(
            p.target_state(false, false, 6_000),
            WifiPowerState::ModemSleepMax
        );
        assert_eq!(p.grace_remaining_ms(false, false, 6_000), None);
    }

    #[test]
    fn wifi6_twt_falls_back_on_ap_rejection_and_resets_on_disconnect() {
        let mut p = WifiPowerPolicy::new(WifiPowerConfig::default(), true);
        assert_eq!(p.target_state(false, false, 0), WifiPowerState::TwtSleep);
        assert_eq!(
            p.target_state(true, false, 0),
            WifiPowerState::HighPerformance
        );

        p.on_twt_rejected();
        assert_eq!(
            p.target_state(false, false, 0),
            WifiPowerState::ModemSleepMax
        );

        p.on_disconnected();
        assert_eq!(p.target_state(false, false, 0), WifiPowerState::TwtSleep);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove `WifiPowerPolicy` state transitions:
    /// - USB or active session always selects `HighPerformance` with no grace countdown.
    /// - Battery within `grace_ms` of `last_activity_ms` stays `HighPerformance` and reports
    ///   exact remaining grace.
    /// - Post-grace selects `TwtSleep` iff `hw_supports_twt && !ap_rejected_twt`, else
    ///   `ModemSleepMax`.
    /// - `on_twt_rejected()` forces `ModemSleepMax` and `on_disconnected()` clears rejection.
    #[kani::proof]
    fn proof_wifi_power_policy_states_grace_and_twt_recovery() {
        let grace_ms: u32 = kani::any();
        kani::assume(grace_ms > 0 && grace_ms <= 60_000);
        let grace_u64 = u64::from(grace_ms);
        let hw_twt: bool = kani::any();
        let cfg = WifiPowerConfig {
            grace_ms,
            ..WifiPowerConfig::default()
        };
        let mut policy = WifiPowerPolicy::new(cfg, hw_twt);

        // Fresh policy (no activity yet) never wakes spontaneously on battery.
        let t0: u64 = kani::any();
        let expected_idle = if hw_twt {
            WifiPowerState::TwtSleep
        } else {
            WifiPowerState::ModemSleepMax
        };
        assert!(policy.target_state(false, false, t0) == expected_idle);
        assert!(policy.grace_remaining_ms(false, false, t0).is_none());

        // USB or active session always forces HighPerformance.
        let usb: bool = kani::any();
        let active: bool = kani::any();
        if usb || active {
            assert!(policy.target_state(usb, active, t0) == WifiPowerState::HighPerformance);
            assert!(policy.grace_remaining_ms(usb, active, t0).is_none());
        }

        // Activity arms grace window.
        let t_act: u64 = kani::any();
        kani::assume(t_act <= u64::MAX - grace_u64);
        policy.on_activity(t_act);

        let dt: u64 = kani::any();
        kani::assume(dt <= grace_u64.saturating_add(100));
        let now = t_act.saturating_add(dt);
        let st = policy.target_state(false, false, now);
        let rem = policy.grace_remaining_ms(false, false, now);
        if dt < grace_u64 {
            assert!(st == WifiPowerState::HighPerformance);
            assert!(rem == Some(grace_u64 - dt));
        } else {
            assert!(st == expected_idle);
            assert!(rem.is_none());
        }

        // TWT rejection falls back to ModemSleepMax; disconnect restores TWT eligibility.
        policy.on_twt_rejected();
        assert!(
            policy.target_state(false, false, t_act + grace_u64) == WifiPowerState::ModemSleepMax
        );
        policy.on_disconnected();
        assert!(policy.target_state(false, false, t_act + grace_u64) == expected_idle);

        kani::cover!(hw_twt && dt >= grace_u64, "TwtSleep after grace");
        kani::cover!(!hw_twt && dt >= grace_u64, "ModemSleepMax after grace");
        kani::cover!(dt + 1 == grace_u64, "1ms before grace expiry");
    }
}
