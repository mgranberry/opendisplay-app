//! Pure, clock-injected mirror policy, rule, claim, checkpoint, and wake-plan
//! transition engine (`OD-145`).
//!
//! Zero filesystem I/O, zero wall-clock reads, and zero Android/Flutter
//! dependencies. All scheduling and authorization decisions live here so
//! foreground Flutter, headless Android background runs, and Kotlin wake
//! projection share one single source of truth.

mod claims;
mod events;
mod policy;
mod types;
mod wakeup;

pub use types::{
    CommittedMirrorDocument, DemandInboxEntry, MirrorBoardRecord, MirrorClaim, MirrorError,
    MirrorPolicy, MirrorPrivacy, MirrorRule, MirrorRuleKind, MirrorRuleUpsert, MirrorState,
    WakeupPlan, WatchRegion, DEFAULT_CLAIM_TTL_MS, MIRROR_SCHEMA_VERSION,
};

#[cfg(test)]
mod tests;
