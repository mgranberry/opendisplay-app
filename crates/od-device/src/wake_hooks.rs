//! Allocation-free scheduler and budget guard for piggybacking short periodic
//! or deferred work onto an existing quiet wake (such as an ADC button-ladder
//! poll), avoiding extra sleep-exit/entry cycles.
//!
//! Two phases are supported per wake:
//! - [`WakePhase::Overlap`]: non-blocking hardware work started *before* the
//!   mandatory wake workload (e.g., TIMG0 RC calibration or an I2C transfer
//!   started before ADC1 ladders) and harvested *after* it finishes.
//! - [`WakePhase::PostWake`]: short work executed sequentially *after* the
//!   mandatory workload while the CPU is already awake (e.g., WDT feed,
//!   battery ADC, temperature sensor, or handling completed async results).
//!
//! `PostWake` hooks are packed greedily in descending [`HookSpec::priority`]
//! order (round-robin within equal priority) until either the per-wake budget
//! or the remaining BLE guard headroom (minus safety margin) is reached.

/// Compact 32-slot bitmask queue for deferring hook IDs (`id < 32`) to the
/// next quiet wake without allocating. Wrap in a critical-section mutex when
/// sharing across tasks or ISRs on targets without atomic RMW (such as
/// `riscv32imc`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WakeQueue {
    pending: u32,
}

impl WakeQueue {
    pub const fn new() -> Self {
        Self { pending: 0 }
    }

    /// Queue `id` (must be `< 32`) for the next eligible wake. Returns `false`
    /// if `id >= 32`.
    pub fn enqueue(&mut self, id: u8) -> bool {
        if id >= 32 {
            return false;
        }
        self.pending |= 1u32 << id;
        true
    }

    /// Take all pending hook IDs as a bitmask and clear the queue.
    pub fn take_mask(&mut self) -> u32 {
        core::mem::replace(&mut self.pending, 0)
    }

    pub fn is_empty(&self) -> bool {
        self.pending == 0
    }
}

/// Phase within a single quiet wake cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakePhase {
    /// Started before the mandatory wake work and completed after it.
    Overlap,
    /// Run sequentially after the mandatory wake work while still awake.
    PostWake,
}

/// Static configuration for a registered wake hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookSpec {
    /// Caller-chosen identifier (for example, a board-specific enum cast to `u8`).
    pub id: u8,
    /// Scheduling priority (higher runs first; `255` = highest, `0` = lowest).
    pub priority: u8,
    /// Phase in which the hook should run.
    pub phase: WakePhase,
    /// Periodic cadence in milliseconds. `0` means one-shot / manually queued only.
    pub interval_ms: u32,
    /// Declared soft execution-time budget in microseconds.
    pub budget_us: u32,
    /// Minimum remaining time before the next BLE wake (in microseconds) required
    /// to launch this hook. `0` marks the hook as exempt from BLE headroom deferral
    /// (for example, a watchdog feed).
    pub min_ble_headroom_us: u32,
    /// Maximum consecutive budget overruns before the hook is automatically
    /// suspended. `0` disables automatic suspension (overruns are still counted).
    pub max_overruns: u8,
}

/// Outcome reported by the caller after executing a hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HookOutcome {
    /// Hook has not completed yet.
    #[default]
    None,
    /// Hook completed and produced a result (or performed its action).
    Completed,
    /// Hardware operation was not ready yet; keep the hook eligible to retry.
    Deferred,
    /// Hook encountered an error (e.g., I2C NACK or sensor fault).
    Error,
}

/// Optional synchronous callback for self-contained hooks that do not need
/// exclusive async access to board peripherals (e.g., housekeeping or flag
/// checks). Async/peripheral-owning hooks register with [`WakeScheduler::register`]
/// and dispatch by `spec.id`.
pub type HookCallback = fn() -> HookOutcome;

/// Runtime timing and bounds-check telemetry for a single hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HookStats {
    pub runs: u32,
    pub errors: u16,
    pub deferred: u16,
    pub skipped_headroom: u16,
    pub overruns: u16,
    pub consecutive_overruns: u8,
    pub last_us: u32,
    pub max_us: u32,
    pub last_outcome: HookOutcome,
    pub suspended: bool,
}

/// Summary returned by [`WakeScheduler::record_completion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionReport {
    pub over_budget: bool,
    pub overrun_us: u32,
    pub suspended: bool,
}

/// Bounded list of hook IDs selected for one phase of a wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookList<const N: usize> {
    ids: [u8; N],
    len: u8,
}

impl<const N: usize> HookList<N> {
    const fn empty() -> Self {
        Self {
            ids: [0; N],
            len: 0,
        }
    }

    fn push(&mut self, id: u8) {
        let idx = usize::from(self.len);
        if idx < N && self.len < u8::MAX {
            self.ids[idx] = id;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.ids[..usize::from(self.len)]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn contains(&self, id: u8) -> bool {
        self.as_slice().contains(&id)
    }
}

/// Hooks selected to run during the current quiet wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakePlan<const N: usize> {
    pub overlap: HookList<N>,
    pub post_wake: HookList<N>,
    pub planned_post_wake_us: u32,
}

/// Maximum effective priority reachable via aging (`254`), reserving `255`
/// exclusively for un-preemptible critical hooks (such as watchdog feeds).
const MAX_AGED_PRIORITY: u8 = u8::MAX - 1;

#[derive(Clone, Copy, Debug)]
struct Slot {
    spec: HookSpec,
    callback: Option<HookCallback>,
    stats: HookStats,
    last_run_ms: u32,
    age: u8,
    has_run: bool,
    queued: bool,
}

impl Slot {
    fn effective_priority(&self) -> u8 {
        if self.spec.priority == u8::MAX {
            u8::MAX
        } else {
            self.spec
                .priority
                .saturating_add(self.age)
                .min(MAX_AGED_PRIORITY)
        }
    }
}

/// Fixed-capacity, allocation-free piggyback hook scheduler.
///
/// Slots are kept sorted by descending [`HookSpec::priority`] on registration so
/// [`WakeScheduler::plan_wake`] runs in a single `O(N)` pass with zero scratch
/// memory.
pub struct WakeScheduler<const N: usize> {
    slots: [Option<Slot>; N],
    len: usize,
    wake_budget_us: u32,
    ble_safety_margin_us: u32,
}

impl<const N: usize> WakeScheduler<N> {
    /// Create an empty scheduler.
    ///
    /// - `wake_budget_us`: soft ceiling on total `PostWake` hook budget packed
    ///   into a single wake (`0` = unlimited, bounded only by BLE headroom).
    /// - `ble_safety_margin_us`: safety buffer subtracted from `ble_headroom_us`
    ///   so packed hooks stop before intruding into the BLE guard.
    pub const fn new(wake_budget_us: u32, ble_safety_margin_us: u32) -> Self {
        assert!(
            N <= u8::MAX as usize,
            "WakeScheduler capacity must fit in u8"
        );
        Self {
            slots: [None; N],
            len: 0,
            wake_budget_us,
            ble_safety_margin_us,
        }
    }

    /// Register a hook in descending priority order. Returns `false` if the
    /// scheduler is full or `spec.id` is already registered.
    pub fn register(&mut self, spec: HookSpec) -> bool {
        self.insert(spec, None)
    }

    /// Register a hook with a synchronous [`HookCallback`] in descending
    /// priority order. Returns `false` if the scheduler is full or `spec.id`
    /// is already registered.
    pub fn register_callback(&mut self, spec: HookSpec, callback: HookCallback) -> bool {
        self.insert(spec, Some(callback))
    }

    fn insert(&mut self, spec: HookSpec, callback: Option<HookCallback>) -> bool {
        if self.len >= N || self.find_index(spec.id).is_some() {
            return false;
        }
        let mut insert_at = self.len;
        while insert_at > 0 {
            let prev_prio = self.slots[insert_at - 1].map_or(0, |s| s.effective_priority());
            if prev_prio >= spec.priority {
                break;
            }
            self.slots[insert_at] = self.slots[insert_at - 1];
            insert_at -= 1;
        }
        self.slots[insert_at] = Some(Slot {
            spec,
            callback,
            stats: HookStats::default(),
            last_run_ms: 0,
            age: 0,
            has_run: false,
            queued: false,
        });
        self.len += 1;
        true
    }

    /// Remove a registered hook, preserving descending priority order and
    /// freeing its slot for reuse. Returns `false` if `id` is not registered.
    pub fn unregister(&mut self, id: u8) -> bool {
        let Some(idx) = self.find_index(id) else {
            return false;
        };
        for i in idx..self.len - 1 {
            self.slots[i] = self.slots[i + 1];
        }
        self.len -= 1;
        self.slots[self.len] = None;
        true
    }

    /// Return the registered synchronous callback for `id`, if any.
    pub fn callback(&self, id: u8) -> Option<HookCallback> {
        let idx = self.find_index(id)?;
        self.slots[idx]?.callback
    }

    /// Whether `id` is exempt from BLE headroom deferral (`min_ble_headroom_us == 0`).
    pub fn is_exempt(&self, id: u8) -> bool {
        self.find_index(id)
            .and_then(|idx| self.slots[idx])
            .is_some_and(|s| s.spec.min_ble_headroom_us == 0)
    }

    /// Minimum BLE guard headroom (in microseconds) required to launch `id`
    /// without intruding into `ble_safety_margin_us`. Returns `0` for exempt
    /// (`min_ble_headroom_us == 0`) or unknown hooks.
    pub fn required_headroom_us(&self, id: u8) -> u32 {
        let Some(slot) = self.find_index(id).and_then(|idx| self.slots[idx]) else {
            return 0;
        };
        if slot.spec.min_ble_headroom_us == 0 {
            return 0;
        }
        slot.spec.min_ble_headroom_us.max(
            slot.spec
                .budget_us
                .saturating_add(self.ble_safety_margin_us),
        )
    }

    /// Record a mid-wake headroom skip (for example, when a live BLE headroom
    /// re-check defers a remaining planned hook) and age its priority if it
    /// is strictly due at `now_ms`.
    pub fn record_headroom_skip(&mut self, id: u8, now_ms: u32) {
        let Some(idx) = self.find_index(id) else {
            return;
        };
        if let Some(slot) = self.slots[idx].as_mut() {
            if is_due(slot, now_ms, 0) {
                slot.stats.skipped_headroom = slot.stats.skipped_headroom.saturating_add(1);
                slot.age = slot.age.saturating_add(1);
                self.bubble_up(idx);
            }
        }
    }

    /// Queue a registered hook to run on the next eligible wake (works for both
    /// one-shot `interval_ms == 0` hooks and periodic hooks).
    pub fn enqueue(&mut self, id: u8) -> bool {
        let Some(idx) = self.find_index(id) else {
            return false;
        };
        if let Some(slot) = self.slots[idx].as_mut() {
            slot.queued = true;
            return true;
        }
        false
    }

    /// Cancel a pending queued request for `id` and reset any accumulated
    /// priority aging. Returns `false` if `id` is not registered.
    pub fn cancel(&mut self, id: u8) -> bool {
        let Some(idx) = self.find_index(id) else {
            return false;
        };
        let mut reset_age = false;
        if let Some(slot) = self.slots[idx].as_mut() {
            slot.queued = false;
            if slot.age > 0 {
                slot.age = 0;
                reset_age = true;
            }
        }
        if reset_age {
            self.bubble_down(idx);
        }
        true
    }

    /// Drain all pending hook IDs from a [`WakeQueue`] into this scheduler.
    pub fn drain_queue(&mut self, queue: &mut WakeQueue) {
        let mut mask = queue.take_mask();
        while mask != 0 {
            let id = mask.trailing_zeros() as u8;
            let _ = self.enqueue(id);
            mask &= mask - 1;
        }
    }

    /// Clear a hook's suspended state and consecutive-overrun counter.
    pub fn resume(&mut self, id: u8) -> bool {
        let Some(idx) = self.find_index(id) else {
            return false;
        };
        if let Some(slot) = self.slots[idx].as_mut() {
            slot.stats.suspended = false;
            slot.stats.consecutive_overruns = 0;
            return true;
        }
        false
    }

    /// Select which hooks should run on the current wake.
    ///
    /// `ble_headroom_us` is the remaining time before the next BLE wake deadline
    /// (`None` if unknown or BLE is inactive, in which case headroom checks pass).
    pub fn plan_wake(&mut self, now_ms: u32, ble_headroom_us: Option<u32>) -> WakePlan<N> {
        self.plan_internal(now_ms, ble_headroom_us, 0)
    }

    /// Opportunistically harvest hooks while the CPU is already awake for
    /// another reason (e.g., BLE disconnect or EPD refresh), pulling in any
    /// periodic hook due within `early_window_ms` as well as due/queued hooks.
    pub fn plan_opportunistic(
        &mut self,
        now_ms: u32,
        ble_headroom_us: Option<u32>,
        early_window_ms: u32,
    ) -> WakePlan<N> {
        self.plan_internal(now_ms, ble_headroom_us, early_window_ms)
    }

    fn plan_internal(
        &mut self,
        now_ms: u32,
        ble_headroom_us: Option<u32>,
        early_window_ms: u32,
    ) -> WakePlan<N> {
        let mut plan = WakePlan {
            overlap: HookList::empty(),
            post_wake: HookList::empty(),
            planned_post_wake_us: 0,
        };
        if self.len == 0 {
            return plan;
        }

        let avail_us = match ble_headroom_us {
            Some(headroom) => {
                let ble_safe = headroom.saturating_sub(self.ble_safety_margin_us);
                if self.wake_budget_us > 0 {
                    ble_safe.min(self.wake_budget_us)
                } else {
                    ble_safe
                }
            }
            None => {
                if self.wake_budget_us > 0 {
                    self.wake_budget_us
                } else {
                    u32::MAX
                }
            }
        };

        // Single O(N) pass over slots (sorted by descending effective priority).
        // When a due hook is skipped for headroom/budget, its `age` increments
        // and it bubbles upward (touching only already-visited indices <= idx),
        // providing both equal-priority round-robin and cross-priority fairness.
        for idx in 0..self.len {
            let Some(slot) = self.slots[idx].as_mut() else {
                continue;
            };
            if !is_due(slot, now_ms, early_window_ms) {
                continue;
            }
            let strictly_due = is_due(slot, now_ms, 0);
            match slot.spec.phase {
                WakePhase::Overlap => {
                    if !has_headroom(slot.spec, ble_headroom_us) {
                        if strictly_due {
                            slot.stats.skipped_headroom =
                                slot.stats.skipped_headroom.saturating_add(1);
                            slot.age = slot.age.saturating_add(1);
                            self.bubble_up(idx);
                        }
                        continue;
                    }
                    plan.overlap.push(slot.spec.id);
                }
                WakePhase::PostWake => {
                    let exempt = slot.spec.min_ble_headroom_us == 0;
                    let fits = exempt
                        || (has_headroom(slot.spec, ble_headroom_us)
                            && plan
                                .planned_post_wake_us
                                .saturating_add(slot.spec.budget_us)
                                <= avail_us);
                    if !fits {
                        if strictly_due {
                            slot.stats.skipped_headroom =
                                slot.stats.skipped_headroom.saturating_add(1);
                            slot.age = slot.age.saturating_add(1);
                            self.bubble_up(idx);
                        }
                        continue;
                    }
                    plan.post_wake.push(slot.spec.id);
                    plan.planned_post_wake_us = plan
                        .planned_post_wake_us
                        .saturating_add(slot.spec.budget_us);
                }
            }
        }

        plan
    }

    /// Record execution time and outcome for a hook that ran in this wake.
    pub fn record_completion(
        &mut self,
        id: u8,
        now_ms: u32,
        elapsed_us: u32,
        outcome: HookOutcome,
    ) -> Option<CompletionReport> {
        let idx = self.find_index(id)?;
        let slot = self.slots[idx].as_mut()?;

        slot.stats.runs = slot.stats.runs.saturating_add(1);
        slot.stats.last_us = elapsed_us;
        slot.stats.max_us = slot.stats.max_us.max(elapsed_us);
        slot.stats.last_outcome = outcome;

        let mut reset_age = false;
        match outcome {
            HookOutcome::Completed => {
                slot.last_run_ms = now_ms;
                slot.has_run = true;
                slot.queued = false;
                if slot.age > 0 {
                    slot.age = 0;
                    reset_age = true;
                }
            }
            HookOutcome::Deferred => {
                slot.stats.deferred = slot.stats.deferred.saturating_add(1);
            }
            HookOutcome::Error => {
                slot.stats.errors = slot.stats.errors.saturating_add(1);
                slot.last_run_ms = now_ms;
                slot.has_run = true;
                slot.queued = false;
                if slot.age > 0 {
                    slot.age = 0;
                    reset_age = true;
                }
            }
            HookOutcome::None => {}
        }

        let (over_budget, overrun_us) = if slot.spec.budget_us > 0 {
            let over = elapsed_us.saturating_sub(slot.spec.budget_us);
            (over > 0, over)
        } else {
            (false, 0)
        };
        if over_budget {
            slot.stats.overruns = slot.stats.overruns.saturating_add(1);
            slot.stats.consecutive_overruns = slot.stats.consecutive_overruns.saturating_add(1);
            if slot.spec.max_overruns > 0
                && slot.stats.consecutive_overruns >= slot.spec.max_overruns
            {
                slot.stats.suspended = true;
            }
        } else {
            slot.stats.consecutive_overruns = 0;
        }

        let report = CompletionReport {
            over_budget,
            overrun_us,
            suspended: slot.stats.suspended,
        };
        if reset_age {
            self.bubble_down(idx);
        }
        Some(report)
    }

    fn bubble_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let cur = self.slots[idx].map_or(0, |s| s.effective_priority());
            let prev = self.slots[idx - 1].map_or(0, |s| s.effective_priority());
            if cur <= prev {
                break;
            }
            self.slots.swap(idx, idx - 1);
            idx -= 1;
        }
    }

    fn bubble_down(&mut self, mut idx: usize) {
        while idx + 1 < self.len {
            let cur = self.slots[idx].map_or(0, |s| s.effective_priority());
            let next = self.slots[idx + 1].map_or(0, |s| s.effective_priority());
            if cur >= next {
                break;
            }
            self.slots.swap(idx, idx + 1);
            idx += 1;
        }
    }

    /// Read telemetry for a registered hook.
    pub fn stats(&self, id: u8) -> Option<HookStats> {
        let idx = self.find_index(id)?;
        self.slots[idx].map(|s| s.stats)
    }

    fn find_index(&self, id: u8) -> Option<usize> {
        (0..self.len).find(|&i| self.slots[i].is_some_and(|s| s.spec.id == id))
    }
}

fn is_due(slot: &Slot, now_ms: u32, early_window_ms: u32) -> bool {
    if slot.stats.suspended {
        return false;
    }
    if slot.queued {
        return true;
    }
    if slot.spec.interval_ms == 0 {
        return false;
    }
    if !slot.has_run {
        return true;
    }
    let threshold = slot.spec.interval_ms.saturating_sub(early_window_ms);
    now_ms.wrapping_sub(slot.last_run_ms) >= threshold
}

fn has_headroom(spec: HookSpec, ble_headroom_us: Option<u32>) -> bool {
    if spec.min_ble_headroom_us == 0 {
        return true;
    }
    match ble_headroom_us {
        Some(avail) => avail >= spec.min_ble_headroom_us,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID_RC_CAL: u8 = 1;
    const ID_WDT: u8 = 2;
    const ID_BATTERY: u8 = 3;
    const ID_TEMP: u8 = 4;
    const ID_I2C_ONESHOT: u8 = 5;

    #[test]
    fn packs_multiple_hooks_by_priority_within_ble_safety_bound() {
        // 2,500 us per-wake budget, 3,000 us BLE guard safety margin.
        let mut sched: WakeScheduler<4> = WakeScheduler::new(2_500, 3_000);
        assert!(sched.register(HookSpec {
            id: ID_TEMP,
            priority: 64,
            phase: WakePhase::PostWake,
            interval_ms: 60_000,
            budget_us: 600,
            min_ble_headroom_us: 3_500,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_BATTERY,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 30_000,
            budget_us: 500,
            min_ble_headroom_us: 3_500,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_WDT,
            priority: 255,
            phase: WakePhase::PostWake,
            interval_ms: 30_000,
            budget_us: 100,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));

        // Tight BLE headroom (3,700 us -> 700 us safe): packs WDT (100) + BATTERY (500) = 600 us,
        // defers lower-priority TEMP (600 us would exceed 700 us).
        let p0 = sched.plan_wake(0, Some(3_700));
        assert_eq!(p0.post_wake.as_slice(), &[ID_WDT, ID_BATTERY]);
        assert_eq!(p0.planned_post_wake_us, 600);
        assert_eq!(sched.stats(ID_TEMP).unwrap().skipped_headroom, 1);
        sched.record_completion(ID_WDT, 0, 20, HookOutcome::Completed);
        sched.record_completion(ID_BATTERY, 0, 300, HookOutcome::Completed);

        // Next wake with plenty of BLE headroom (20,000 us): TEMP runs immediately.
        let p1 = sched.plan_wake(250, Some(20_000));
        assert_eq!(p1.post_wake.as_slice(), &[ID_TEMP]);
        sched.record_completion(ID_TEMP, 250, 400, HookOutcome::Completed);

        // At t=60_250ms with plenty of headroom: all 3 pack into a single wake in priority order!
        let p2 = sched.plan_wake(60_250, Some(20_000));
        assert_eq!(p2.post_wake.as_slice(), &[ID_WDT, ID_BATTERY, ID_TEMP]);
        assert_eq!(p2.planned_post_wake_us, 1_200);
    }

    #[test]
    fn exempt_critical_hook_runs_even_when_ble_guard_is_imminent() {
        let mut sched: WakeScheduler<2> = WakeScheduler::new(2_500, 3_000);
        assert!(sched.register(HookSpec {
            id: ID_WDT,
            priority: 255,
            phase: WakePhase::PostWake,
            interval_ms: 30_000,
            budget_us: 100,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_BATTERY,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 30_000,
            budget_us: 500,
            min_ble_headroom_us: 3_500,
            max_overruns: 0,
        }));

        // Only 1,000 us until BLE guard -> WDT still runs, BATTERY deferred.
        let p = sched.plan_wake(0, Some(1_000));
        assert_eq!(p.post_wake.as_slice(), &[ID_WDT]);
        assert_eq!(sched.stats(ID_BATTERY).unwrap().skipped_headroom, 1);
    }

    #[test]
    fn oneshot_queue_and_overrun_circuit_breaker() {
        let mut sched: WakeScheduler<2> = WakeScheduler::new(2_000, 1_000);
        assert!(sched.register(HookSpec {
            id: ID_I2C_ONESHOT,
            priority: 100,
            phase: WakePhase::PostWake,
            interval_ms: 0,
            budget_us: 500,
            min_ble_headroom_us: 3_000,
            max_overruns: 2,
        }));

        assert!(sched.plan_wake(1_000, Some(10_000)).post_wake.is_empty());

        let mut queue = WakeQueue::new();
        assert!(!queue.enqueue(32));
        assert!(queue.enqueue(ID_I2C_ONESHOT));
        sched.drain_queue(&mut queue);
        assert!(queue.is_empty());

        assert!(sched.plan_wake(1_250, Some(2_999)).post_wake.is_empty());
        assert_eq!(sched.stats(ID_I2C_ONESHOT).unwrap().skipped_headroom, 1);

        assert_eq!(
            sched.plan_wake(1_500, Some(5_000)).post_wake.as_slice(),
            &[ID_I2C_ONESHOT]
        );
        let r1 = sched
            .record_completion(ID_I2C_ONESHOT, 1_500, 750, HookOutcome::Completed)
            .unwrap();
        assert!(r1.over_budget);
        assert_eq!(r1.overrun_us, 250);
        assert!(!r1.suspended);

        assert!(sched.enqueue(ID_I2C_ONESHOT));
        let r2 = sched
            .record_completion(ID_I2C_ONESHOT, 2_000, 600, HookOutcome::Completed)
            .unwrap();
        assert!(r2.suspended);

        assert!(sched.enqueue(ID_I2C_ONESHOT));
        assert!(sched.plan_wake(2_250, Some(10_000)).post_wake.is_empty());
        assert!(sched.resume(ID_I2C_ONESHOT));
        assert_eq!(
            sched.plan_wake(2_500, Some(10_000)).post_wake.as_slice(),
            &[ID_I2C_ONESHOT]
        );
    }

    #[test]
    fn deferred_outcome_keeps_hook_eligible_and_timestamps_wrap() {
        let mut sched: WakeScheduler<2> = WakeScheduler::new(0, 0);
        assert!(sched.register(HookSpec {
            id: ID_RC_CAL,
            priority: 200,
            phase: WakePhase::Overlap,
            interval_ms: 1_000,
            budget_us: 200,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));

        let start = u32::MAX - 200;
        assert_eq!(
            sched.plan_wake(start, None).overlap.as_slice(),
            &[ID_RC_CAL]
        );
        sched.record_completion(ID_RC_CAL, start, 100, HookOutcome::Deferred);
        assert_eq!(
            sched
                .plan_wake(start.wrapping_add(50), None)
                .overlap
                .as_slice(),
            &[ID_RC_CAL]
        );
        assert_eq!(sched.stats(ID_RC_CAL).unwrap().deferred, 1);

        sched.record_completion(
            ID_RC_CAL,
            start.wrapping_add(50),
            120,
            HookOutcome::Completed,
        );
        assert!(sched
            .plan_wake(start.wrapping_add(1_049), None)
            .overlap
            .is_empty());
        assert_eq!(
            sched
                .plan_wake(start.wrapping_add(1_050), None)
                .overlap
                .as_slice(),
            &[ID_RC_CAL]
        );
    }

    #[test]
    fn unregister_and_callback_hooks_work_dynamically() {
        fn sample_cb() -> HookOutcome {
            HookOutcome::Completed
        }

        let mut sched: WakeScheduler<2> = WakeScheduler::new(2_000, 1_000);
        assert!(sched.register(HookSpec {
            id: ID_BATTERY,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 1_000,
            budget_us: 500,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        assert!(sched.register_callback(
            HookSpec {
                id: ID_I2C_ONESHOT,
                priority: 200,
                phase: WakePhase::PostWake,
                interval_ms: 0,
                budget_us: 200,
                min_ble_headroom_us: 0,
                max_overruns: 0,
            },
            sample_cb,
        ));
        // Capacity full (2/2).
        assert!(!sched.register(HookSpec {
            id: ID_TEMP,
            priority: 64,
            phase: WakePhase::PostWake,
            interval_ms: 1_000,
            budget_us: 200,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        // Unknown unregister returns false.
        assert!(!sched.unregister(ID_TEMP));

        // Callback hook runs first (higher priority) when queued.
        assert!(sched.enqueue(ID_I2C_ONESHOT));
        let p0 = sched.plan_wake(0, None);
        assert_eq!(p0.post_wake.as_slice(), &[ID_I2C_ONESHOT, ID_BATTERY]);
        let cb = sched.callback(ID_I2C_ONESHOT).expect("callback present");
        assert_eq!(cb(), HookOutcome::Completed);
        assert!(sched.callback(ID_BATTERY).is_none());

        // Unregister frees a slot while keeping remaining hooks intact.
        assert!(sched.unregister(ID_I2C_ONESHOT));
        assert!(sched.callback(ID_I2C_ONESHOT).is_none());
        assert!(sched.register(HookSpec {
            id: ID_TEMP,
            priority: 255,
            phase: WakePhase::PostWake,
            interval_ms: 1_000,
            budget_us: 200,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        let p1 = sched.plan_wake(0, None);
        assert_eq!(p1.post_wake.as_slice(), &[ID_TEMP, ID_BATTERY]);
    }

    #[test]
    fn priority_aging_handles_equal_ties_and_cross_priority_without_preempting_wdt() {
        // Budget allows only 1 sensor hook (500 us) per wake.
        let mut sched: WakeScheduler<4> = WakeScheduler::new(600, 0);
        assert!(sched.register(HookSpec {
            id: ID_WDT,
            priority: 255,
            phase: WakePhase::PostWake,
            interval_ms: 100,
            budget_us: 100,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_BATTERY,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 100,
            budget_us: 500,
            min_ble_headroom_us: 1,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_TEMP,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 100,
            budget_us: 500,
            min_ble_headroom_us: 1,
            max_overruns: 0,
        }));
        assert!(sched.register(HookSpec {
            id: ID_I2C_ONESHOT,
            priority: 126,
            phase: WakePhase::PostWake,
            interval_ms: 100,
            budget_us: 500,
            min_ble_headroom_us: 1,
            max_overruns: 0,
        }));

        // Wake 0: WDT (255) + BATTERY (128). TEMP ages -> 129, I2C ages -> 127.
        let p0 = sched.plan_wake(0, Some(10_000));
        assert_eq!(p0.post_wake.as_slice(), &[ID_WDT, ID_BATTERY]);
        sched.record_completion(ID_WDT, 0, 10, HookOutcome::Completed);
        sched.record_completion(ID_BATTERY, 0, 300, HookOutcome::Completed);

        // Wake 1: equal-priority tie resolved by aging -> WDT + TEMP (129).
        // BATTERY ages -> 129, I2C ages -> 128.
        let p1 = sched.plan_wake(100, Some(10_000));
        assert_eq!(p1.post_wake.as_slice(), &[ID_WDT, ID_TEMP]);
        sched.record_completion(ID_WDT, 100, 10, HookOutcome::Completed);
        sched.record_completion(ID_TEMP, 100, 300, HookOutcome::Completed);

        // Wake 2: WDT + BATTERY (129). TEMP ages -> 129, I2C ages -> 129.
        let p2 = sched.plan_wake(200, Some(10_000));
        assert_eq!(p2.post_wake.as_slice(), &[ID_WDT, ID_BATTERY]);
        sched.record_completion(ID_WDT, 200, 10, HookOutcome::Completed);
        sched.record_completion(ID_BATTERY, 200, 300, HookOutcome::Completed);

        // Wake 3: WDT + TEMP (129). I2C ages -> 130 (now beats both 128/129!).
        let p3 = sched.plan_wake(300, Some(10_000));
        assert_eq!(p3.post_wake.as_slice(), &[ID_WDT, ID_TEMP]);
        sched.record_completion(ID_WDT, 300, 10, HookOutcome::Completed);
        sched.record_completion(ID_TEMP, 300, 300, HookOutcome::Completed);

        // Wake 4: lower-priority I2C (aged to 130) runs right after WDT (255)!
        let p4 = sched.plan_wake(400, Some(10_000));
        assert_eq!(p4.post_wake.as_slice(), &[ID_WDT, ID_I2C_ONESHOT]);
    }

    #[test]
    fn opportunistic_harvest_pulls_in_nearly_due_hooks() {
        let mut sched: WakeScheduler<2> = WakeScheduler::new(2_000, 1_000);
        assert!(sched.register(HookSpec {
            id: ID_BATTERY,
            priority: 128,
            phase: WakePhase::PostWake,
            interval_ms: 30_000,
            budget_us: 500,
            min_ble_headroom_us: 1_500,
            max_overruns: 0,
        }));

        assert_eq!(sched.plan_wake(0, None).post_wake.as_slice(), &[ID_BATTERY]);
        sched.record_completion(ID_BATTERY, 0, 200, HookOutcome::Completed);

        // At 24_999 ms with 5_000 ms early window: still > 5 s away, skip.
        assert!(sched
            .plan_opportunistic(24_999, None, 5_000)
            .post_wake
            .is_empty());
        // At 25_000 ms with tight headroom: skipped early-window hook must NOT inflate skipped_headroom.
        assert!(sched
            .plan_opportunistic(25_000, Some(500), 5_000)
            .post_wake
            .is_empty());
        assert_eq!(sched.stats(ID_BATTERY).unwrap().skipped_headroom, 0);
        // At 25_000 ms with sufficient headroom: harvest early!
        assert_eq!(
            sched
                .plan_opportunistic(25_000, None, 5_000)
                .post_wake
                .as_slice(),
            &[ID_BATTERY]
        );
        sched.record_completion(ID_BATTERY, 25_000, 200, HookOutcome::Completed);
        // Timer reset from 25_000 ms, so not due at 30_000 ms.
        assert!(sched.plan_wake(30_000, None).post_wake.is_empty());
        // Required headroom accounts for both min_ble_headroom_us and budget + safety margin.
        assert_eq!(sched.required_headroom_us(ID_BATTERY), 1_500);
        // Mid-wake headroom skip on not-yet-due hook does not inflate skipped_headroom.
        sched.record_headroom_skip(ID_BATTERY, 30_000);
        assert_eq!(sched.stats(ID_BATTERY).unwrap().skipped_headroom, 0);
        // cancel() clears pending one-shot queue and budget_us == 0 reports overrun_us == 0.
        assert!(sched.register(HookSpec {
            id: ID_WDT,
            priority: 255,
            phase: WakePhase::PostWake,
            interval_ms: 0,
            budget_us: 0,
            min_ble_headroom_us: 0,
            max_overruns: 0,
        }));
        assert!(sched.enqueue(ID_WDT));
        assert!(sched.cancel(ID_WDT));
        assert!(sched.plan_wake(30_000, None).post_wake.is_empty());
        let rep = sched
            .record_completion(ID_WDT, 30_000, 123, HookOutcome::Completed)
            .unwrap();
        assert!(!rep.over_budget);
        assert_eq!(rep.overrun_us, 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that non-exempt PostWake hooks never exceed BLE headroom minus safety margin.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_wake_scheduler_ble_headroom_safety_margin() {
        let safety_margin: u32 = kani::any();
        kani::assume(safety_margin <= 10_000);
        let budget_us: u32 = kani::any();
        kani::assume(budget_us > 0 && budget_us <= 10_000);
        let min_headroom: u32 = kani::any();
        kani::assume(min_headroom > 0 && min_headroom <= 10_000);
        let headroom: u32 = kani::any();
        kani::assume(headroom <= 30_000);

        let mut sched = WakeScheduler::<1>::new(0, safety_margin);
        assert!(sched.register(HookSpec {
            id: 2,
            priority: 100,
            phase: WakePhase::PostWake,
            interval_ms: 0,
            budget_us,
            min_ble_headroom_us: min_headroom,
            max_overruns: 0,
        }));
        assert!(sched.enqueue(2));

        let plan = sched.plan_wake(1_000, Some(headroom));
        let req = min_headroom.max(budget_us.saturating_add(safety_margin));
        if headroom < req {
            assert!(!plan.post_wake.contains(2));
            assert!(plan.planned_post_wake_us == 0);
        } else {
            assert!(plan.post_wake.contains(2));
            assert!(plan.planned_post_wake_us <= headroom.saturating_sub(safety_margin));
        }

        kani::cover!(headroom < req, "deferred by BLE safety margin");
        kani::cover!(headroom >= req, "admitted within BLE headroom");
    }

    /// Prove that priority aging of non-255 hooks never reaches `u8::MAX` (`255`), so an
    /// un-preemptible critical hook (`priority == 255`) always ranks strictly higher.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_wake_scheduler_aging_ceiling_below_255() {
        let base_prio: u8 = kani::any();
        kani::assume(base_prio < u8::MAX);
        let age: u8 = kani::any();

        let slot = Slot {
            spec: HookSpec {
                id: 2,
                priority: base_prio,
                phase: WakePhase::PostWake,
                interval_ms: 0,
                budget_us: 100,
                min_ble_headroom_us: 100,
                max_overruns: 0,
            },
            callback: None,
            stats: HookStats::default(),
            last_run_ms: 0,
            age,
            has_run: false,
            queued: true,
        };
        let eff = slot.effective_priority();
        assert!(eff <= MAX_AGED_PRIORITY);
        assert!(eff < u8::MAX);

        let critical = Slot {
            spec: HookSpec {
                priority: u8::MAX,
                ..slot.spec
            },
            ..slot
        };
        assert!(critical.effective_priority() == u8::MAX);
        assert!(critical.effective_priority() > eff);

        kani::cover!(eff == MAX_AGED_PRIORITY, "aged priority hits 254 ceiling");
        kani::cover!(base_prio == 254 && age == 255, "saturating aging at max");
    }

    /// Prove that reaching `consecutive_overruns >= max_overruns` suspends the hook so it is
    /// never planned again until explicitly resumed.
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_wake_scheduler_overrun_suspension() {
        let budget_us: u32 = kani::any();
        kani::assume(budget_us > 0 && budget_us <= 10_000);
        let max_overruns: u8 = kani::any();
        kani::assume(max_overruns >= 1 && max_overruns <= 3);

        let mut sched = WakeScheduler::<1>::new(0, 0);
        assert!(sched.register(HookSpec {
            id: 2,
            priority: 100,
            phase: WakePhase::PostWake,
            interval_ms: 0,
            budget_us,
            min_ble_headroom_us: 0,
            max_overruns,
        }));

        let mut r = 0u8;
        while r < max_overruns {
            let Some(rep) =
                sched.record_completion(2, 2_000, budget_us + 1, HookOutcome::Completed)
            else {
                panic!("registered hook must return CompletionReport");
            };
            assert!(rep.over_budget);
            assert!(rep.suspended == (r + 1 >= max_overruns));
            r += 1;
        }
        assert!(sched.stats(2).unwrap().suspended);
        assert!(sched.enqueue(2));
        let suspended_plan = sched.plan_wake(3_000, None);
        assert!(!suspended_plan.post_wake.contains(2));

        assert!(sched.resume(2));
        assert!(!sched.stats(2).unwrap().suspended);
        let resumed_plan = sched.plan_wake(4_000, None);
        assert!(resumed_plan.post_wake.contains(2));

        kani::cover!(max_overruns == 1, "immediate suspension");
        kani::cover!(max_overruns == 3, "multi-overrun suspension");
    }
}
