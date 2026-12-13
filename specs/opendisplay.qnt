module opendisplay {
  import generated_constants.* from "./generated_constants"

  pure val first = 255
  pure val last = 256
  pure val frames = first.to(last)
  pure val sequenceSpace = 256
  pure val halfRange = 128
  pure val source = List(17, 91)
  pure val refusalFF = List(RESP_NACK, RESP_NACK)
  pure val refusal70 = List(RESP_NACK, CMD_DIRECT_WRITE_START)

  type Packet = { seq: int, byte: int }
  type Ack = { highest: int, bits: Set[int], origin: int }
  type State = {
    phase: str, locked: bool, challenge: int, verified: int,
    commitNonce: int, client: int, device: int, next: int, base: int,
    pending: Set[Packet], retained: Set[Packet], cursor: int, raw: List[int],
    lost: bool, proof: int, expired: bool, lastAck: int, deliveredAck: Ack, selected: Packet, received: List[int], acks: Set[Ack], acked: Set[int],
    badAck: bool, etag: int, oldEtag: int, partial: bool, retry: int,
    refusal: List[int], reply: List[int], event: str
  }
  var s: State

  action init = {
    nondet locked = Set(false, true).oneOf()
    nondet client = Set(1, 2, 3).oneOf()
    nondet device = Set(1, 2, 3).oneOf()
    nondet partial = Set(false, true).oneOf()
    s' = {
      phase: "idle", locked: locked, challenge: 0, verified: 0,
      commitNonce: 0, client: client, device: device, next: first, base: first,
      pending: Set(), retained: Set(), cursor: 0, raw: List(),
      lost: false, proof: 0, expired: false, lastAck: -1, deliveredAck: { highest: -1, bits: Set(), origin: -1 }, selected: { seq: -1, byte: -1 }, received: List(-1, -1), acks: Set(), acked: Set(),
      badAck: false, etag: 1, oldEtag: 1, partial: partial, retry: 0,
      refusal: List(), reply: List(), event: "init"
    }
  }

  val window = if (s.client < s.device) s.client else s.device
  val authorized = not(s.locked) or (s.challenge > 0 and s.verified == s.challenge)

  action challenge = all {
    s.phase == "idle", s.locked, s.challenge == 0,
    s' = { ...s, challenge: 1, event: "challenge" }
  }
  action finishAuth(nonce) = all {
    (s.phase == "idle" or s.phase == "tag pending"), s.challenge > 0, s.verified == 0, nonce <= s.challenge,
    s' = { ...s, verified: if (nonce == s.challenge) nonce else 0,
           proof: if (nonce == s.challenge) nonce else s.proof,
           event: if (nonce == s.challenge) "verified" else "bad proof" }
  }
  action otherWriter = all {
    s.phase == "idle", s.partial, s.etag == s.oldEtag,
    s' = { ...s, etag: 2, event: "other writer" }
  }
  action startPipe = all {
    s.phase == "idle", authorized,
    if (s.partial and s.oldEtag != s.etag)
      s' = { ...s, phase: "replan", event: "stale etag",
             reply: List(RESP_NACK, CMD_PIPE_WRITE_START, OD_ERR_PIPE_START_ETAG_MISMATCH) }
    else
      s' = { ...s, phase: "pipe", event: "pipe start" }
  }
  action send = all {
    s.phase == "pipe", s.next <= last, s.next - s.base < window,
    val packet = { seq: s.next % sequenceSpace, byte: source[s.next - first] }
    s' = { ...s, next: s.next + 1, pending: s.pending.union(Set(packet)),
           retained: s.retained.union(Set(packet)), selected: packet, event: "send" }
  }
  action dropData(packet) = all {
    s.phase == "pipe", s.pending.contains(packet),
    s' = { ...s, pending: s.pending.exclude(Set(packet)), selected: packet, lost: true, event: "drop data" }
  }
  action retryData(i, packet) = all {
    s.phase == "pipe", i >= s.base, i < s.next, not(s.acked.contains(i)), s.retry < 2,
    s.retained.contains(packet),
    packet.seq == i % sequenceSpace, not(s.pending.contains(packet)),
    s' = { ...s, pending: s.pending.union(Set(packet)), selected: packet,
           retry: s.retry + 1, event: "retry" }
  }
  action receive(packet) = all {
    s.phase == "pipe", s.pending.contains(packet),
    val i = resolve(packet.seq, first)
    val data = s.received.replaceAt(i - first, packet.byte)
    val highest = frames.filter(j => data[j - first] >= 0)
                        .fold(i, (a, b) => if (a > b) a else b)
    val bits = frames.filter(j => j < highest and highest - j <= PIPE_ACK_MASK_BITS
                                    and data[j - first] >= 0)
                     .map(j => highest - j - 1)
    s' = { ...s, pending: s.pending.exclude(Set(packet)), selected: packet, received: data,
           acks: s.acks.union(Set({ highest: highest % sequenceSpace, bits: bits, origin: highest })),
           event: "receive" }
  }

  pure def resolve(seq, base) = {
    val delta = (seq + sequenceSpace - (base % sequenceSpace)) % sequenceSpace
    base + (if (delta > halfRange) delta - sequenceSpace else delta)
  }
  action notify(ack) = all {
    s.phase == "pipe",
    val h = resolve(ack.highest, s.base)
    val represented = ack.bits.map(bit => h - 1 - bit).union(Set(h))
    val fresh = if (h >= s.base and h < s.next)
      represented.filter(i => i >= s.base and i < s.next) else Set()
    val allAcked = s.acked.union(fresh)
    val newBase = frames.filter(i => i >= s.base and i < s.next and not(allAcked.contains(i)))
                        .fold(s.next, (a, b) => if (a < b) a else b)
    val originFrames = ack.bits.map(bit => ack.origin - 1 - bit).union(Set(ack.origin))
    val future = h >= s.next
    s' = { ...s, acks: s.acks.exclude(Set(ack)), acked: allAcked, base: newBase,
           badAck: s.badAck or not(fresh.subseteq(originFrames)) or (future and fresh.size() > 0), lastAck: if (future) s.lastAck else ack.origin, deliveredAck: ack,
           event: if (future) "future notification"
                  else if (s.lastAck > ack.origin) "reordered notification"
                  else if (h < s.base) "stale notification" else "notification" }
  }
  action expire = all {
    s.phase == "pipe", s.locked, s.next > first, not(s.expired),
    s' = { ...s, phase: "aborted", verified: 0, challenge: 2, expired: true, event: "auth expired",
           reply: List(RESP_ACK, CMD_PIPE_WRITE_DATA, RESP_AUTH_REQUIRED) }
  }
  // Model an independently pending tag-side commit after a client abort.
  action pendingTagCommit = all {
    s.phase == "aborted", s.expired, s.base == last + 1,
    s' = { ...s, phase: "tag pending", event: "tag commit pending" }
  }
  action tagCommit = all {
    s.phase == "tag pending", authorized,
    s' = { ...s, phase: "pipe end ack", commitNonce: s.proof, event: "tag commit" }
  }
  action endPipe = all {
    s.phase == "pipe", s.base == last + 1, authorized,
    s' = { ...s, phase: "pipe end ack", commitNonce: s.proof,
           reply: List(RESP_ACK, CMD_PIPE_WRITE_END), event: "pipe end ack" }
  }

  action startDirect = all {
    s.phase == "idle", authorized,
    s' = { ...s, phase: "compressed direct start", cursor: 1, event: "compressed direct start" }
  }
  action refuse(reply) = all {
    s.phase == "compressed direct start",
    s' = { ...s, phase: "rewind", refusal: reply, reply: reply, event: "compression refused" }
  }
  action restartRaw = all {
    s.phase == "rewind",
    s' = { ...s, phase: "raw direct", cursor: 0, event: "restart raw" }
  }
  action rawData = all {
    s.phase == "raw direct", s.cursor < source.length(),
    s' = { ...s, cursor: s.cursor + 1, raw: s.raw.append(source[s.cursor]), event: "raw data" }
  }
  action pipeRefresh = all {
    s.phase == "pipe end ack",
    s' = { ...s, phase: "pipe complete", reply: List(RESP_ACK, RESP_DIRECT_WRITE_REFRESH_SUCCESS),
           event: "pipe refresh" }
  }
  action deniedEnd = all {
    s.phase == "tag pending", not(authorized),
    s' = { ...s, phase: "aborted", event: "end denied",
           reply: List(RESP_ACK, CMD_PIPE_WRITE_END, RESP_AUTH_REQUIRED) }
  }
  action endDirect = all {
    s.phase == "raw direct", authorized, s.cursor == source.length(),
    s' = { ...s, phase: "direct complete", commitNonce: s.proof,
           reply: List(RESP_ACK, RESP_DIRECT_WRITE_REFRESH_SUCCESS), event: "direct complete" }
  }
  action step = any {
    challenge, finishAuth(0), finishAuth(1), finishAuth(2), otherWriter, startPipe, send, expire,
    endPipe, pipeRefresh, pendingTagCommit, tagCommit, deniedEnd, startDirect, refuse(refusalFF), refuse(refusal70), restartRaw, rawData, endDirect,
    { nondet i = frames.oneOf(); nondet packet = s.retained.oneOf(); retryData(i, packet) },
    { nondet packet = s.pending.oneOf(); any { dropData(packet), receive(packet) } },
    { nondet ack = s.acks.oneOf(); notify(ack) },
    all {
      s.base < s.next, s.next <= last,
      notify({ highest: s.next % sequenceSpace, bits: Set(0), origin: s.next })
    },
    s' = s
  }

  invariant WindowBoundsInv = s.next - s.base <= window and window <= PIPE_ACK_MASK_BITS
  invariant Mod256SackUnambiguousInv = not(s.badAck) and
    s.acked.forall(i => i < s.next and s.received[i - first] >= 0)
  invariant ByteExactReconstructionInv = (s.phase == "pipe end ack" or s.phase == "pipe complete") implies s.received == source
  invariant RawReplayInv = s.phase == "direct complete" implies s.raw == source
  invariant AuthMonotonicityInv =
    (s.locked and (s.phase == "pipe end ack" or s.phase == "pipe complete" or s.phase == "direct complete"))
    implies (s.commitNonce > 0 and s.commitNonce == s.challenge)

  observation LockedCommit = s.locked and not(s.expired) and s.phase == "pipe end ack"
  observation DeniedEnd = s.event == "end denied"
  observation Recovered = s.phase == "pipe end ack" and s.retry > 0 and s.lost
  observation FutureAck = s.event == "future notification"
  observation Loss = s.event == "drop data"
  observation Retry = s.event == "retry"
  observation Reordered = s.event == "reordered notification" and not(s.expired)
  observation StaleEtag = s.event == "stale etag"
  observation Expired = s.event == "auth expired"
  observation PipeEnd = s.phase == "pipe end ack"
  observation LegacyFF = s.phase == "direct complete" and s.refusal == refusalFF
  observation Legacy70 = s.phase == "direct complete" and s.refusal == refusal70
}
