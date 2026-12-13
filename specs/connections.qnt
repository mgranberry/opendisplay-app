module connections {
  type Message = { connection: int, generation: int, kind: str }
  type State = {
    generation: int, connected: bool, owner: int, active: bool,
    pending: Set[Message], received: int, completed: int,
    contaminated: bool, rejected: bool, stale: bool, event: str
  }
  var s: State

  action init = s' = {
    generation: 1, connected: true, owner: 0, active: false,
    pending: Set(), received: 0, completed: 0,
    contaminated: false, rejected: false, stale: false, event: "init"
  }

  action start(connection) = all {
    s.connected,
    if (s.active)
      s' = { ...s, rejected: true, event: "busy" }
    else
      s' = { ...s, owner: connection, active: true, received: 0, event: "start" }
  }

  action enqueue(connection) = all {
    s.connected, s.pending.size() < 2,
    s' = { ...s, pending: s.pending.union(Set({
      connection: connection, generation: s.generation, kind: "data"
    })), event: "enqueue" }
  }

  action deliver(message) = all {
    s.pending.contains(message),
    val accept = s.connected and s.active and message.generation == s.generation
                 and message.connection == s.owner and s.received == 0
    s' = { ...s, pending: s.pending.exclude(Set(message)),
      received: if (accept) s.received + 1 else s.received,
      contaminated: s.contaminated or (accept and
        (message.generation != s.generation or message.connection != s.owner)),
      stale: s.stale or message.generation != s.generation,
      event: if (accept) "accept" else "discard" }
  }

  action disconnect = all {
    s.connected,
    s' = { ...s, connected: false, active: false, owner: 0, received: 0,
           event: "disconnect" }
  }

  action reconnect = all {
    not(s.connected), s.generation < 2,
    s' = { ...s, connected: true, generation: s.generation + 1, event: "reconnect" }
  }

  action commit(connection) = all {
    s.active, connection == s.owner, s.received == 1, s.completed < 2,
    s' = { ...s, active: false, owner: 0, completed: s.completed + 1,
           received: 0, event: "commit" }
  }

  action step = any {
    start(1), start(2), enqueue(1), enqueue(2), disconnect, reconnect,
    commit(1), commit(2),
    { nondet message = s.pending.oneOf(); deliver(message) },
    s' = s
  }

  invariant GenerationIsolationInv = not(s.contaminated)
  invariant OwnerInv = s.active implies (s.owner == 1 or s.owner == 2)
  observation CompetingStart = s.event == "busy"
  observation StaleDiscard = s.event == "discard" and s.stale
  observation Success = s.event == "commit"
}
