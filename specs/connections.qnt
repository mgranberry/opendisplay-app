// OD-102: Multi-connection display upload isolation model.
//
// Models two peers (A = 1, B = 2) with independent link lifetimes, monotonic
// connection generations, queued in-flight messages across disconnect/reconnect
// and handle reuse, per-connection authorization, upload ownership held through
// refresh, inactivity timeouts, and independently represented committed vs.
// staged image payloads.
//
// Finite bounds (full finite-state exploration under TLC):
//   - Peers: {1 (A), 2 (B)}
//   - Generations: 1..=3 (A starts at gen 1, B starts at gen 2; reconnect allocates gen 3)
//   - Pending message queue size: <= 2
//   - Logical clock ticks: 0..=2 (inactivity deadline = start_clock + 1)
//   - Committed payloads: 9 (initial), 1 (A), 2 (B)
module connections {
  pure val PEER_A = 1
  pure val PEER_B = 2
  pure val PEERS = Set(PEER_A, PEER_B)

  pure val INIT_IMG = 9
  pure val IMG_A = 1
  pure val IMG_B = 2

  pure val MAX_GEN = 3
  pure val MAX_PENDING = 2
  pure val MAX_CLOCK = 2

  pure def payloadFor(p: int): int = if (p == PEER_A) IMG_A else IMG_B

  type Message = { peer: int, gen: int, kind: str, payload: int }

  pure val NO_MSG: Message = { peer: 0, gen: 0, kind: "none", payload: 0 }

  type State = {
    // Independent per-peer link & auth state (indexed by peer id 1 or 2)
    connA: bool,
    connB: bool,
    genA: int,
    genB: int,
    authA: bool,
    authB: bool,
    nextGen: int,

    // Device display upload & refresh state
    phase: str,       // "idle" | "receiving" | "refreshing"
    ownerPeer: int,   // 0 when idle, else 1 or 2
    ownerGen: int,    // 0 when idle, else owning generation
    activeGrants: int,
    staged: int,      // 0 when empty, else IMG_A or IMG_B
    committed: int,   // INIT_IMG | IMG_A | IMG_B

    // Bounded inactivity clock
    clock: int,
    deadline: int,

    // Queued messages (provenance captured at enqueue time)
    pending: Set[Message],

    // Observable witness / invariant tracking
    lastDiscarded: Message,
    hadDisconnectAbort: bool,
    completedA: bool,
    completedB: bool,
    foreignViolation: bool,
    retiredViolation: bool,
    authViolation: bool,
    commitViolation: bool,
    event: str
  }

  var s: State

  pure def isConn(st: State, p: int): bool =
    if (p == PEER_A) st.connA else st.connB

  pure def curGen(st: State, p: int): int =
    if (p == PEER_A) st.genA else st.genB

  pure def isAuth(st: State, p: int): bool =
    if (p == PEER_A) st.authA else st.authB

  action init = s' = {
    connA: true,
    connB: true,
    genA: 1,
    genB: 2,
    authA: false,
    authB: false,
    nextGen: 2,
    phase: "idle",
    ownerPeer: 0,
    ownerGen: 0,
    activeGrants: 0,
    staged: 0,
    committed: INIT_IMG,
    clock: 0,
    deadline: 0,
    pending: Set(),
    lastDiscarded: NO_MSG,
    hadDisconnectAbort: false,
    completedA: false,
    completedB: false,
    foreignViolation: false,
    retiredViolation: false,
    authViolation: false,
    commitViolation: false,
    event: "init"
  }

  // Per-connection authentication (never shared across peers or reconnects).
  action authenticate(p: int): bool = all {
    isConn(s, p),
    not(isAuth(s, p)),
    s' = {
      ...s,
      authA: if (p == PEER_A) true else s.authA,
      authB: if (p == PEER_B) true else s.authB,
      event: "auth"
    }
  }

  // Enqueue a START, DATA, or END packet capturing (peer, current generation, payload)
  // at enqueue time so a later disconnect/reconnect leaves stale provenance in the queue.
  action enqueue(p: int, kind: str): bool = all {
    isConn(s, p),
    s.pending.size() < MAX_PENDING,
    val msg: Message = { peer: p, gen: curGen(s, p), kind: kind, payload: payloadFor(p) }
    all {
      not(s.pending.contains(msg)),
      s' = { ...s, pending: s.pending.union(Set(msg)), event: "enqueue" }
    }
  }

  // Deliver a queued message through the device's generation, auth, and ownership gates.
  action deliver(msg: Message): bool = all {
    s.pending.contains(msg),
    val rest = s.pending.exclude(Set(msg))
    val live = isConn(s, msg.peer) and msg.gen == curGen(s, msg.peer)
    val authed = live and isAuth(s, msg.peer)
    val isOwner = s.phase != "idle" and msg.peer == s.ownerPeer and msg.gen == s.ownerGen

    if (not(live)) {
      // Retired generation: always rejected even when idle.
      s' = {
        ...s,
        pending: rest,
        lastDiscarded: msg,
        event: "stale_discard"
      }
    } else if (not(authed)) {
      // Unauthenticated peer: denied even when idle.
      s' = {
        ...s,
        pending: rest,
        lastDiscarded: msg,
        event: "auth_denied"
      }
    } else if (msg.kind == "start") {
      if (isOwner and s.phase == "receiving") {
        // Same-owner replacement START while Receiving (`OD-203` `R11`):
        // abort prior staged upload and begin replacement frame under the same owner.
        s' = {
          ...s,
          pending: rest,
          staged: 0,
          deadline: s.clock + 1,
          retiredViolation: s.retiredViolation or not(live),
          authViolation: s.authViolation or not(authed),
          event: "start_replace"
        }
      } else if (s.phase != "idle") {
        // Competing foreign START or owner START while Refreshing -> pinned busy NACK, state unchanged.
        s' = {
          ...s,
          pending: rest,
          lastDiscarded: msg,
          event: "busy"
        }
      } else {
        s' = {
          ...s,
          pending: rest,
          phase: "receiving",
          ownerPeer: msg.peer,
          ownerGen: msg.gen,
          activeGrants: s.activeGrants + 1,
          staged: 0,
          deadline: s.clock + 1,
          retiredViolation: s.retiredViolation or not(live),
          authViolation: s.authViolation or not(authed),
          event: "start_grant"
        }
      }
    } else if (msg.kind == "data") {
      if (s.phase == "receiving" and isOwner and s.staged == 0) {
        s' = {
          ...s,
          pending: rest,
          staged: msg.payload,
          deadline: s.clock + 1,
          foreignViolation: s.foreignViolation or (msg.peer != s.ownerPeer),
          retiredViolation: s.retiredViolation or (msg.gen != s.ownerGen),
          authViolation: s.authViolation or not(authed),
          event: "data_accept"
        }
      } else {
        s' = {
          ...s,
          pending: rest,
          lastDiscarded: msg,
          event: "data_reject"
        }
      }
    } else {
      // msg.kind == "end"
      if (s.phase == "receiving" and isOwner and s.staged == payloadFor(s.ownerPeer)) {
        // END accepted -> enter refreshing while KEEPING ownership!
        s' = {
          ...s,
          pending: rest,
          phase: "refreshing",
          deadline: s.clock + 1,
          event: "end_refresh"
        }
      } else {
        s' = {
          ...s,
          pending: rest,
          lastDiscarded: msg,
          event: "end_reject"
        }
      }
    }
  }

  // Complete panel refresh for the active owner and publish staged image to committed.
  action completeRefresh(ok: bool): bool = all {
    s.phase == "refreshing",
    s.ownerPeer != 0,
    val expectedPayload = payloadFor(s.ownerPeer)
    val badCommit = ok and (s.staged != expectedPayload)
    val nextCommitted = if (ok) s.staged else s.committed
    s' = {
      ...s,
      phase: "idle",
      ownerPeer: 0,
      ownerGen: 0,
      activeGrants: s.activeGrants - 1,
      staged: 0,
      committed: nextCommitted,
      deadline: 0,
      completedA: s.completedA or (ok and s.ownerPeer == PEER_A),
      completedB: s.completedB or (ok and s.ownerPeer == PEER_B),
      commitViolation: s.commitViolation or badCommit,
      event: if (ok) "commit" else "refresh_fail"
    }
  }

  // Independent peer disconnect: retires that peer's generation, wipes its auth,
  // and aborts the upload ONLY if that peer is the active owner.
  action disconnect(p: int): bool = all {
    isConn(s, p),
    val owns = s.phase != "idle" and s.ownerPeer == p and s.ownerGen == curGen(s, p)
    s' = {
      ...s,
      connA: if (p == PEER_A) false else s.connA,
      connB: if (p == PEER_B) false else s.connB,
      genA: if (p == PEER_A) 0 else s.genA,
      genB: if (p == PEER_B) 0 else s.genB,
      authA: if (p == PEER_A) false else s.authA,
      authB: if (p == PEER_B) false else s.authB,
      phase: if (owns) "idle" else s.phase,
      ownerPeer: if (owns) 0 else s.ownerPeer,
      ownerGen: if (owns) 0 else s.ownerGen,
      activeGrants: if (owns) s.activeGrants - 1 else s.activeGrants,
      staged: if (owns) 0 else s.staged,
      deadline: if (owns) 0 else s.deadline,
      hadDisconnectAbort: s.hadDisconnectAbort or owns,
      event: if (owns) "disconnect_abort" else "disconnect_idle"
    }
  }

  // Independent peer reconnect (reusing the same peer slot/handle with a fresh
  // monotonic generation and clean unauthenticated state).
  action reconnect(p: int): bool = all {
    not(isConn(s, p)),
    s.nextGen < MAX_GEN,
    val newGen = s.nextGen + 1
    s' = {
      ...s,
      connA: if (p == PEER_A) true else s.connA,
      connB: if (p == PEER_B) true else s.connB,
      genA: if (p == PEER_A) newGen else s.genA,
      genB: if (p == PEER_B) newGen else s.genB,
      authA: if (p == PEER_A) false else s.authA,
      authB: if (p == PEER_B) false else s.authB,
      nextGen: newGen,
      event: "reconnect"
    }
  }

  // Monotonic clock tick and stalled-owner inactivity timeout.
  action tick: bool = all {
    s.clock < MAX_CLOCK,
    s' = { ...s, clock: s.clock + 1, event: "tick" }
  }

  action expireTimeout: bool = all {
    s.phase != "idle",
    s.clock >= s.deadline,
    s' = {
      ...s,
      phase: "idle",
      ownerPeer: 0,
      ownerGen: 0,
      activeGrants: s.activeGrants - 1,
      staged: 0,
      deadline: 0,
      event: "timeout_abort"
    }
  }

  action step = any {
    authenticate(PEER_A),
    authenticate(PEER_B),
    enqueue(PEER_A, "start"),
    enqueue(PEER_A, "data"),
    enqueue(PEER_A, "end"),
    enqueue(PEER_B, "start"),
    enqueue(PEER_B, "data"),
    enqueue(PEER_B, "end"),
    { nondet msg = s.pending.oneOf(); deliver(msg) },
    completeRefresh(true),
    completeRefresh(false),
    disconnect(PEER_A),
    disconnect(PEER_B),
    reconnect(PEER_A),
    reconnect(PEER_B),
    tick,
    expireTimeout,
    s' = s
  }

  // =========================================================================
  // Safety invariants
  // =========================================================================

  invariant ExclusiveOwnershipInv =
    s.activeGrants >= 0 and s.activeGrants <= 1 and
    (s.phase == "idle" iff (s.ownerPeer == 0 and s.ownerGen == 0 and s.activeGrants == 0)) and
    (s.phase != "idle" implies (PEERS.contains(s.ownerPeer) and s.ownerGen == curGen(s, s.ownerPeer)))

  invariant ForeignRequestIsolationInv = not(s.foreignViolation)

  invariant RetiredGenerationIsolationInv = not(s.retiredViolation)

  invariant CommitIntegrityInv =
    not(s.commitViolation) and
    Set(INIT_IMG, IMG_A, IMG_B).contains(s.committed)

  invariant AuthIsolationInv =
    not(s.authViolation) and
    (s.phase != "idle" implies isAuth(s, s.ownerPeer))

  // =========================================================================
  // Reachable witnesses (observations)
  // =========================================================================

  observation CompetingStart = s.event == "busy"

  observation StaleDiscard =
    s.event == "stale_discard" and
    s.lastDiscarded.gen != 0 and
    s.lastDiscarded.gen != curGen(s, s.lastDiscarded.peer)

  observation TakeoverAfterDisconnect =
    s.event == "commit" and s.hadDisconnectAbort and s.committed == IMG_B

  observation InterruptedUpload =
    s.event == "disconnect_abort" or s.event == "timeout_abort"

  observation BothClientsSuccess = s.completedA and s.completedB

  observation AuthDenied = s.event == "auth_denied"
}
