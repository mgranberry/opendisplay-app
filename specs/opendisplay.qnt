module opendisplay {
  import generated_constants.* from "./generated_constants"

  pure val first = 254
  pure val last = 257
  pure val frames = first.to(last)
  pure val sequenceSpace = 256
  pure val halfRange = 128
  pure val source = List(17, 91, 203, 46)
  pure val refusalFF = List(RESP_NACK, RESP_NACK)
  pure val refusal70 = List(RESP_NACK, CMD_DIRECT_WRITE_START)

  type Ack = { highest: int, bits: Set[int], origin: int }
  type State = {
    phase: str, locked: bool, challenge: int, verified: int,
    commitNonce: int, client: int, device: int, next: int, base: int,
    pending: Set[int], received: List[int], acks: Set[Ack], acked: Set[int],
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
      pending: Set(), received: List(-1, -1, -1, -1), acks: Set(), acked: Set(),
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
    s.phase == "idle", s.challenge > 0, s.verified == 0,
    s' = { ...s, verified: if (nonce == s.challenge) nonce else 0,
           event: if (nonce == s.challenge) "verified" else "bad proof" }
  }
  action otherWriter = all {
    s.phase == "idle", s.partial, s.etag == s.oldEtag,
    s' = { ...s, etag: 2, event: "other writer" }
  }
  action startPipe = all {
    s.phase == "idle", authorized,
    if (s.partial and s.oldEtag != s.etag)
      s' = { ...s, phase: "aborted", event: "stale etag",
             reply: List(RESP_NACK, CMD_PIPE_WRITE_START, OD_ERR_PIPE_START_ETAG_MISMATCH) }
    else
      s' = { ...s, phase: "pipe", event: "pipe start" }
  }
  action send = all {
    s.phase == "pipe", s.next <= last, s.next - s.base < window,
    s' = { ...s, next: s.next + 1, pending: s.pending.union(Set(s.next)), event: "send" }
  }
  action dropData(i) = all {
    s.phase == "pipe", s.pending.contains(i),
    s' = { ...s, pending: s.pending.exclude(Set(i)), event: "drop data" }
  }
  action retryData(i) = all {
    s.phase == "pipe", i >= s.base, i < s.next, not(s.acked.contains(i)),
    not(s.pending.contains(i)), s.retry < 2,
    s' = { ...s, pending: s.pending.union(Set(i)), retry: s.retry + 1, event: "retry" }
  }
  action receive(i) = all {
    s.phase == "pipe", s.pending.contains(i),
    val data = s.received.replaceAt(i - first, source[i - first])
    val highest = frames.filter(j => data[j - first] >= 0)
                        .fold(i, (a, b) => if (a > b) a else b)
    val bits = frames.filter(j => j < highest and highest - j <= PIPE_ACK_MASK_BITS
                                    and data[j - first] >= 0)
                     .map(j => highest - j - 1)
    s' = { ...s, pending: s.pending.exclude(Set(i)), received: data,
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
    s' = { ...s, acks: s.acks.exclude(Set(ack)), acked: allAcked, base: newBase,
           badAck: s.badAck or not(fresh.subseteq(originFrames)),
           event: if (s.acks.exists(other => other.origin < ack.origin)) "reordered notification"
                  else if (h < s.base) "stale notification" else "notification" }
  }
  action expire = all {
    s.phase == "pipe", s.locked, s.next > first,
    s' = { ...s, verified: 0, phase: "aborted", event: "auth expired",
           reply: List(RESP_ACK, CMD_PIPE_WRITE_DATA, RESP_AUTH_REQUIRED) }
  }
  action endPipe = all {
    s.phase == "pipe", s.base == last + 1, authorized,
    s' = { ...s, phase: "pipe end ack", commitNonce: s.verified,
           reply: List(RESP_ACK, CMD_PIPE_WRITE_END), event: "pipe end ack" }
  }

  action startDirect = all {
    s.phase == "idle", authorized,
    s' = { ...s, phase: "compressed direct start", event: "compressed direct start" }
  }
  action refuse(reply) = all {
    s.phase == "compressed direct start",
    s' = { ...s, phase: "rewind", refusal: reply, reply: reply, event: "compression refused" }
  }
  action restartRaw = all {
    s.phase == "rewind",
    s' = { ...s, phase: "raw direct", event: "restart raw" }
  }
  action endDirect = all {
    s.phase == "raw direct", authorized,
    s' = { ...s, phase: "direct complete", commitNonce: s.verified,
           reply: List(RESP_ACK, RESP_DIRECT_WRITE_REFRESH_SUCCESS), event: "direct complete" }
  }
  action step = any {
    challenge, finishAuth(0), finishAuth(1), otherWriter, startPipe, send, expire,
    endPipe, startDirect, refuse(refusalFF), refuse(refusal70), restartRaw, endDirect,
    { nondet i = frames.oneOf(); any { dropData(i), retryData(i), receive(i) } },
    { nondet ack = s.acks.oneOf(); notify(ack) },
    s' = s
  }

  invariant WindowBoundsInv = s.next - s.base <= window and window <= PIPE_ACK_MASK_BITS
  invariant Mod256SackUnambiguousInv = not(s.badAck) and
    s.acked.forall(i => i < s.next and s.received[i - first] >= 0)
  invariant ByteExactReconstructionInv = s.phase == "pipe end ack" implies s.received == source
  invariant AuthMonotonicityInv =
    (s.locked and (s.phase == "pipe end ack" or s.phase == "direct complete"))
    implies (s.commitNonce > 0 and s.commitNonce == s.challenge)

  observation Loss = s.event == "drop data"
  observation Retry = s.event == "retry"
  observation Reordered = s.event == "reordered notification"
  observation StaleEtag = s.event == "stale etag"
  observation Expired = s.event == "auth expired"
  observation PipeEnd = s.phase == "pipe end ack"
  observation LegacyFF = s.phase == "direct complete" and s.refusal == refusalFF
  observation Legacy70 = s.phase == "direct complete" and s.refusal == refusal70
}
