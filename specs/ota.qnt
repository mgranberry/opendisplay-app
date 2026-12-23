// Cross-transport OTA slot exclusivity, generation-fenced background erase
// worker, power-loss/reboot mid-staging, and dual-slot boot confirmation
// (`Boot -> Swap/PendingVerify -> Revert -> Valid/Confirmed`) covering both
// `ota-rodie` and `ota-smp` transitions.
//
// Models production state machines in:
//   - `crates/od-device/src/ota.rs` (`OtaSlotGuard`, `OtaSlotLease`,
//     `OtaEraseRequest`, `OtaEraseResponse::matches`, `OtaBootState`,
//     `OtaConfirmOutcome`, `confirm_ota_with_retries`, `OtaReceiver`)
//   - `crates/od-device/src/smp_ota.rs` (`SmpOtaReceiver`: `finish_staged`,
//     `mark_staged_pending`, `confirm_running_image`, `erase_staged`)
//   - `devices/od-nrf/src/ota.rs` (`NrfOtaChannel`, `run_erase_worker`,
//     `NrfOtaSink`, `mark_ota_booted`)
//
// Finite bounds (full finite-state exploration under TLC):
//   - Transports: {1 (BLE), 2 (IP)}
//   - Modes: {1 (ota-rodie), 2 (ota-smp)}
//   - Sectors per image: 2 (offset 0, offset 1)
//   - Slot lease generations: 0..=4
//   - Reboots / power losses: 0..=3
//   - Bounded confirmation retries: 0..=3 (`OTA_CONFIRM_MAX_ATTEMPTS`)
module ota {
  pure val TAG_NONE = 0
  pure val TAG_BLE = 1
  pure val TAG_IP = 2
  pure val TRANSPORTS = Set(TAG_BLE, TAG_IP)

  pure val MODE_NONE = 0
  pure val MODE_RODIE = 1
  pure val MODE_SMP = 2
  pure val MODES = Set(MODE_RODIE, MODE_SMP)

  pure val IMG_NONE = 0
  pure val IMG_FACTORY = 1
  pure val IMG_BLE = 2
  pure val IMG_IP = 3
  pure val VALID_IMGS = Set(IMG_FACTORY, IMG_BLE, IMG_IP)

  pure val SECTORS = 2
  pure val MAX_GEN = 4
  pure val MAX_REBOOTS = 3
  pure val MAX_CONFIRM_RETRIES = 3

  pure def imgFor(tag: int): int =
    if (tag == TAG_BLE) IMG_BLE else IMG_IP

  type EraseReq = { valid: bool, gen: int, offset: int }
  type EraseRes = { valid: bool, gen: int, offset: int, ok: bool }

  pure val NO_REQ: EraseReq = { valid: false, gen: 0, offset: 0 }
  pure val NO_RES: EraseRes = { valid: false, gen: 0, offset: 0, ok: false }

  type State = {
    // OtaSlotGuard / OtaSlotLease state
    slotOwner: int,        // 0 = free, 1 = BLE, 2 = IP
    slotGen: int,          // monotonic generation counter (0..=MAX_GEN)

    // Active OTA staging session (owned by slotOwner)
    sessionMode: int,      // 0 = none, 1 = rodie, 2 = smp
    sessionImg: int,       // 0 = none, 2 = BLE img, 3 = IP img
    writtenSectors: int,   // 0..=SECTORS
    erasedSectors: int,    // 0..=SECTORS (next_erase)
    erasePending: bool,

    // Single-slot signals matching `NrfOtaChannel` (`erase_request` / `erase_result`)
    eraseReq: EraseReq,
    eraseRes: EraseRes,

    // Non-volatile dual-slot flash & bootloader state (`embassy-boot` / `OtaBootState`)
    bootState: str,        // "boot" | "swap" | "revert"
    activeImg: int,        // IMG_FACTORY | IMG_BLE | IMG_IP
    dfuImg: int,           // IMG_NONE | IMG_FACTORY | IMG_BLE | IMG_IP
    dfuComplete: bool,     // true iff dfuImg holds a complete verified image or valid rollback backup
    stagedReady: bool,     // true after `finish_staged` until erased/restarted/rebooted
    lastSwapMode: int,     // MODE_NONE | MODE_RODIE | MODE_SMP (mode that armed current swap/revert)

    // Bounded reboot & confirmation retry counters
    reboots: int,
    confirmAttempts: int,
    lastConfirmOutcome: str, // "none" | "confirmed" | "already_valid" | "failed"

    // Observable event & last parameters for ITF replay
    event: str,
    lastTag: int,
    lastMode: int,
    lastGen: int,
    lastOffset: int,

    // Witness flags
    hadBusyReject: bool,
    hadStaleEraseDiscard: bool,
    hadPowerLossMidStage: bool,
    hadRodieConfirm: bool,
    hadSmpConfirm: bool,
    hadRollbackRevert: bool,
    hadConfirmRetrySuccess: bool,

    // Safety violation latches (always false in valid model)
    dualOwnerViolation: bool,
    staleEraseViolation: bool,
    rollbackClobberViolation: bool,
    unverifiedBootViolation: bool
  }

  var s: State

  action init = s' = {
    slotOwner: TAG_NONE,
    slotGen: 0,
    sessionMode: MODE_NONE,
    sessionImg: IMG_NONE,
    writtenSectors: 0,
    erasedSectors: 0,
    erasePending: false,
    eraseReq: NO_REQ,
    eraseRes: NO_RES,
    bootState: "boot",
    activeImg: IMG_FACTORY,
    dfuImg: IMG_NONE,
    dfuComplete: false,
    stagedReady: false,
    lastSwapMode: MODE_NONE,
    reboots: 0,
    confirmAttempts: 0,
    lastConfirmOutcome: "none",
    event: "init",
    lastTag: TAG_NONE,
    lastMode: MODE_NONE,
    lastGen: 0,
    lastOffset: 0,
    hadBusyReject: false,
    hadStaleEraseDiscard: false,
    hadPowerLossMidStage: false,
    hadRodieConfirm: false,
    hadSmpConfirm: false,
    hadRollbackRevert: false,
    hadConfirmRetrySuccess: false,
    dualOwnerViolation: false,
    staleEraseViolation: false,
    rollbackClobberViolation: false,
    unverifiedBootViolation: false
  }

  // Transport (BLE=1 or IP=2) attempts `OtaSink::begin` for `ota-rodie` or `ota-smp`.
  action beginOta(tag: int, mode: int): bool = all {
    TRANSPORTS.contains(tag),
    MODES.contains(mode),
    if (s.slotOwner != TAG_NONE) {
      // Slot already owned -> `try_acquire_lease` returns None (`OtaErrorCode::Busy`).
      s' = {
        ...s,
        event: "begin_busy",
        lastTag: tag,
        lastMode: mode,
        hadBusyReject: true
      }
    } else if (s.bootState != "boot") {
      // `try_acquire_lease` acquires then `state != State::Boot` returns `BadState`
      // and RAII `Drop` immediately releases the lease.
      all {
        s.slotGen < MAX_GEN,
        val nextGen = s.slotGen + 1
        s' = {
          ...s,
          slotGen: nextGen,
          event: "begin_bad_state",
          lastTag: tag,
          lastMode: mode,
          lastGen: nextGen
        }
      }
    } else {
      // Free slot and confirmed `Boot` state -> acquire lease & schedule sector 0 erase.
      all {
        s.slotGen < MAX_GEN,
        val nextGen = s.slotGen + 1
        s' = {
          ...s,
          slotOwner: tag,
          slotGen: nextGen,
          sessionMode: mode,
          sessionImg: imgFor(tag),
          writtenSectors: 0,
          erasedSectors: 0,
          erasePending: true,
          eraseReq: { valid: true, gen: nextGen, offset: 0 },
          dfuImg: IMG_NONE,
          dfuComplete: false,
          stagedReady: false,
          event: "begin_ok",
          lastTag: tag,
          lastMode: mode,
          lastGen: nextGen,
          lastOffset: 0
        }
      }
    }
  }

  // Background `erase_worker` consumes `eraseReq` and signals `eraseRes`.
  action workerFinishErase(ok: bool): bool = all {
    s.eraseReq.valid,
    s' = {
      ...s,
      eraseReq: NO_REQ,
      eraseRes: {
        valid: true,
        gen: s.eraseReq.gen,
        offset: s.eraseReq.offset,
        ok: ok
      },
      event: if (ok) "worker_erase_ok" else "worker_erase_err",
      lastGen: s.eraseReq.gen,
      lastOffset: s.eraseReq.offset
    }
  }

  // Waiting `OtaSink::wait_for_erase` polls `eraseRes` via `lease.match_erase_response`.
  action consumeEraseResult: bool = all {
    s.slotOwner != TAG_NONE,
    s.erasePending,
    s.eraseRes.valid,
    val matched = s.eraseRes.gen == s.slotGen and s.eraseRes.offset == s.erasedSectors
    if (not(matched)) {
      // Stale (generation, offset) completion: discard and keep waiting.
      s' = {
        ...s,
        eraseRes: NO_RES,
        hadStaleEraseDiscard: true,
        event: "stale_erase_discard",
        lastGen: s.eraseRes.gen,
        lastOffset: s.eraseRes.offset
      }
    } else if (s.eraseRes.ok) {
      s' = {
        ...s,
        erasePending: false,
        erasedSectors: s.erasedSectors + 1,
        eraseRes: NO_RES,
        event: "erase_matched_ok",
        lastGen: s.eraseRes.gen,
        lastOffset: s.eraseRes.offset
      }
    } else {
      // Flash erase error aborts the active OTA session and drops the lease.
      s' = {
        ...s,
        slotOwner: TAG_NONE,
        sessionMode: MODE_NONE,
        sessionImg: IMG_NONE,
        writtenSectors: 0,
        erasedSectors: 0,
        erasePending: false,
        eraseRes: NO_RES,
        event: "erase_matched_err",
        lastGen: s.eraseRes.gen,
        lastOffset: s.eraseRes.offset
      }
    }
  }

  // `OtaSink::write_chunk` + `flush_stage`: writes one erased sector and
  // pipelines the next sector erase if more sectors remain.
  action writeSector: bool = all {
    s.slotOwner != TAG_NONE,
    s.writtenSectors < SECTORS,
    s.erasedSectors > s.writtenSectors,
    val nextWritten = s.writtenSectors + 1
    val needNextErase = nextWritten < SECTORS and s.erasedSectors < SECTORS and not(s.erasePending)
    s' = {
      ...s,
      writtenSectors: nextWritten,
      erasePending: if (needNextErase) true else s.erasePending,
      eraseReq: if (needNextErase) { valid: true, gen: s.slotGen, offset: s.erasedSectors } else s.eraseReq,
      rollbackClobberViolation: s.rollbackClobberViolation or (s.bootState == "revert"),
      event: "write_sector",
      lastTag: s.slotOwner,
      lastGen: s.slotGen,
      lastOffset: s.writtenSectors
    }
  }

  // `ota-rodie` `OtaSink::finish`: flushes staged image, verifies SHA-256,
  // marks slot pending (`bootState = "swap"`), and releases lease.
  action finishRodie: bool = all {
    s.slotOwner != TAG_NONE,
    s.sessionMode == MODE_RODIE,
    s.writtenSectors == SECTORS,
    not(s.erasePending),
    s' = {
      ...s,
      slotOwner: TAG_NONE,
      sessionMode: MODE_NONE,
      sessionImg: IMG_NONE,
      writtenSectors: 0,
      erasedSectors: 0,
      dfuImg: s.sessionImg,
      dfuComplete: true,
      stagedReady: true,
      bootState: "swap",
      lastSwapMode: MODE_RODIE,
      event: "finish_rodie",
      lastTag: s.slotOwner,
      lastGen: s.slotGen
    }
  }

  // `ota-smp` `OtaSink::finish_staged`: flushes staged image and releases lease
  // WITHOUT marking the slot pending (`bootState` remains `"boot"`).
  action finishSmpStaged: bool = all {
    s.slotOwner != TAG_NONE,
    s.sessionMode == MODE_SMP,
    s.writtenSectors == SECTORS,
    not(s.erasePending),
    s' = {
      ...s,
      slotOwner: TAG_NONE,
      sessionMode: MODE_NONE,
      sessionImg: IMG_NONE,
      writtenSectors: 0,
      erasedSectors: 0,
      dfuImg: s.sessionImg,
      dfuComplete: true,
      stagedReady: true,
      event: "finish_smp_staged",
      lastTag: s.slotOwner,
      lastGen: s.slotGen
    }
  }

  // `ota-smp` `OtaSink::mark_staged_pending` (`IMG_MGMT_ID_STATE confirm: false`):
  // explicitly arms trial boot on the next reset.
  action smpMarkPending: bool = all {
    s.slotOwner == TAG_NONE,
    s.stagedReady,
    s.dfuComplete,
    s.bootState == "boot",
    s' = {
      ...s,
      bootState: "swap",
      lastSwapMode: MODE_SMP,
      event: "smp_mark_pending"
    }
  }

  // `ota-smp` `OtaSink::erase_staged` (`IMG_MGMT_ID_ERASE`):
  // acquires a temporary `OtaSlotLease` (advancing `slotGen`), rejects in
  // `Revert` to protect the rollback slot, and wipes the staged slot otherwise.
  action smpEraseStaged(tag: int): bool = all {
    TRANSPORTS.contains(tag),
    s.slotOwner == TAG_NONE,
    s.slotGen < MAX_GEN,
    s.stagedReady or s.bootState == "swap" or s.bootState == "revert",
    val nextGen = s.slotGen + 1
    if (s.bootState == "revert") {
      s' = {
        ...s,
        slotGen: nextGen,
        event: "erase_staged_rejected_revert",
        lastTag: tag,
        lastGen: nextGen
      }
    } else {
      s' = {
        ...s,
        slotGen: nextGen,
        bootState: "boot",
        dfuImg: IMG_NONE,
        dfuComplete: false,
        stagedReady: false,
        lastSwapMode: MODE_NONE,
        event: "erase_staged_ok",
        lastTag: tag,
        lastGen: nextGen
      }
    }
  }

  // Clean `OtaSink::abort()` (drains erase first, then drops lease).
  action abortClean: bool = all {
    s.slotOwner != TAG_NONE,
    not(s.erasePending),
    s' = {
      ...s,
      slotOwner: TAG_NONE,
      sessionMode: MODE_NONE,
      sessionImg: IMG_NONE,
      writtenSectors: 0,
      erasedSectors: 0,
      event: "abort_clean",
      lastTag: s.slotOwner,
      lastGen: s.slotGen
    }
  }

  // Async cancellation drops `OtaSlotLease` immediately while an erase is still
  // in flight or unread in `eraseRes`, leaving a stale completion that must be
  // fenced by `OtaEraseResponse::matches`.
  action cancelDropLease: bool = all {
    s.slotOwner != TAG_NONE,
    s.erasePending,
    s' = {
      ...s,
      slotOwner: TAG_NONE,
      sessionMode: MODE_NONE,
      sessionImg: IMG_NONE,
      writtenSectors: 0,
      erasedSectors: 0,
      erasePending: false,
      event: "cancel_drop_lease",
      lastTag: s.slotOwner,
      lastGen: s.slotGen
    }
  }

  // Power loss or intentional reset. Clears volatile RAM state and runs the
  // bootloader's `Boot` / `Swap` / `Revert` transition.
  action powerLossOrReboot: bool = all {
    s.reboots < MAX_REBOOTS,
    val midStage = s.slotOwner != TAG_NONE
    if (s.bootState == "swap") {
      // Bootloader swaps staged DFU image into active slot and enters `Revert`
      // (PendingVerify), keeping the previous active image in DFU for rollback.
      val badBoot = not(s.dfuComplete) or not(VALID_IMGS.contains(s.dfuImg))
      s' = {
        ...s,
        slotOwner: TAG_NONE,
        sessionMode: MODE_NONE,
        sessionImg: IMG_NONE,
        writtenSectors: 0,
        erasedSectors: 0,
        erasePending: false,
        eraseReq: NO_REQ,
        eraseRes: NO_RES,
        bootState: "revert",
        activeImg: s.dfuImg,
        dfuImg: s.activeImg,
        dfuComplete: true,
        stagedReady: false,
        reboots: s.reboots + 1,
        confirmAttempts: 0,
        lastConfirmOutcome: "none",
        hadPowerLossMidStage: s.hadPowerLossMidStage or midStage,
        unverifiedBootViolation: s.unverifiedBootViolation or badBoot,
        event: "reboot_swap_trial"
      }
    } else if (s.bootState == "revert") {
      // Unconfirmed trial image rebooted/crashed -> bootloader reverts to DFU backup.
      val badRevert = not(s.dfuComplete) or not(VALID_IMGS.contains(s.dfuImg))
      s' = {
        ...s,
        slotOwner: TAG_NONE,
        sessionMode: MODE_NONE,
        sessionImg: IMG_NONE,
        writtenSectors: 0,
        erasedSectors: 0,
        erasePending: false,
        eraseReq: NO_REQ,
        eraseRes: NO_RES,
        bootState: "boot",
        activeImg: s.dfuImg,
        dfuImg: s.activeImg,
        dfuComplete: true,
        stagedReady: false,
        lastSwapMode: MODE_NONE,
        reboots: s.reboots + 1,
        confirmAttempts: 0,
        lastConfirmOutcome: "none",
        hadRollbackRevert: true,
        unverifiedBootViolation: s.unverifiedBootViolation or badRevert,
        event: "reboot_revert"
      }
    } else {
      // Power loss mid-staging or normal reboot in `Boot`: existing `activeImg` boots safely.
      s' = {
        ...s,
        slotOwner: TAG_NONE,
        sessionMode: MODE_NONE,
        sessionImg: IMG_NONE,
        writtenSectors: 0,
        erasedSectors: 0,
        erasePending: false,
        eraseReq: NO_REQ,
        eraseRes: NO_RES,
        stagedReady: false,
        reboots: s.reboots + 1,
        confirmAttempts: 0,
        lastConfirmOutcome: "none",
        hadPowerLossMidStage: s.hadPowerLossMidStage or midStage,
        event: if (midStage) "power_loss_mid_stage" else "reboot_boot"
      }
    }
  }

  // `confirm_running_image` / `confirm_ota_with_retries` (bounded by `MAX_CONFIRM_RETRIES`).
  action confirmRunning(ok: bool): bool = all {
    s.slotOwner == TAG_NONE,
    s.bootState != "swap",
    if (s.bootState == "boot") {
      all {
        ok,
        s.lastConfirmOutcome != "already_valid",
        s' = {
          ...s,
          lastConfirmOutcome: "already_valid",
          event: "confirm_already_valid"
        }
      }
    } else {
      all {
        s.confirmAttempts < MAX_CONFIRM_RETRIES,
        if (ok) {
          s' = {
            ...s,
            bootState: "boot",
            confirmAttempts: 0,
            lastConfirmOutcome: "confirmed",
            hadRodieConfirm: s.hadRodieConfirm or (s.lastSwapMode == MODE_RODIE),
            hadSmpConfirm: s.hadSmpConfirm or (s.lastSwapMode == MODE_SMP),
            hadConfirmRetrySuccess: s.hadConfirmRetrySuccess or (s.confirmAttempts > 0),
            lastSwapMode: MODE_NONE,
            event: "confirm_ok"
          }
        } else {
          s' = {
            ...s,
            confirmAttempts: s.confirmAttempts + 1,
            lastConfirmOutcome: "failed",
            event: "confirm_retry_fail"
          }
        }
      }
    }
  }

  // Group mid-session fault/cancellation actions (including mid-staging power
  // loss) so TLC explores the exact same transition relation while random
  // simulation (`quint run`) balances forward progress against faults.
  action sessionFault = any {
    workerFinishErase(false),
    abortClean,
    cancelDropLease,
    all { s.slotOwner != TAG_NONE, powerLossOrReboot }
  }

  action step = any {
    { nondet tag = TRANSPORTS.oneOf(); nondet mode = MODES.oneOf(); beginOta(tag, mode) },
    workerFinishErase(true),
    consumeEraseResult,
    writeSector,
    finishRodie,
    finishSmpStaged,
    smpMarkPending,
    { nondet tag = TRANSPORTS.oneOf(); smpEraseStaged(tag) },
    sessionFault,
    all { s.slotOwner == TAG_NONE, powerLossOrReboot },
    confirmRunning(true),
    confirmRunning(false),
    all {
      s.slotOwner == TAG_NONE,
      not(s.eraseReq.valid),
      s.slotGen == MAX_GEN,
      s.reboots == MAX_REBOOTS,
      s' = s
    }
  }

  // =========================================================================
  // Safety invariants
  // =========================================================================

  invariant SlotExclusivityInv =
    not(s.dualOwnerViolation) and
    Set(TAG_NONE, TAG_BLE, TAG_IP).contains(s.slotOwner) and
    ((s.slotOwner == TAG_NONE) iff (
      s.sessionMode == MODE_NONE and
      s.sessionImg == IMG_NONE and
      s.writtenSectors == 0 and
      s.erasedSectors == 0 and
      not(s.erasePending)
    )) and
    ((s.slotOwner != TAG_NONE) implies (s.slotGen >= 1 and s.bootState == "boot"))

  invariant EraseFencingInv =
    not(s.staleEraseViolation) and
    s.writtenSectors <= s.erasedSectors and
    s.erasedSectors <= SECTORS and
    (s.eraseReq.valid implies (s.eraseReq.gen >= 1 and s.eraseReq.gen <= s.slotGen)) and
    (s.eraseRes.valid implies (s.eraseRes.gen >= 1 and s.eraseRes.gen <= s.slotGen))

  invariant RollbackSlotProtectionInv =
    not(s.rollbackClobberViolation) and
    ((s.bootState == "revert") implies (
      s.dfuComplete and
      VALID_IMGS.contains(s.dfuImg) and
      s.slotOwner == TAG_NONE
    ))

  invariant BootImageIntegrityInv =
    not(s.unverifiedBootViolation) and
    VALID_IMGS.contains(s.activeImg) and
    ((s.bootState == "swap") implies (
      s.dfuComplete and
      Set(IMG_BLE, IMG_IP).contains(s.dfuImg) and
      s.slotOwner == TAG_NONE
    ))

  invariant SmpStagedSeparationInv =
    ((s.stagedReady and s.bootState == "boot") implies (s.dfuComplete and s.slotOwner == TAG_NONE)) and
    ((s.sessionMode == MODE_SMP and s.slotOwner != TAG_NONE) implies (s.bootState == "boot"))

  // =========================================================================
  // Reachable witnesses (observations)
  // =========================================================================

  observation CompetingTransportBusy = s.event == "begin_busy"

  observation StaleEraseDiscarded = s.event == "stale_erase_discard"

  observation PowerLossMidStageSafe =
    s.event == "power_loss_mid_stage" and s.bootState == "boot" and VALID_IMGS.contains(s.activeImg)

  observation RodieUpgradeConfirmed =
    s.event == "confirm_ok" and s.hadRodieConfirm and s.bootState == "boot"

  observation SmpUpgradeConfirmed =
    s.event == "confirm_ok" and s.hadSmpConfirm and s.bootState == "boot"

  observation TrialRollbackRevert =
    s.event == "reboot_revert" and s.bootState == "boot" and s.hadRollbackRevert

  observation ConfirmAfterTransientRetry =
    s.event == "confirm_ok" and s.hadConfirmRetrySuccess and s.bootState == "boot"

  observation RevertBlocksNewOta =
    s.event == "begin_bad_state" and s.bootState == "revert"
}
