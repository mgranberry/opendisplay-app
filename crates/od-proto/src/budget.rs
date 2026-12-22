//! Checked, `no_std` frame capacity arithmetic shared across CLI, host, and
//! transport adapters (`OD-165`).
//!
//! Keeps wire frame capacity, plaintext record capacity, and usable command
//! payload capacity as distinct newtypes so a route ceiling cannot be confused
//! with usable payload space, and rejects underflow/overflow/below-minimum
//! budgets instead of silently clamping upward (e.g. `20 - 16 = 4` must never
//! be floored back to `20`).

use crate::generated::wire_constants as wire;

/// Maximum wire bytes accepted by a transport route (including any record
/// protection overhead, command header, and trailer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WireCapacity(pub usize);

/// Maximum plaintext bytes available after subtracting record protection overhead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlaintextCapacity(pub usize);

/// Maximum usable payload bytes available after subtracting record protection
/// overhead, command header, and trailing fields (e.g. CRC/MIC).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PayloadCapacity(pub usize);

/// Named record-protection overhead presets sourced from the protocol schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectionOverhead {
    Plain,
    Sec2H2d,
    Sec2D2h,
    Custom(usize),
}

impl ProtectionOverhead {
    #[inline]
    pub const fn bytes(self) -> usize {
        match self {
            Self::Plain => 0,
            Self::Sec2H2d => wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize,
            Self::Sec2D2h => wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize,
            Self::Custom(n) => n,
        }
    }
}

/// Typed rejection returned by [`FrameBudget::compute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetError {
    /// Overhead + header + trailer overflowed `usize`.
    Overflow,
    /// Available wire bytes cannot fit overhead + header + trailer.
    Underflow,
    /// Usable payload bytes are strictly smaller than the required minimum.
    BelowMinimum { available: usize, minimum: usize },
}

/// Validated, immutable frame capacity breakdown.
///
/// Fields are private so callers can obtain a [`FrameBudget`] only through
/// [`FrameBudget::compute`].
///
/// ```
/// use od_proto::budget::{FrameBudget, PayloadCapacity, ProtectionOverhead, WireCapacity};
///
/// fn needs_payload(cap: PayloadCapacity) -> usize {
///     cap.0
/// }
///
/// let budget = FrameBudget::compute(
///     WireCapacity(244),
///     None,
///     ProtectionOverhead::Plain.bytes(),
///     2,
///     0,
///     1,
/// ).unwrap();
/// assert_eq!(needs_payload(budget.payload()), 242);
/// ```
///
/// ```compile_fail
/// use od_proto::budget::{PayloadCapacity, WireCapacity};
///
/// fn needs_payload(cap: PayloadCapacity) -> usize {
///     cap.0
/// }
///
/// let _ = needs_payload(WireCapacity(244)); // wrong unit type
/// ```
///
/// ```compile_fail
/// use od_proto::budget::{FrameBudget, PayloadCapacity, PlaintextCapacity, WireCapacity};
///
/// let _forged = FrameBudget {
///     wire: WireCapacity(244),
///     plaintext: PlaintextCapacity(244),
///     payload: PayloadCapacity(244),
/// }; // private fields
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameBudget {
    wire: WireCapacity,
    plaintext: PlaintextCapacity,
    payload: PayloadCapacity,
}

impl FrameBudget {
    /// Computes a checked frame budget against `route_wire` (and optional
    /// `negotiated_cap`). Never clamps upward on underflow.
    pub const fn compute(
        route_wire: WireCapacity,
        negotiated_cap: Option<WireCapacity>,
        protection_overhead: usize,
        command_header: usize,
        trailer: usize,
        min_payload: usize,
    ) -> Result<Self, BudgetError> {
        let effective_wire = match negotiated_cap {
            Some(cap) if cap.0 < route_wire.0 => cap.0,
            _ => route_wire.0,
        };
        let Some(plaintext) = effective_wire.checked_sub(protection_overhead) else {
            return Err(BudgetError::Underflow);
        };
        let Some(framing) = command_header.checked_add(trailer) else {
            return Err(BudgetError::Overflow);
        };
        let Some(fixed) = protection_overhead.checked_add(framing) else {
            return Err(BudgetError::Overflow);
        };
        let Some(payload) = effective_wire.checked_sub(fixed) else {
            return Err(BudgetError::Underflow);
        };
        if payload < min_payload {
            return Err(BudgetError::BelowMinimum {
                available: payload,
                minimum: min_payload,
            });
        }
        Ok(Self {
            wire: WireCapacity(effective_wire),
            plaintext: PlaintextCapacity(plaintext),
            payload: PayloadCapacity(payload),
        })
    }

    #[inline]
    pub const fn wire(self) -> WireCapacity {
        self.wire
    }

    #[inline]
    pub const fn plaintext(self) -> PlaintextCapacity {
        self.plaintext
    }

    #[inline]
    pub const fn payload(self) -> PayloadCapacity {
        self.payload
    }
}

/// Checked helper computing usable plaintext bytes after subtracting record
/// protection overhead, rejecting routes smaller than `min_plaintext` instead
/// of silently flooring upward.
#[inline]
pub const fn effective_plaintext_budget(
    raw_max_payload: usize,
    protection_overhead: usize,
    min_plaintext: usize,
) -> Result<PlaintextCapacity, BudgetError> {
    match FrameBudget::compute(
        WireCapacity(raw_max_payload),
        None,
        protection_overhead,
        0,
        0,
        min_plaintext,
    ) {
        Ok(b) => Ok(b.plaintext()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_minus_sixteen_rejects_min_twenty_instead_of_clamping_up() {
        // The exact OD-165 counterexample: 20 B wire - 16 B SEC2 overhead = 4 B.
        // Old code computed `.saturating_sub(16).max(20) == 20`.
        assert_eq!(
            effective_plaintext_budget(20, 16, 20),
            Err(BudgetError::BelowMinimum {
                available: 4,
                minimum: 20,
            })
        );
        // When minimum is 4, it succeeds with exact 4 B.
        assert_eq!(
            effective_plaintext_budget(20, 16, 4),
            Ok(PlaintextCapacity(4))
        );
        // One byte short of minimum 4 fails cleanly.
        assert_eq!(
            effective_plaintext_budget(19, 16, 4),
            Err(BudgetError::BelowMinimum {
                available: 3,
                minimum: 4,
            })
        );
    }

    #[test]
    fn covers_exact_fit_one_short_244_lan_and_overflow() {
        // Standard BLE 244 B plaintext with 2 B header + 0 B trailer.
        let b = FrameBudget::compute(WireCapacity(244), None, 0, 2, 0, 1).unwrap();
        assert_eq!(b.wire(), WireCapacity(244));
        assert_eq!(b.plaintext(), PlaintextCapacity(244));
        assert_eq!(b.payload(), PayloadCapacity(242));

        // Larger LAN frame (1024 B) capped by negotiated 600 B limit with SEC2 H2D overhead.
        let h2d = ProtectionOverhead::Sec2H2d.bytes();
        let lan = FrameBudget::compute(WireCapacity(1024), Some(WireCapacity(600)), h2d, 4, 2, 1)
            .unwrap();
        assert_eq!(lan.wire(), WireCapacity(600));
        assert_eq!(lan.plaintext(), PlaintextCapacity(600 - h2d));
        assert_eq!(lan.payload(), PayloadCapacity(600 - h2d - 6));

        // Exact-fit zero payload when min_payload = 0.
        let zero = FrameBudget::compute(WireCapacity(10), None, 4, 4, 2, 0).unwrap();
        assert_eq!(zero.payload(), PayloadCapacity(0));

        // One byte short underflows cleanly.
        assert_eq!(
            FrameBudget::compute(WireCapacity(9), None, 4, 4, 2, 0),
            Err(BudgetError::Underflow)
        );

        // Overflowing header + trailer is rejected cleanly.
        assert_eq!(
            FrameBudget::compute(WireCapacity(244), None, 0, usize::MAX, 1, 0),
            Err(BudgetError::Overflow)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves capacity conservation against a wider independent `u128` oracle:
    /// whenever `FrameBudget::compute` succeeds, `overhead + header + trailer + payload <= min(route, negotiated)`,
    /// `payload` is maximal, and `payload >= min_payload`.
    #[kani::proof]
    fn proof_frame_budget_capacity_conservation_and_bounds() {
        let route_wire: usize = kani::any();
        let has_cap: bool = kani::any();
        let neg_cap: usize = kani::any();
        let overhead: usize = kani::any();
        let header: usize = kani::any();
        let trailer: usize = kani::any();
        let min_payload: usize = kani::any();

        let negotiated = has_cap.then_some(WireCapacity(neg_cap));
        let eff_wire = match negotiated {
            Some(c) if c.0 < route_wire => c.0 as u128,
            _ => route_wire as u128,
        };
        let fixed_wide = (overhead as u128) + (header as u128) + (trailer as u128);

        let res = FrameBudget::compute(
            WireCapacity(route_wire),
            negotiated,
            overhead,
            header,
            trailer,
            min_payload,
        );

        match res {
            Ok(b) => {
                assert!((b.wire().0 as u128) == eff_wire);
                assert!(fixed_wide <= eff_wire);
                assert!((b.plaintext().0 as u128) == eff_wire - (overhead as u128));
                assert!((b.payload().0 as u128) == eff_wire - fixed_wide);
                assert!(b.payload().0 >= min_payload);
            }
            Err(BudgetError::Overflow) => {
                assert!(fixed_wide > (usize::MAX as u128));
            }
            Err(BudgetError::Underflow) => {
                assert!(fixed_wide > eff_wire);
            }
            Err(BudgetError::BelowMinimum { available, minimum }) => {
                assert!(minimum == min_payload);
                assert!(fixed_wide <= eff_wire);
                assert!((available as u128) == eff_wire - fixed_wide);
                assert!(available < min_payload);
            }
        }
    }
}
