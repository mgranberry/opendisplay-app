//! Allocation-free scheduler and budget guard for piggybacking short periodic
//! or deferred work onto an existing quiet wake, delegated directly to [`miser::wake_hooks`].

#[cfg(target_has_atomic = "32")]
pub use miser::wake_hooks::AtomicWakeQueue;
pub use miser::wake_hooks::{
    required_headroom_for_budget, HookList, HookOutcome, HookSpec, HookStats, WakePhase, WakePlan,
    WakeQueue, WakeScheduler, MAX_AGED_PRIORITY,
};
