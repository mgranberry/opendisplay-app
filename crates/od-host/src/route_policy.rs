//! Single source of truth for transport route classification, auto-route
//! priority ranking, and live route availability (`OD-183`).
//!
//! Shared across `od-host`, `od-bridge` (FRB sync API), and Flutter Studio so
//! route selection and UI availability badges can never drift.

use std::collections::BTreeMap;

use crate::lan::discovery::LanLinkClass;

/// Strong BLE RSSI threshold (dBm) above which BLE (~20–31 KB/s) beats
/// Thread 6LoWPAN (~2.6–5 KB/s) under [`RoutePreference::Auto`] (`OD-183`).
pub const STRONG_BLE_RSSI_THRESHOLD_DBM: i16 = -75;

/// Default lifetime (15 minutes) for a user's temporary tap-to-prefer transport
/// override before it automatically expires back to `Auto` (`OD-183`).
pub const ROUTE_OVERRIDE_TTL_MS: u64 = 15 * 60 * 1000;

/// Soft, time-bounded per-device route preference selected from the UI (`OD-183`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TemporaryRouteOverride {
    pub route: SelectedRouteKind,
    pub expires_at_ms: u64,
}

impl TemporaryRouteOverride {
    /// Returns the preferred route iff `now_ms < expires_at_ms`.
    #[inline]
    pub const fn active_at(self, now_ms: u64) -> Option<SelectedRouteKind> {
        if now_ms < self.expires_at_ms {
            Some(self.route)
        } else {
            None
        }
    }
}

/// Process-wide table of temporary per-device route overrides (`OD-183`).
#[derive(Default, Debug)]
pub struct RouteOverrideTable {
    entries: BTreeMap<String, TemporaryRouteOverride>,
}

impl RouteOverrideTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the active (non-expired) temporary override for `target_id`.
    pub fn active_at(&self, target_id: &str, now_ms: u64) -> Option<SelectedRouteKind> {
        self.entries
            .get(target_id)
            .and_then(|entry| entry.active_at(now_ms))
    }

    /// Toggles `target_id`'s temporary override: tapping the already-active
    /// route clears back to `None` (`Auto`); otherwise sets `target` for
    /// [`ROUTE_OVERRIDE_TTL_MS`].
    pub fn toggle(
        &mut self,
        target_id: String,
        target: SelectedRouteKind,
        now_ms: u64,
    ) -> Option<SelectedRouteKind> {
        if self.active_at(&target_id, now_ms) == Some(target) {
            self.entries.remove(&target_id);
            return None;
        }
        let entry = TemporaryRouteOverride {
            route: target,
            expires_at_ms: now_ms.saturating_add(ROUTE_OVERRIDE_TTL_MS),
        };
        self.entries.insert(target_id, entry);
        Some(target)
    }

    /// Updates an active override when a live send/probe transitions to a
    /// fallback route so the UI pill reflects the route that actually took
    /// over instead of staying stuck on a failed route.
    ///
    /// If no override was active (the device was already in `Auto`), leaves it
    /// in `Auto` (`None`).
    pub fn on_route_fallback(
        &mut self,
        target_id: &str,
        fallback_route: SelectedRouteKind,
        now_ms: u64,
    ) -> Option<SelectedRouteKind> {
        let Some(current) = self.active_at(target_id, now_ms) else {
            self.entries.remove(target_id);
            return None;
        };
        if current == fallback_route {
            return Some(current);
        }
        let updated = TemporaryRouteOverride {
            route: fallback_route,
            expires_at_ms: now_ms.saturating_add(ROUTE_OVERRIDE_TTL_MS),
        };
        self.entries.insert(target_id.to_owned(), updated);
        Some(fallback_route)
    }

    pub fn clear(&mut self, target_id: &str) {
        self.entries.remove(target_id);
    }
}

/// Requested transport route preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutePreference {
    /// Automatic reachability- and throughput-aware ranking.
    Auto,
    /// Require BLE (no fallback to LAN).
    Ble,
    /// Require LAN/Thread/Wi-Fi (no fallback to BLE).
    Lan,
}

impl RoutePreference {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ble" => Self::Ble,
            "lan" => Self::Lan,
            _ => Self::Auto,
        }
    }
}

/// Concrete transport kind chosen by [`evaluate_route_policy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectedRouteKind {
    Ble,
    Lan,
}

impl SelectedRouteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ble => "ble",
            Self::Lan => "lan",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ble" => Some(Self::Ble),
            "lan" => Some(Self::Lan),
            _ => None,
        }
    }
}

/// Fallback heuristic for older firmware without `net=` TXT metadata (`OD-183`):
/// returns `true` for IPv6 ULA (`fd00::/8`) and link-local (`fe80::/10`) hosts,
/// stripping optional surrounding `[...]`.
pub fn is_ipv6_thread_heuristic(host: &str) -> bool {
    let trimmed = host.trim();
    let bytes = trimmed.as_bytes();
    let unbracketed = if bytes.len() >= 2 && bytes[0] == b'[' && bytes[bytes.len() - 1] == b']' {
        &bytes[1..bytes.len() - 1]
    } else {
        bytes
    };
    if unbracketed.len() < 5 || unbracketed[4] != b':' {
        return false;
    }
    let b0 = unbracketed[0].to_ascii_lowercase();
    let b1 = unbracketed[1].to_ascii_lowercase();
    let b2 = unbracketed[2].to_ascii_lowercase();
    let b3 = unbracketed[3].to_ascii_lowercase();
    if b0 != b'f' || !b3.is_ascii_hexdigit() {
        return false;
    }
    // `fd[0-9a-f]{2}:` (ULA fd00::/8)
    if b1 == b'd' && b2.is_ascii_hexdigit() {
        return true;
    }
    // `fe[89ab][0-9a-f]:` (link-local fe80::/10)
    if b1 == b'e' && matches!(b2, b'8' | b'9' | b'a' | b'b') {
        return true;
    }
    false
}

/// Classifies whether a LAN endpoint is a Thread 6LoWPAN link (`OD-183`).
///
/// Explicit `net=thread` / `net=wifi` TXT metadata takes precedence; IPv6 ULA /
/// link-local heuristic is used only when `link_class` is `None`.
pub fn is_thread_link(host: &str, link_class: Option<LanLinkClass>) -> bool {
    match link_class {
        Some(LanLinkClass::Thread) => true,
        Some(LanLinkClass::Wifi) => false,
        None => is_ipv6_thread_heuristic(host),
    }
}

/// Inputs describing a device's known/live BLE and LAN routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutePolicyInput {
    pub ble_configured: bool,
    pub ble_reachable: bool,
    pub ble_rssi: Option<i16>,
    pub lan_configured: bool,
    pub lan_reachable: bool,
    pub lan_in_cooldown: bool,
    pub lan_is_thread: bool,
    /// Optional active temporary user preference (`OD-183`). Honored under
    /// [`RoutePreference::Auto`] while still permitting automatic fallback if
    /// the preferred route fails pre-transfer.
    pub temporary_override: Option<SelectedRouteKind>,
}

/// Unified route availability and selection decision (`OD-183`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutePolicyDecision {
    pub ble_configured: bool,
    pub ble_available: bool,
    pub ble_rssi: Option<i16>,
    pub ble_strong_signal: bool,
    pub lan_configured: bool,
    pub lan_available: bool,
    pub lan_in_cooldown: bool,
    pub lan_is_thread: bool,
    /// Active non-expired temporary user preference (`Some(Ble | Lan)`), or
    /// `None` when in pure `Auto`.
    pub temporary_override: Option<SelectedRouteKind>,
    /// Route `Auto` will pick right now when at least one route is live; `None`
    /// when both routes are currently unavailable.
    pub preferred_auto_route: Option<SelectedRouteKind>,
    /// Route selected for the caller's requested [`RoutePreference`] (including
    /// temporary override or cold-launch fallback order when neither route is
    /// currently heard).
    pub selected_route: Option<SelectedRouteKind>,
}

/// Evaluates availability and route priority from pre-classified inputs.
///
/// Under [`RoutePreference::Auto`], reachable routes follow exact priority:
/// 1. Wi-Fi LAN (`!lan_is_thread`, reachable, not in cooldown)
/// 2. BLE with strong (`>= -75 dBm`) or unmeasured/CDM-present RSSI
/// 3. Thread LAN (`lan_is_thread`, reachable, not in cooldown)
/// 4. BLE with measured weak RSSI (`< -75 dBm`)
///
/// When neither route is currently live, `Auto` falls back in order:
/// non-cooled-down configured LAN -> configured BLE -> cooled-down configured LAN.
pub const fn evaluate_route_policy_classified(
    input: RoutePolicyInput,
    preference: RoutePreference,
) -> RoutePolicyDecision {
    let ble_available = input.ble_configured && input.ble_reachable;
    let ble_rssi = if ble_available { input.ble_rssi } else { None };
    let ble_strong_signal = match ble_rssi {
        Some(rssi) => rssi >= STRONG_BLE_RSSI_THRESHOLD_DBM,
        None => false,
    };
    let ble_beats_thread = ble_available
        && match ble_rssi {
            Some(rssi) => rssi >= STRONG_BLE_RSSI_THRESHOLD_DBM,
            None => true,
        };
    let lan_in_cooldown = input.lan_configured && input.lan_in_cooldown;
    let lan_available = input.lan_configured && input.lan_reachable && !lan_in_cooldown;

    let auto_live = if lan_available && !input.lan_is_thread {
        Some(SelectedRouteKind::Lan)
    } else if ble_beats_thread {
        Some(SelectedRouteKind::Ble)
    } else if lan_available && input.lan_is_thread {
        Some(SelectedRouteKind::Lan)
    } else if ble_available {
        Some(SelectedRouteKind::Ble)
    } else {
        None
    };

    let active_override = match input.temporary_override {
        Some(SelectedRouteKind::Ble) if input.ble_configured => Some(SelectedRouteKind::Ble),
        Some(SelectedRouteKind::Lan) if input.lan_configured => Some(SelectedRouteKind::Lan),
        _ => None,
    };

    let selected_route = match preference {
        RoutePreference::Ble => {
            if input.ble_configured {
                Some(SelectedRouteKind::Ble)
            } else {
                None
            }
        }
        RoutePreference::Lan => {
            if input.lan_configured {
                Some(SelectedRouteKind::Lan)
            } else {
                None
            }
        }
        RoutePreference::Auto => match active_override {
            Some(ov) => Some(ov),
            None => match auto_live {
                Some(live) => Some(live),
                None => {
                    if input.lan_configured && !lan_in_cooldown {
                        Some(SelectedRouteKind::Lan)
                    } else if input.ble_configured {
                        Some(SelectedRouteKind::Ble)
                    } else if input.lan_configured {
                        Some(SelectedRouteKind::Lan)
                    } else {
                        None
                    }
                }
            },
        },
    };

    RoutePolicyDecision {
        ble_configured: input.ble_configured,
        ble_available,
        ble_rssi,
        ble_strong_signal,
        lan_configured: input.lan_configured,
        lan_available,
        lan_in_cooldown,
        lan_is_thread: input.lan_configured && input.lan_is_thread,
        temporary_override: active_override,
        preferred_auto_route: auto_live,
        selected_route,
    }
}

/// Convenience wrapper that classifies `lan_host` + `lan_link_class` before
/// calling [`evaluate_route_policy_classified`].
#[allow(clippy::too_many_arguments)]
pub fn evaluate_route_policy(
    ble_configured: bool,
    ble_reachable: bool,
    ble_rssi: Option<i16>,
    lan_host: Option<&str>,
    lan_link_class: Option<LanLinkClass>,
    lan_reachable: bool,
    lan_in_cooldown: bool,
    temporary_override: Option<SelectedRouteKind>,
    preference: RoutePreference,
) -> RoutePolicyDecision {
    let trimmed_host = lan_host.map(str::trim).filter(|h| !h.is_empty());
    let lan_configured = trimmed_host.is_some();
    let lan_is_thread = trimmed_host.is_some_and(|h| is_thread_link(h, lan_link_class));
    evaluate_route_policy_classified(
        RoutePolicyInput {
            ble_configured,
            ble_reachable,
            ble_rssi,
            lan_configured,
            lan_reachable,
            lan_in_cooldown,
            lan_is_thread,
            temporary_override,
        },
        preference,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_link_classification_prefers_explicit_txt_over_ipv6_heuristic() {
        assert!(is_ipv6_thread_heuristic("fd05:e38:f42b:1::40f2"));
        assert!(is_ipv6_thread_heuristic("[fd00::1]"));
        assert!(is_ipv6_thread_heuristic("fe80::1"));
        assert!(is_ipv6_thread_heuristic("FEBF::1"));
        assert!(!is_ipv6_thread_heuristic("fec0::1"));
        assert!(!is_ipv6_thread_heuristic("2001:db8::1"));
        assert!(!is_ipv6_thread_heuristic("192.168.1.42"));

        assert!(is_thread_link("192.168.1.42", Some(LanLinkClass::Thread)));
        assert!(!is_thread_link("fd05::1", Some(LanLinkClass::Wifi)));
        assert!(is_thread_link("fd05::1", None));
        assert!(!is_thread_link("192.168.1.42", None));
    }

    #[test]
    fn auto_route_ranking_matches_wifi_strong_ble_thread_weak_ble() {
        // 1. Wi-Fi beats strong BLE.
        let d = evaluate_route_policy(
            true,
            true,
            Some(-50),
            Some("192.168.1.50"),
            Some(LanLinkClass::Wifi),
            true,
            false,
            None,
            RoutePreference::Auto,
        );
        assert!(d.ble_available && d.ble_strong_signal && d.lan_available && !d.lan_is_thread);
        assert_eq!(d.preferred_auto_route, Some(SelectedRouteKind::Lan));
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Lan));

        // 2. Strong BLE (-75 dBm boundary) beats Thread.
        let d = evaluate_route_policy(
            true,
            true,
            Some(-75),
            Some("fd05::1"),
            Some(LanLinkClass::Thread),
            true,
            false,
            None,
            RoutePreference::Auto,
        );
        assert!(d.ble_available && d.ble_strong_signal && d.lan_available && d.lan_is_thread);
        assert_eq!(d.preferred_auto_route, Some(SelectedRouteKind::Ble));
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Ble));

        // 2b. Unmeasured / CDM-present BLE (rssi=None) also beats Thread.
        let d = evaluate_route_policy(
            true,
            true,
            None,
            Some("fd05::1"),
            Some(LanLinkClass::Thread),
            true,
            false,
            None,
            RoutePreference::Auto,
        );
        assert!(d.ble_available && !d.ble_strong_signal && d.lan_available && d.lan_is_thread);
        assert_eq!(d.preferred_auto_route, Some(SelectedRouteKind::Ble));
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Ble));

        // 3. Thread beats measured weak BLE (-76 dBm).
        let d = evaluate_route_policy(
            true,
            true,
            Some(-76),
            Some("fd05::1"),
            Some(LanLinkClass::Thread),
            true,
            false,
            None,
            RoutePreference::Auto,
        );
        assert!(d.ble_available && !d.ble_strong_signal && d.lan_available && d.lan_is_thread);
        assert_eq!(d.preferred_auto_route, Some(SelectedRouteKind::Lan));
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Lan));

        // 4. Cooldown suppresses LAN availability -> picks weak BLE.
        let d = evaluate_route_policy(
            true,
            true,
            Some(-85),
            Some("192.168.1.50"),
            Some(LanLinkClass::Wifi),
            true,
            true,
            None,
            RoutePreference::Auto,
        );
        assert!(!d.lan_available && d.lan_in_cooldown && d.ble_available);
        assert_eq!(d.preferred_auto_route, Some(SelectedRouteKind::Ble));
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Ble));

        // 5. Neither heard -> preferred_auto_route is None, cold fallback picks non-cooled LAN.
        let d = evaluate_route_policy(
            true,
            false,
            Some(-50),
            Some("fd05::1"),
            Some(LanLinkClass::Thread),
            false,
            false,
            None,
            RoutePreference::Auto,
        );
        assert!(!d.ble_available && d.ble_rssi.is_none() && !d.lan_available);
        assert_eq!(d.preferred_auto_route, None);
        assert_eq!(d.selected_route, Some(SelectedRouteKind::Lan));
    }

    #[test]
    fn temporary_override_expires_after_ttl_and_updates_on_fallback() {
        let mut table = RouteOverrideTable::new();
        let t0 = 1_000u64;
        assert_eq!(
            table.toggle("AA:BB".into(), SelectedRouteKind::Lan, t0),
            Some(SelectedRouteKind::Lan)
        );
        assert_eq!(table.active_at("AA:BB", t0), Some(SelectedRouteKind::Lan));
        assert_eq!(
            table.active_at("AA:BB", t0 + ROUTE_OVERRIDE_TTL_MS - 1),
            Some(SelectedRouteKind::Lan)
        );
        assert_eq!(table.active_at("AA:BB", t0 + ROUTE_OVERRIDE_TTL_MS), None);

        // After expiry, tapping LAN activates again, then fallback shifts it to BLE.
        let t1 = t0 + ROUTE_OVERRIDE_TTL_MS;
        assert_eq!(
            table.toggle("AA:BB".into(), SelectedRouteKind::Lan, t1),
            Some(SelectedRouteKind::Lan)
        );
        assert_eq!(
            table.on_route_fallback("AA:BB", SelectedRouteKind::Ble, t1 + 5_000),
            Some(SelectedRouteKind::Ble)
        );
        assert_eq!(
            table.active_at("AA:BB", t1 + 5_000),
            Some(SelectedRouteKind::Ble)
        );
        // Tapping BLE again clears back to Auto.
        assert_eq!(
            table.toggle("AA:BB".into(), SelectedRouteKind::Ble, t1 + 6_000),
            None
        );
        // Fallback when already in Auto leaves it in Auto.
        assert_eq!(
            table.on_route_fallback("AA:BB", SelectedRouteKind::Ble, t1 + 7_000),
            None
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    const PINNED_STRONG_BLE_DBM: i16 = -75;

    #[kani::proof]
    fn proof_route_policy_priority_strict_overrides_and_cooldown() {
        let ble_configured: bool = kani::any();
        let ble_reachable: bool = kani::any();
        let ble_rssi: Option<i16> = kani::any();
        let lan_configured: bool = kani::any();
        let lan_reachable: bool = kani::any();
        let lan_in_cooldown: bool = kani::any();
        let lan_is_thread: bool = kani::any();
        let pref_tag: u8 = kani::any();
        kani::assume(pref_tag <= 2);
        let preference = match pref_tag {
            0 => RoutePreference::Auto,
            1 => RoutePreference::Ble,
            _ => RoutePreference::Lan,
        };

        let ov_tag: u8 = kani::any();
        kani::assume(ov_tag <= 2);
        let temporary_override = match ov_tag {
            0 => None,
            1 => Some(SelectedRouteKind::Ble),
            _ => Some(SelectedRouteKind::Lan),
        };

        let input = RoutePolicyInput {
            ble_configured,
            ble_reachable,
            ble_rssi,
            lan_configured,
            lan_reachable,
            lan_in_cooldown,
            lan_is_thread,
            temporary_override,
        };
        let d = evaluate_route_policy_classified(input, preference);

        let exp_override = match temporary_override {
            Some(SelectedRouteKind::Ble) if ble_configured => Some(SelectedRouteKind::Ble),
            Some(SelectedRouteKind::Lan) if lan_configured => Some(SelectedRouteKind::Lan),
            _ => None,
        };
        assert!(d.temporary_override == exp_override);

        let exp_ble_avail = ble_configured && ble_reachable;
        let exp_ble_strong = match ble_rssi {
            Some(r) => exp_ble_avail && r >= PINNED_STRONG_BLE_DBM,
            None => false,
        };
        let exp_ble_beats_thread = exp_ble_avail
            && match ble_rssi {
                Some(r) => r >= PINNED_STRONG_BLE_DBM,
                None => true,
            };
        let exp_lan_avail = lan_configured && lan_reachable && !lan_in_cooldown;

        assert!(d.ble_available == exp_ble_avail);
        assert!(d.ble_strong_signal == exp_ble_strong);
        assert!(d.lan_available == exp_lan_avail);
        if !exp_ble_avail {
            assert!(d.ble_rssi.is_none());
        }

        // Strict preference invariants.
        if matches!(preference, RoutePreference::Ble) {
            assert!(d.selected_route.is_some() == ble_configured);
            if let Some(kind) = d.selected_route {
                assert!(matches!(kind, SelectedRouteKind::Ble));
            }
        } else if matches!(preference, RoutePreference::Lan) {
            assert!(d.selected_route.is_some() == lan_configured);
            if let Some(kind) = d.selected_route {
                assert!(matches!(kind, SelectedRouteKind::Lan));
            }
        } else {
            // Auto live priority: Wi-Fi > Strong/Unmeasured BLE > Thread > Weak BLE.
            if exp_lan_avail && !lan_is_thread {
                assert!(matches!(
                    d.preferred_auto_route,
                    Some(SelectedRouteKind::Lan)
                ));
            } else if exp_ble_beats_thread {
                assert!(matches!(
                    d.preferred_auto_route,
                    Some(SelectedRouteKind::Ble)
                ));
            } else if exp_lan_avail && lan_is_thread {
                assert!(matches!(
                    d.preferred_auto_route,
                    Some(SelectedRouteKind::Lan)
                ));
            } else if exp_ble_avail {
                assert!(matches!(
                    d.preferred_auto_route,
                    Some(SelectedRouteKind::Ble)
                ));
            } else {
                assert!(d.preferred_auto_route.is_none());
            }
            // Temporary override wins selected_route when configured under Auto;
            // otherwise selected_route matches preferred_auto_route or cold fallback.
            if let Some(ov) = exp_override {
                assert!(d.selected_route == Some(ov));
            } else if let Some(live) = d.preferred_auto_route {
                assert!(d.selected_route == Some(live));
            } else {
                assert!(d.selected_route.is_some() == (ble_configured || lan_configured));
            }
        }

        kani::cover!(
            matches!(preference, RoutePreference::Auto)
                && exp_lan_avail
                && !lan_is_thread
                && exp_ble_strong,
            "Wi-Fi LAN beats strong BLE"
        );
        kani::cover!(
            matches!(preference, RoutePreference::Auto)
                && exp_lan_avail
                && lan_is_thread
                && exp_ble_strong,
            "Strong BLE beats Thread LAN"
        );
        kani::cover!(
            matches!(preference, RoutePreference::Auto)
                && exp_lan_avail
                && lan_is_thread
                && exp_ble_avail
                && ble_rssi.is_none(),
            "Unmeasured/CDM-present BLE beats Thread LAN"
        );
        kani::cover!(
            matches!(preference, RoutePreference::Auto)
                && exp_lan_avail
                && lan_is_thread
                && exp_ble_avail
                && !exp_ble_beats_thread,
            "Thread LAN beats measured weak BLE"
        );
        kani::cover!(
            matches!(preference, RoutePreference::Auto)
                && lan_configured
                && lan_reachable
                && lan_in_cooldown
                && exp_ble_avail
                && !exp_ble_beats_thread,
            "Cooldown demotes LAN below weak BLE"
        );
        kani::cover!(
            matches!(preference, RoutePreference::Lan) && !lan_configured,
            "Strict LAN rejects unconfigured LAN"
        );
    }
}
