// 3-sector ping-pong PersistentConfigStore model (`crates/od-device/src/storage.rs`).
//
// Models:
//   - Sector 0 (SLOT_A) and Sector 1 (SLOT_B): alternating ping-pong config slots
//     with payload-before-header write order, supporting torn/partial erase, payload,
//     and header writes on arbitrary power loss.
//   - Sector 2 (BootLog): trailing unconfirmed boot streak (0..=6, matching
//     BOOT_LOOP_THRESHOLD = 3 and BOOT_LOOP_DEFAULTS_THRESHOLD = 6; streak is capped
//     at 6 identically to `rollover_carried_streak` in `storage.rs`).
//   - Two-stage boot-loop recovery:
//       * streak < 3  -> highest-generation valid slot (or DefaultInitial)
//       * 3 <= streak < 6 -> RolledBackToPrevious (older valid slot, newer in failedSectors)
//                            or FellBackToDefaults if <= 1 valid slot
//       * streak >= 6 -> FellBackToDefaults (all valid slots in failedSectors)
//   - `mark_boot_healthy`: erases `failedSectors` before clearing the boot-log streak,
//     with arbitrary power loss during failed-sector erase or before boot-log write.
//   - `committed_new_config` (`committedThisBoot`) and `!bootHealthy` fencing:
//     blocks both second commits (`StorageError::Busy`) and offline `inactive_sector()`
//     reclamation until the newly committed config boots and survives its healthy window.
//
// Finite bounds (full finite-state exploration under TLC):
//   - Generations: 1..=3 (0 = none / defaults)
//   - Boot streak: 0..=6
module config_store {
  pure val SLOT_NONE = -1
  pure val SLOT_A = 0
  pure val SLOT_B = 1
  pure val SLOTS = Set(SLOT_A, SLOT_B)

  pure val BOOT_LOOP_THRESHOLD = 3
  pure val BOOT_LOOP_DEFAULTS_THRESHOLD = 6
  pure val MAX_GEN = 3

  // Flash sector state for Slot A or Slot B.
  // status: "erased" | "torn" | "valid"
  // gen: 0 when erased/torn, 1..=MAX_GEN when valid
  type SlotState = { status: str, gen: int }

  pure val ERASED_SLOT: SlotState = { status: "erased", gen: 0 }
  pure val TORN_SLOT: SlotState = { status: "torn", gen: 0 }

  type State = {
    // Persistent NOR flash state (survives reboot / power loss)
    slotA: SlotState,
    slotB: SlotState,
    bootStreak: int,

    // Volatile RAM state in PersistentConfigStore (wiped on reboot / power loss)
    booted: bool,
    activeSlot: int,         // SLOT_NONE | SLOT_A | SLOT_B
    activeGen: int,          // 0 when SLOT_NONE, else 1..=MAX_GEN
    bootHealthy: bool,       // true iff current_boot_index.is_none() && failed_sectors.is_empty()
    failedSectors: Set[int], // subset of {SLOT_A, SLOT_B}
    committedThisBoot: bool, // `committed_this_boot` / `committed_new_config` fence
    lastRecovery: str,       // "none" | "default_initial" | "rolled_back" | "defaults_fallback"
    lastObservedStreak: int, // unconfirmed_boots observed at last boot_and_load (0..=6)

    // Ghost / verification state for invariants and reachable witnesses
    rollbackSlot: int,       // protected rollback slot while a trial config is unconfirmed
    rollbackGen: int,        // exact generation of the protected rollback slot
    prevActiveGen: int,      // activeGen immediately before commit (monotonicity check)
    crashViolation: bool,
    hadCommitCrash: bool,
    hadRollbackConfirmed: bool,
    hadHealthyReclaim: bool,
    event: str
  }

  var s: State

  pure def slotOf(st: State, slot: int): SlotState =
    if (slot == SLOT_A) st.slotA else st.slotB

  pure def withSlot(st: State, slot: int, valSlot: SlotState): State =
    if (slot == SLOT_A) { ...st, slotA: valSlot } else { ...st, slotB: valSlot }

  pure def inactiveSector(active: int): int =
    if (active == SLOT_A) SLOT_B else SLOT_A

  pure def canCommit(st: State): bool =
    st.booted and not(st.committedThisBoot) and (st.activeSlot == SLOT_NONE or st.bootHealthy)

  pure def canReclaimInactive(st: State): bool =
    st.booted and st.bootHealthy and not(st.committedThisBoot)

  pure def isValid(sl: SlotState): bool = sl.status == "valid"

  pure def validSlotSet(a: SlotState, b: SlotState): Set[int] =
    (if (isValid(a)) Set(SLOT_A) else Set()).union(if (isValid(b)) Set(SLOT_B) else Set())

  pure def clearVolatile(st: State): State = {
    ...st,
    booted: false,
    activeSlot: SLOT_NONE,
    activeGen: 0,
    bootHealthy: false,
    failedSectors: Set(),
    committedThisBoot: false,
    lastRecovery: "none",
    lastObservedStreak: 0,
    prevActiveGen: 0
  }

  action init = s' = {
    slotA: ERASED_SLOT,
    slotB: ERASED_SLOT,
    bootStreak: 0,
    booted: false,
    activeSlot: SLOT_NONE,
    activeGen: 0,
    bootHealthy: false,
    failedSectors: Set(),
    committedThisBoot: false,
    lastRecovery: "none",
    lastObservedStreak: 0,
    rollbackSlot: SLOT_NONE,
    rollbackGen: 0,
    prevActiveGen: 0,
    crashViolation: false,
    hadCommitCrash: false,
    hadRollbackConfirmed: false,
    hadHealthyReclaim: false,
    event: "init"
  }

  // `PersistentConfigStore::boot_and_load`:
  // Appends unconfirmed boot marker (0xFE) to BootLog and selects active slot via `choose_boot_slot`.
  action bootAndLoad: bool = all {
    not(s.booted),
    val observed = s.bootStreak
    val nextStreak = if (observed < BOOT_LOOP_DEFAULTS_THRESHOLD) observed + 1 else BOOT_LOOP_DEFAULTS_THRESHOLD
    val aValid = isValid(s.slotA)
    val bValid = isValid(s.slotB)
    val chosenSlot =
      if (observed >= BOOT_LOOP_DEFAULTS_THRESHOLD) SLOT_NONE
      else if (observed >= BOOT_LOOP_THRESHOLD) (
        if (aValid and bValid) (if (s.slotA.gen >= s.slotB.gen) SLOT_B else SLOT_A)
        else SLOT_NONE
      ) else (
        if (aValid and bValid) (if (s.slotA.gen >= s.slotB.gen) SLOT_A else SLOT_B)
        else if (aValid) SLOT_A
        else if (bValid) SLOT_B
        else SLOT_NONE
      )
    val chosenGen =
      if (chosenSlot == SLOT_A) s.slotA.gen
      else if (chosenSlot == SLOT_B) s.slotB.gen
      else 0
    val recovery =
      if (observed >= BOOT_LOOP_DEFAULTS_THRESHOLD) "defaults_fallback"
      else if (observed >= BOOT_LOOP_THRESHOLD) (
        if (aValid and bValid) "rolled_back" else "defaults_fallback"
      ) else (
        if (aValid or bValid) "none" else "default_initial"
      )
    val failed =
      if (observed >= BOOT_LOOP_DEFAULTS_THRESHOLD) validSlotSet(s.slotA, s.slotB)
      else if (observed >= BOOT_LOOP_THRESHOLD) (
        if (aValid and bValid) (if (s.slotA.gen >= s.slotB.gen) Set(SLOT_A) else Set(SLOT_B))
        else validSlotSet(s.slotA, s.slotB)
      ) else Set()
    // If recovery fell back to defaults (both slots failed or crashing slot already
    // erased mid-reclaim while streak >= threshold), rollback protection ends.
    val nextRollbackSlot = if (recovery == "defaults_fallback") SLOT_NONE else s.rollbackSlot
    val nextRollbackGen = if (recovery == "defaults_fallback") 0 else s.rollbackGen
    s' = {
      ...s,
      bootStreak: nextStreak,
      booted: true,
      activeSlot: chosenSlot,
      activeGen: chosenGen,
      bootHealthy: false,
      failedSectors: failed,
      committedThisBoot: false,
      lastRecovery: recovery,
      lastObservedStreak: observed,
      rollbackSlot: nextRollbackSlot,
      rollbackGen: nextRollbackGen,
      prevActiveGen: 0,
      event: "boot_and_load"
    }
  }

  // `PersistentConfigStore::mark_boot_healthy` completing cleanly:
  // Erases all `failedSectors`, writes BOOT_ENTRY_HEALTHY (0x00), resets bootStreak to 0.
  action markBootHealthy: bool = all {
    s.booted,
    not(s.bootHealthy),
    val nextA = if (s.failedSectors.contains(SLOT_A)) ERASED_SLOT else s.slotA
    val nextB = if (s.failedSectors.contains(SLOT_B)) ERASED_SLOT else s.slotB
    // If a trial config was NOT committed in this same boot, confirming boot health
    // settles either the new trial config or the rolled-back config, ending rollback protection.
    val settleRollback = not(s.committedThisBoot)
    s' = {
      ...s,
      slotA: nextA,
      slotB: nextB,
      bootStreak: 0,
      bootHealthy: true,
      failedSectors: Set(),
      rollbackSlot: if (settleRollback) SLOT_NONE else s.rollbackSlot,
      rollbackGen: if (settleRollback) 0 else s.rollbackGen,
      hadRollbackConfirmed: s.hadRollbackConfirmed or (s.lastRecovery == "rolled_back"),
      event: "mark_boot_healthy"
    }
  }

  // Power loss during `mark_boot_healthy` while erasing one of `failedSectors`
  // (before BOOT_ENTRY_HEALTHY is written). Matches `storage.rs`'s `[SLOT_A, SLOT_B]`
  // erase order: if crashing on `SLOT_B` when `SLOT_A` was also failed, `SLOT_A` was
  // already erased before `SLOT_B` was torn.
  action markHealthyCrashErase(badSector: int): bool = all {
    s.booted,
    not(s.bootHealthy),
    s.failedSectors.contains(badSector),
    val afterPrior =
      if (badSector == SLOT_B and s.failedSectors.contains(SLOT_A)) withSlot(s, SLOT_A, ERASED_SLOT)
      else s
    val afterErase = withSlot(afterPrior, badSector, TORN_SLOT)
    val cleared = clearVolatile(afterErase)
    s' = {
      ...cleared,
      event: "healthy_crash_erase"
    }
  }

  // Power loss during `mark_boot_healthy` after erasing `failedSectors` cleanly
  // but before writing BOOT_ENTRY_HEALTHY (`bootStreak` stays unconfirmed).
  action markHealthyCrashLog: bool = all {
    s.booted,
    not(s.bootHealthy),
    val nextA = if (s.failedSectors.contains(SLOT_A)) ERASED_SLOT else s.slotA
    val nextB = if (s.failedSectors.contains(SLOT_B)) ERASED_SLOT else s.slotB
    val cleared = clearVolatile({ ...s, slotA: nextA, slotB: nextB })
    s' = {
      ...cleared,
      event: "healthy_crash_log"
    }
  }

  // `PersistentConfigStore::commit` completing cleanly:
  // Erases inactive sector, writes payload, writes header last, sets `committedThisBoot`.
  action commitSuccess: bool = all {
    canCommit(s),
    s.activeGen < MAX_GEN,
    val target = inactiveSector(s.activeSlot)
    val nextGen = s.activeGen + 1
    val updatedFlash = withSlot(s, target, { status: "valid", gen: nextGen })
    val nextRollbackSlot = if (s.activeSlot != SLOT_NONE) s.activeSlot else SLOT_NONE
    val nextRollbackGen = if (s.activeSlot != SLOT_NONE) s.activeGen else 0
    s' = {
      ...updatedFlash,
      activeSlot: target,
      activeGen: nextGen,
      failedSectors: s.failedSectors.exclude(Set(target)),
      committedThisBoot: true,
      rollbackSlot: nextRollbackSlot,
      rollbackGen: nextRollbackGen,
      prevActiveGen: s.activeGen,
      event: "commit_ok"
    }
  }

  // `PersistentConfigStore::commit` rejected with `StorageError::Busy` when fenced.
  action commitBusy: bool = all {
    s.booted,
    not(canCommit(s)),
    s' = {
      ...s,
      event: "commit_busy"
    }
  }

  // Power loss / crash during `commit` at erase, payload write, or header write.
  // Because payload is written before header and only `inactiveSector` is targeted,
  // the target slot becomes torn while the active slot is untouched.
  action commitCrash(stage: str): bool = all {
    canCommit(s),
    s.activeGen < MAX_GEN,
    val target = inactiveSector(s.activeSlot)
    val prevActive = s.activeSlot
    val prevActiveState = if (prevActive != SLOT_NONE) slotOf(s, prevActive) else ERASED_SLOT
    val updatedFlash = withSlot(s, target, TORN_SLOT)
    val corruptedActive =
      prevActive != SLOT_NONE and slotOf(updatedFlash, prevActive) != prevActiveState
    val cleared = clearVolatile(updatedFlash)
    s' = {
      ...cleared,
      crashViolation: s.crashViolation or corruptedActive,
      hadCommitCrash: true,
      event: stage
    }
  }

  // Offline `reclaim_inactive_sector` (e.g. `OfflineEraseFlash::prepare`) allowed only
  // when `bootHealthy` and `not(committedThisBoot)`.
  action reclaimInactive: bool = all {
    canReclaimInactive(s),
    val target = inactiveSector(s.activeSlot)
    val updatedFlash = withSlot(s, target, ERASED_SLOT)
    s' = {
      ...updatedFlash,
      hadHealthyReclaim: true,
      event: "reclaim_ok"
    }
  }

  // Power loss mid-erase during an allowed offline `reclaim_inactive_sector`.
  action reclaimInactiveCrash: bool = all {
    canReclaimInactive(s),
    val target = inactiveSector(s.activeSlot)
    val prevActive = s.activeSlot
    val prevActiveState = if (prevActive != SLOT_NONE) slotOf(s, prevActive) else ERASED_SLOT
    val updatedFlash = withSlot(s, target, TORN_SLOT)
    val corruptedActive =
      prevActive != SLOT_NONE and slotOf(updatedFlash, prevActive) != prevActiveState
    val cleared = clearVolatile(updatedFlash)
    s' = {
      ...cleared,
      crashViolation: s.crashViolation or corruptedActive,
      event: "reclaim_crash"
    }
  }

  // Offline `reclaim_inactive_sector` blocked by `committed_new_config` or `!is_boot_healthy`.
  action reclaimBlocked: bool = all {
    s.booted,
    not(canReclaimInactive(s)),
    s' = {
      ...s,
      event: "reclaim_blocked"
    }
  }

  // Clean reboot or sudden crash while running (volatile RAM wiped, flash preserved).
  action reboot: bool = all {
    s.booted,
    val cleared = clearVolatile(s)
    s' = {
      ...cleared,
      event: "reboot"
    }
  }

  action step = any {
    bootAndLoad,
    markBootHealthy,
    markHealthyCrashErase(SLOT_A),
    markHealthyCrashErase(SLOT_B),
    markHealthyCrashLog,
    commitSuccess,
    commitBusy,
    commitCrash("commit_crash_erase"),
    commitCrash("commit_crash_payload"),
    commitCrash("commit_crash_header"),
    reclaimInactive,
    reclaimInactiveCrash,
    reclaimBlocked,
    reboot,
    s' = s
  }

  // =========================================================================
  // Safety invariants
  // =========================================================================

  invariant ActiveSlotIntegrityInv =
    (s.booted implies (
      (s.activeSlot == SLOT_A implies (isValid(s.slotA) and s.slotA.gen == s.activeGen and s.activeGen >= 1)) and
      (s.activeSlot == SLOT_B implies (isValid(s.slotB) and s.slotB.gen == s.activeGen and s.activeGen >= 1)) and
      (s.activeSlot == SLOT_NONE implies s.activeGen == 0) and
      not(s.failedSectors.contains(s.activeSlot))
    )) and
    (not(s.booted) implies (
      s.activeSlot == SLOT_NONE and
      s.activeGen == 0 and
      not(s.bootHealthy) and
      s.failedSectors == Set() and
      not(s.committedThisBoot)
    ))

  invariant MonotonicGenerationInv =
    (isValid(s.slotA) implies (s.slotA.gen >= 1 and s.slotA.gen <= MAX_GEN)) and
    (isValid(s.slotB) implies (s.slotB.gen >= 1 and s.slotB.gen <= MAX_GEN)) and
    (s.committedThisBoot implies s.activeGen == s.prevActiveGen + 1) and
    ((s.booted and s.lastObservedStreak < BOOT_LOOP_THRESHOLD and not(s.committedThisBoot)) implies (
      (isValid(s.slotA) and isValid(s.slotB) implies (
        (s.slotA.gen >= s.slotB.gen implies (s.activeSlot == SLOT_A and s.activeGen == s.slotA.gen)) and
        (s.slotB.gen > s.slotA.gen implies (s.activeSlot == SLOT_B and s.activeGen == s.slotB.gen))
      )) and
      (isValid(s.slotA) and not(isValid(s.slotB)) implies (s.activeSlot == SLOT_A and s.activeGen == s.slotA.gen)) and
      (not(isValid(s.slotA)) and isValid(s.slotB) implies (s.activeSlot == SLOT_B and s.activeGen == s.slotB.gen)) and
      (not(isValid(s.slotA)) and not(isValid(s.slotB)) implies (s.activeSlot == SLOT_NONE and s.activeGen == 0))
    ))

  invariant RollbackProtectionInv =
    (s.rollbackSlot == SLOT_A implies (isValid(s.slotA) and s.slotA.gen == s.rollbackGen)) and
    (s.rollbackSlot == SLOT_B implies (isValid(s.slotB) and s.slotB.gen == s.rollbackGen))

  invariant CrashAtomicityInv = not(s.crashViolation)

  invariant FencingInv =
    (s.committedThisBoot implies (
      s.booted and
      s.activeSlot != SLOT_NONE and
      not(canCommit(s)) and
      not(canReclaimInactive(s))
    )) and
    (s.bootHealthy implies (
      s.booted and
      s.failedSectors == Set() and
      s.bootStreak == 0
    ))

  // =========================================================================
  // Reachable witnesses (observations)
  // =========================================================================

  observation CommitCrashRecovery =
    s.hadCommitCrash and s.event == "boot_and_load" and
    s.activeSlot != SLOT_NONE and s.lastRecovery == "none"

  observation BootLoopRollback =
    s.event == "boot_and_load" and s.lastRecovery == "rolled_back"

  observation RollbackConfirmedClean =
    s.hadRollbackConfirmed and s.event == "boot_and_load" and
    s.lastRecovery == "none" and s.lastObservedStreak == 0 and s.activeSlot != SLOT_NONE

  observation DoubleFallbackToDefaults =
    s.event == "boot_and_load" and s.lastRecovery == "defaults_fallback" and
    s.failedSectors.size() == 2

  observation CommittedNewConfigFencing =
    s.event == "reclaim_blocked" and s.committedThisBoot and s.rollbackSlot != SLOT_NONE

  observation UnhealthyCommitBusy =
    s.event == "commit_busy" and not(s.bootHealthy) and s.activeSlot != SLOT_NONE

  observation HealthyReclaimAndAdvance =
    s.hadHealthyReclaim and s.event == "commit_ok" and s.activeGen >= 2
}
