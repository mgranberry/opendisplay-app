// SEC2 physical claim window & multi-transport claiming model (`od-device::security`).
//
// Models the real production state machines:
//   - `ClaimWindow` / `BoardClaimWindow` (`crates/od-device/src/security/claim_window.rs`):
//     closed / open / reserved / expired states, monotonic window generations,
//     unique nonzero reservation tokens, and token-fenced release/consume.
//   - Two competing transports (`T_BLE = 1`, `T_IP = 2`) each running an independent
//     `LiveSec2Session` (`crates/od-device/src/security/sec2_live.rs`) over
//     `CMD_SEC_CLAIM` (`0x0055`: BEGIN -> NONCE -> CONFIRM / ABORT) and durable
//     `commit_claimed_security_config`.
//   - Competing reservations across BLE & IP, commit success vs. commit failure /
//     disconnect releasing the reservation without leaking ownership, physical
//     claim window expiry, physical reopen superseding an in-flight commit,
//     stale token fencing, key rotation, unclaim, and claimed/locked devices
//     rejecting unauthorized claims when the physical window is closed.
//
// Finite bounds (full finite-state exploration under TLC):
//   - Transports: {1 (BLE), 2 (IP)}
//   - Window generations: 1..=2
//   - Reservation tokens: 1..=3
//   - Logical clock ticks: 0..=3 (window duration = 2 ticks)
module sec2_claim {
  pure val T_BLE = 1
  pure val T_IP = 2
  pure val TRANSPORTS = Set(T_BLE, T_IP)

  pure val WINDOW_DURATION = 2
  pure val MAX_CLOCK = 3
  pure val MAX_GEN = 2
  pure val MAX_TOKEN = 3

  type TransportState = {
    phase: str,          // "idle" | "begin" | "nonce" | "committing"
    pendingGen: int,     // 0 when none, else window gen captured at CLAIM_BEGIN
    heldToken: int,      // 0 when none, else ClaimWindow token held during commit
    sessionActive: bool, // true after successful claim commit until disconnect/unclaim
    sessionKey: int      // 0 when inactive, else keyEpoch installed on this session
  }

  pure val IDLE_TRANSPORT: TransportState = {
    phase: "idle",
    pendingGen: 0,
    heldToken: 0,
    sessionActive: false,
    sessionKey: 0
  }

  type State = {
    // ClaimWindow / BoardClaimWindow state
    winGen: int,
    winDeadline: int,
    reservedToken: int,
    nextToken: int,
    clock: int,

    // Durable SecurityConfig state
    claimed: bool,
    ownerTransport: int,
    keyEpoch: int,

    // Independent per-transport LiveSec2Session state
    ble: TransportState,
    ip: TransportState,

    // Released or superseded token retained to exercise stale release/consume fencing
    staleToken: int,

    // Observable witness & invariant tracking
    lastTransport: int,
    lastErr: str,
    hadBusyReject: bool,
    hadUnauthorizedReject: bool,
    hadExpiryReject: bool,
    hadCommitFailureRelease: bool,
    hadDisconnectAbort: bool,
    hadStaleFence: bool,
    hadKeyRotation: bool,

    // Safety violation latches (must always remain false)
    unauthorizedCommitViolation: bool,
    dualReservationViolation: bool,
    staleFenceViolation: bool,
    sessionLeakViolation: bool,
    event: str
  }

  var s: State

  pure def windowActive(st: State): bool =
    st.winDeadline > 0 and st.clock < st.winDeadline and st.winGen > 0

  pure def windowExpired(st: State): bool =
    st.winDeadline > 0 and st.clock >= st.winDeadline

  pure def getTransport(st: State, t: int): TransportState =
    if (t == T_BLE) st.ble else st.ip

  pure def withTransport(st: State, t: int, ts: TransportState): State =
    if (t == T_BLE) { ...st, ble: ts } else { ...st, ip: ts }

  action init = s' = {
    winGen: 0,
    winDeadline: 0,
    reservedToken: 0,
    nextToken: 0,
    clock: 0,
    claimed: false,
    ownerTransport: 0,
    keyEpoch: 0,
    ble: IDLE_TRANSPORT,
    ip: IDLE_TRANSPORT,
    staleToken: 0,
    lastTransport: 0,
    lastErr: "none",
    hadBusyReject: false,
    hadUnauthorizedReject: false,
    hadExpiryReject: false,
    hadCommitFailureRelease: false,
    hadDisconnectAbort: false,
    hadStaleFence: false,
    hadKeyRotation: false,
    unauthorizedCommitViolation: false,
    dualReservationViolation: false,
    staleFenceViolation: false,
    sessionLeakViolation: false,
    event: "init"
  }

  // Physical button/gesture opens (or replaces) the bounded ClaimWindow.
  // Increments winGen, sets deadline = clock + WINDOW_DURATION, and clears any
  // prior reservedToken (superseding an in-flight commit from the old generation).
  action openWindow: bool = all {
    s.winGen < MAX_GEN,
    val nextGen = s.winGen + 1
    val nextStale = if (s.reservedToken != 0) s.reservedToken else s.staleToken
    s' = {
      ...s,
      winGen: nextGen,
      winDeadline: s.clock + WINDOW_DURATION,
      reservedToken: 0,
      staleToken: nextStale,
      lastTransport: 0,
      lastErr: "none",
      event: "open_window"
    }
  }

  // Explicit close of the physical ClaimWindow (`open(now, 0)`).
  action closeWindow: bool = all {
    s.winDeadline > 0,
    val nextStale = if (s.reservedToken != 0) s.reservedToken else s.staleToken
    s' = {
      ...s,
      winDeadline: 0,
      reservedToken: 0,
      staleToken: nextStale,
      lastTransport: 0,
      lastErr: "none",
      event: "close_window"
    }
  }

  // Monotonic second clock tick (bounded for finite-state TLC verification).
  action tick: bool = all {
    s.clock < MAX_CLOCK,
    s' = {
      ...s,
      clock: s.clock + 1,
      lastTransport: 0,
      lastErr: "none",
      event: "tick"
    }
  }

  // Transport sends `CMD_SEC_CLAIM` / `OD_SEC2_CLAIM_BEGIN`.
  // Succeeds iff the physical ClaimWindow is currently active; binds `pendingGen`.
  action claimBegin(t: int): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase == "idle",
      if (windowActive(s)) {
        val nextTs: TransportState = { ...ts, phase: "begin", pendingGen: s.winGen }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "none",
          event: "claim_begin"
        }
      } else {
        val nextTs: TransportState = { ...ts, phase: "idle", pendingGen: 0 }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "not_in_claim_mode",
          hadUnauthorizedReject: s.hadUnauthorizedReject or s.claimed,
          hadExpiryReject: s.hadExpiryReject or windowExpired(s),
          event: "claim_begin_reject"
        }
      }
    }
  }

  // Transport sends `CMD_SEC_CLAIM` / `OD_SEC2_CLAIM_NONCE`.
  // Requires the same active window generation captured at `CLAIM_BEGIN`.
  action claimNonce(t: int): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase == "begin",
      if (windowActive(s) and ts.pendingGen == s.winGen) {
        val nextTs: TransportState = { ...ts, phase: "nonce" }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "none",
          event: "claim_nonce"
        }
      } else {
        val nextTs: TransportState = { ...ts, phase: "idle", pendingGen: 0 }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "not_in_claim_mode",
          hadExpiryReject: s.hadExpiryReject or windowExpired(s),
          event: "claim_nonce_reject"
        }
      }
    }
  }

  // Transport sends `CMD_SEC_CLAIM` / `OD_SEC2_CLAIM_CONFIRM`.
  // Checks active matching generation, then calls `ClaimWindow::try_reserve`.
  // If already reserved by the competing transport, returns `OD_SEC_ERR_BUSY`.
  action claimConfirm(t: int): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase == "nonce",
      if (not(windowActive(s)) or ts.pendingGen != s.winGen) {
        val nextTs: TransportState = { ...ts, phase: "idle", pendingGen: 0 }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "not_in_claim_mode",
          hadExpiryReject: s.hadExpiryReject or windowExpired(s),
          event: "claim_confirm_reject"
        }
      } else if (s.reservedToken != 0) {
        val nextTs: TransportState = { ...ts, phase: "idle", pendingGen: 0 }
        s' = {
          ...withTransport(s, t, nextTs),
          lastTransport: t,
          lastErr: "busy",
          hadBusyReject: true,
          event: "claim_confirm_busy"
        }
      } else {
        all {
          s.nextToken < MAX_TOKEN,
          val tok = s.nextToken + 1
          val badDual = s.reservedToken != 0
          val badUnauth = not(windowActive(s)) or ts.pendingGen != s.winGen
          val nextTs: TransportState = { ...ts, phase: "committing", heldToken: tok }
          s' = {
            ...withTransport(s, t, nextTs),
            reservedToken: tok,
            nextToken: tok,
            lastTransport: t,
            lastErr: "none",
            dualReservationViolation: s.dualReservationViolation or badDual,
            unauthorizedCommitViolation: s.unauthorizedCommitViolation or badUnauth,
            event: "claim_confirm_reserve"
          }
        }
      }
    }
  }

  // Durable `commit_claimed_security_config` completes (`ok == true` or `false`).
  // On success: persists key, calls `consume_reservation(tok)` (closes window ONLY
  // if `tok` is still the active reservation), and installs session keys.
  // On failure: leaves durable config untouched, calls `release_reservation(tok)`
  // (releases ONLY if `tok` is still active), and does NOT install session keys.
  action commitFinish(t: int, ok: bool): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase == "committing",
      ts.heldToken != 0,
      val tok = ts.heldToken
      val matches = tok != 0 and s.reservedToken == tok
      if (ok) {
        val newEpoch = s.keyEpoch + 1
        val nextDeadline = if (matches) 0 else s.winDeadline
        val nextReserved = if (matches) 0 else s.reservedToken
        val nextTs: TransportState = {
          phase: "idle",
          pendingGen: 0,
          heldToken: 0,
          sessionActive: true,
          sessionKey: newEpoch
        }
        s' = {
          ...withTransport(s, t, nextTs),
          winDeadline: nextDeadline,
          reservedToken: nextReserved,
          claimed: true,
          ownerTransport: t,
          keyEpoch: newEpoch,
          lastTransport: t,
          lastErr: "none",
          hadKeyRotation: s.hadKeyRotation or s.claimed,
          hadStaleFence: s.hadStaleFence or not(matches),
          event: "commit_ok"
        }
      } else {
        val nextReserved = if (matches) 0 else s.reservedToken
        val nextTs: TransportState = {
          ...ts,
          phase: "idle",
          pendingGen: 0,
          heldToken: 0
        }
        s' = {
          ...withTransport(s, t, nextTs),
          reservedToken: nextReserved,
          staleToken: tok,
          lastTransport: t,
          lastErr: "commit_failed",
          hadCommitFailureRelease: true,
          hadStaleFence: s.hadStaleFence or not(matches),
          event: "commit_fail"
        }
      }
    }
  }

  // Transport sends `OD_SEC2_CLAIM_ABORT` / `OD_SEC2_CLAIM_EXIT` before commit.
  action claimAbort(t: int): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase == "begin" or ts.phase == "nonce",
      val nextTs: TransportState = { ...ts, phase: "idle", pendingGen: 0 }
      s' = {
        ...withTransport(s, t, nextTs),
        lastTransport: t,
        lastErr: "none",
        event: "claim_abort"
      }
    }
  }

  // Transport disconnects: wipes in-flight claim & active session keys, and if
  // this transport held a commit reservation, releases it via `release_reservation`
  // without leaking ownership or disturbing a newer window's reservation.
  action disconnect(t: int): bool = all {
    val ts = getTransport(s, t)
    all {
      ts.phase != "idle" or ts.sessionActive,
      val hadTok = ts.heldToken != 0
      val matches = hadTok and s.reservedToken == ts.heldToken
      val nextReserved = if (matches) 0 else s.reservedToken
      val nextStale = if (hadTok) ts.heldToken else s.staleToken
      s' = {
        ...withTransport(s, t, IDLE_TRANSPORT),
        reservedToken: nextReserved,
        staleToken: nextStale,
        lastTransport: t,
        lastErr: "none",
        hadDisconnectAbort: s.hadDisconnectAbort or hadTok,
        event: if (hadTok) "disconnect_abort" else "disconnect_idle"
      }
    }
  }

  // Stale/duplicate `release_reservation(staleToken)` or `consume_reservation(staleToken)`
  // arriving late after a retry or physical window reopen. Must be a strict no-op.
  action staleWindowOp(consume: bool): bool = all {
    s.staleToken != 0,
    s.staleToken != s.reservedToken,
    val tok = s.staleToken
    val matches = tok != 0 and s.reservedToken == tok
    val nextDeadline = if (consume and matches) 0 else s.winDeadline
    val nextReserved = if (matches) 0 else s.reservedToken
    val violated = (nextDeadline != s.winDeadline) or (nextReserved != s.reservedToken)
    s' = {
      ...s,
      winDeadline: nextDeadline,
      reservedToken: nextReserved,
      lastTransport: 0,
      lastErr: "none",
      hadStaleFence: true,
      staleFenceViolation: s.staleFenceViolation or violated,
      event: if (consume) "stale_consume" else "stale_release"
    }
  }

  // Factory reset / unclaim clears durable SecurityConfig and tears down all
  // active sessions and in-flight claim handshakes.
  action unclaim: bool = all {
    s.claimed,
    s.ble.phase != "committing",
    s.ip.phase != "committing",
    s' = {
      ...s,
      claimed: false,
      ownerTransport: 0,
      ble: IDLE_TRANSPORT,
      ip: IDLE_TRANSPORT,
      lastTransport: 0,
      lastErr: "none",
      event: "unclaim"
    }
  }

  action step = any {
    openWindow,
    closeWindow,
    tick,
    claimBegin(T_BLE),
    claimBegin(T_IP),
    claimNonce(T_BLE),
    claimNonce(T_IP),
    claimConfirm(T_BLE),
    claimConfirm(T_IP),
    commitFinish(T_BLE, true),
    commitFinish(T_BLE, false),
    commitFinish(T_IP, true),
    commitFinish(T_IP, false),
    claimAbort(T_BLE),
    claimAbort(T_IP),
    disconnect(T_BLE),
    disconnect(T_IP),
    staleWindowOp(true),
    staleWindowOp(false),
    unclaim,
    s' = s
  }

  // =========================================================================
  // Safety invariants
  // =========================================================================

  invariant WindowStateWellFormedInv =
    (s.winDeadline == 0 or s.winGen > 0) and
    (s.reservedToken == 0 or (s.winGen > 0 and s.winDeadline > 0)) and
    s.reservedToken <= s.nextToken

  invariant ExclusiveReservationInv =
    not(s.dualReservationViolation) and
    (s.reservedToken != 0 implies (
      ((s.ble.phase == "committing" and s.ble.heldToken == s.reservedToken) and
       not(s.ip.phase == "committing" and s.ip.heldToken == s.reservedToken))
      or
      ((s.ip.phase == "committing" and s.ip.heldToken == s.reservedToken) and
       not(s.ble.phase == "committing" and s.ble.heldToken == s.reservedToken))
    ))

  invariant NoUnauthorizedClaimInv =
    not(s.unauthorizedCommitViolation) and
    (s.claimed implies (s.keyEpoch > 0 and TRANSPORTS.contains(s.ownerTransport))) and
    (not(s.claimed) implies s.ownerTransport == 0)

  invariant TokenFencingInv =
    not(s.staleFenceViolation) and
    ((s.ble.phase == "committing" and s.ip.phase == "committing") implies
      s.ble.heldToken != s.ip.heldToken)

  invariant SessionIsolationInv =
    not(s.sessionLeakViolation) and
    (s.ble.sessionActive implies (s.claimed and s.ble.sessionKey > 0 and s.ble.sessionKey <= s.keyEpoch)) and
    (s.ip.sessionActive implies (s.claimed and s.ip.sessionKey > 0 and s.ip.sessionKey <= s.keyEpoch)) and
    (s.ble.phase == "idle" implies (s.ble.pendingGen == 0 and s.ble.heldToken == 0)) and
    (s.ip.phase == "idle" implies (s.ip.pendingGen == 0 and s.ip.heldToken == 0))

  // =========================================================================
  // Reachable witnesses (observations)
  // =========================================================================

  observation BleClaimSuccess =
    s.event == "commit_ok" and s.claimed and s.ownerTransport == T_BLE and s.ble.sessionActive

  observation CompetingBusyReject =
    s.event == "claim_confirm_busy" and s.hadBusyReject

  observation CommitFailureRecovery =
    s.event == "commit_ok" and s.hadCommitFailureRelease and s.claimed

  observation WindowExpiryReject =
    s.hadExpiryReject and
    (s.event == "claim_begin_reject" or s.event == "claim_nonce_reject" or s.event == "claim_confirm_reject")

  observation UnauthorizedLockedReject =
    s.claimed and s.winDeadline == 0 and s.event == "claim_begin_reject" and s.hadUnauthorizedReject

  observation DisconnectReleasesReservation =
    s.event == "disconnect_abort" and s.hadDisconnectAbort and s.reservedToken == 0

  observation StaleTokenFenced =
    s.hadStaleFence and (s.event == "stale_consume" or s.event == "stale_release")

  observation KeyRotation =
    s.event == "commit_ok" and s.hadKeyRotation and s.keyEpoch >= 2
}
