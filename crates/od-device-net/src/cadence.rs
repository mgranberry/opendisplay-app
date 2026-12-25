//! Two-stage adaptive radio poll cadence and high-energy wakelock trait
//! (`OD-137`), re-exported from [`miser::cadence`].
//!
//! The single source of truth (and its Kani proof
//! `proof_radio_cadence_transitions`) lives in `miser::cadence` so both
//! `od-device-net` and `meshanthrope` share identical state transitions.

pub use miser::cadence::{
    RadioCadence, RadioCadenceConfig, RadioCadenceState, RadioEnergyController,
};
