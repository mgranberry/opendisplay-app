//! Bounded sender-side PIPE selective-ACK tracking.

use crate::generated::wire_constants as wire;

/// Number of distinct PIPE DATA sequence values.
/// Half the modulo-256 sequence space; the Python reference treats delta 128 as forward.
const SEQUENCE_HALF_RANGE: u8 = 128;
/// PIPE START's pinned protocol ceiling for the negotiated window (1..=32).
pub const MAX_SACK_WINDOW: usize = 32;
const ACK_BITMAP_WORD_BITS: usize = u32::BITS as usize;
/// Maximum number of active indices represented by the local sent/ACK bitmaps.
const WINDOW_BITMAP_WORDS: usize = MAX_SACK_WINDOW / ACK_BITMAP_WORD_BITS;
/// Pinned Python retry budget multiplier for the negotiated window.
const RETRY_BUDGET_WINDOW_MULTIPLIER: u32 = 3;
/// Denominator for the pinned Python retry budget's half-transfer fraction.
const RETRY_BUDGET_FRACTION_DENOMINATOR: u32 = 2;
/// Retry-counter values stored in four-bit slots. The sentinel uses three bits.
const RETRY_STATE_NEVER_SENT: u8 = 0b0111;
const RETRY_STATE_JUST_SENT: u8 = 0;
const RETRY_STATE_ONE_ACK: u8 = 1;
const RETRY_COUNTER_BITS: usize = 4;
const RETRY_COUNTERS_PER_BYTE: usize = u8::BITS as usize / RETRY_COUNTER_BITS;
const RETRY_COUNTER_BYTES: usize = MAX_SACK_WINDOW / RETRY_COUNTERS_PER_BYTE;
const RETRY_COUNTER_MASK: u8 = (1 << RETRY_COUNTER_BITS) - 1;
const INITIAL_RETRY_COUNTER_BYTE: u8 =
    RETRY_STATE_NEVER_SENT | (RETRY_STATE_NEVER_SENT << RETRY_COUNTER_BITS);

#[cfg(kani)]
mod proofs;

/// Monotonic frame position. Its low byte is the PIPE wire sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FrameIndex(u32);

impl FrameIndex {
    pub const fn logical(self) -> u32 {
        self.0
    }

    pub const fn sequence(self) -> u8 {
        self.0 as u8
    }

    pub(crate) const fn from_logical(val: u32) -> Self {
        Self(val)
    }
}

/// Resolve the highest-seen sequence and 32-bit ACK mask to logical indices.
///
/// The mask is the numeric value of the little-endian wire `u32`. The highest
/// sequence is implicitly acknowledged; mask bit `i` acknowledges the sequence
/// `highest_seen - 1 - i`, per pinned `opendisplay_structs.h` (3b118806). Mapping follows
/// pinned `py-opendisplay` semantics (f4065cf):
/// compare against `window_base % 256` and interpret deltas greater than 128 as
/// negative. The iterator yields at most 33 indices and never allocates.
pub fn acked_indexes(highest_seen: u8, ack_mask: u32, window_base: u32) -> AckedIndexes {
    let highest_logical = resolve_highest(highest_seen, window_base);

    AckedIndexes {
        highest_logical,
        highest_yielded: false,
        ack_mask,
    }
}

#[derive(Clone, Copy)]
enum LogicalIndex {
    InRange(u32),
    BeforeZero,
    AfterMax(u32),
}

fn resolve_highest(highest_seen: u8, window_base: u32) -> LogicalIndex {
    let base_sequence = window_base as u8;
    let forward_delta = highest_seen.wrapping_sub(base_sequence);
    if forward_delta > SEQUENCE_HALF_RANGE {
        let distance_back = u32::from(base_sequence.wrapping_sub(highest_seen));
        match window_base.checked_sub(distance_back) {
            Some(index) => LogicalIndex::InRange(index),
            None => LogicalIndex::BeforeZero,
        }
    } else {
        let distance_forward = u32::from(forward_delta);
        match window_base.checked_add(distance_forward) {
            Some(index) => LogicalIndex::InRange(index),
            None => LogicalIndex::AfterMax(distance_forward - (u32::MAX - window_base)),
        }
    }
}

/// Allocation-free iterator returned by [`acked_indexes`].
pub struct AckedIndexes {
    highest_logical: LogicalIndex,
    highest_yielded: bool,
    ack_mask: u32,
}

impl Iterator for AckedIndexes {
    type Item = FrameIndex;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.highest_yielded {
            self.highest_yielded = true;
            if let LogicalIndex::InRange(highest) = self.highest_logical {
                return Some(FrameIndex(highest));
            }
        }

        while self.ack_mask != 0 {
            let mask_bit = self.ack_mask.trailing_zeros();
            self.ack_mask &= self.ack_mask - 1;
            let distance_below_highest = mask_bit + 1;
            let index = match self.highest_logical {
                LogicalIndex::InRange(highest) => highest.checked_sub(distance_below_highest),
                LogicalIndex::BeforeZero => None,
                LogicalIndex::AfterMax(distance_above_max) => {
                    if distance_below_highest >= distance_above_max {
                        Some(u32::MAX - (distance_below_highest - distance_above_max))
                    } else {
                        None
                    }
                }
            };
            if let Some(index) = index {
                return Some(FrameIndex(index));
            }
            // Out-of-range logical indices cannot be sent by this API.
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(wire::PIPE_ACK_MASK_BITS as usize + 1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SackClassification {
    Stale,
    Active,
    Future,
}

struct RecordedSack {
    newly_acked: u8,
    accepted: bool,
}

/// Failure to configure or advance bounded SACK sender state.
///
/// `RetryBudgetExceeded` is terminal for the transfer. ACK state may already have
/// advanced when it is returned; discard the window and abort rather than retrying
/// with the same instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SackError {
    ZeroWindow,
    WindowTooLarge,
    RetryBudgetExceeded,
    IndexExhausted,
}

/// A bounded set of logical frame indices the caller should resend.
///
/// The range never exceeds the negotiated window. Selective plans contain only
/// holes; rewind plans contain the full active range, including selectively ACKed
/// frames, matching the pinned Python client's fallback when bit 0 of the START
/// response is clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetransmitPlan {
    start: u32,
    end_exclusive: u32,
    selected: [u32; WINDOW_BITMAP_WORDS],
    selective: bool,
}

impl RetransmitPlan {
    const fn empty(at: u32) -> Self {
        Self {
            start: at,
            end_exclusive: at,
            selected: [0; WINDOW_BITMAP_WORDS],
            selective: true,
        }
    }

    fn rewind(start: u32, end_exclusive: u32) -> Self {
        Self {
            start,
            end_exclusive,
            selected: [0; WINDOW_BITMAP_WORDS],
            selective: false,
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Number of frame IDs in this bounded plan.
    pub fn len(self) -> usize {
        if !self.selective {
            return (self.end_exclusive - self.start) as usize;
        }
        self.selected
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    fn retry_cost(self) -> usize {
        if self.is_empty() {
            0
        } else if self.selective {
            self.len()
        } else {
            // The pinned Python sender counts a rewind as one retry event,
            // regardless of how many frames the caller resends from the plan.
            1
        }
    }

    /// First frame ID in this bounded plan, or `None` if empty.
    pub const fn first(self) -> Option<FrameIndex> {
        let raw_len = self.end_exclusive.saturating_sub(self.start);
        let plan_len = if raw_len > MAX_SACK_WINDOW as u32 {
            MAX_SACK_WINDOW as u32
        } else {
            raw_len
        };
        if plan_len == 0 {
            return None;
        }
        if !self.selective {
            return Some(FrameIndex(self.start));
        }
        let bits = self.selected[0];
        if bits == 0 {
            return None;
        }
        let offset = bits.trailing_zeros();
        if offset >= plan_len {
            return None;
        }
        Some(FrameIndex(self.start + offset))
    }

    /// Iterate over the frame IDs in ascending logical order.
    pub const fn iter(self) -> RetransmitIter {
        RetransmitIter {
            plan: self,
            next_offset: 0,
        }
    }
}

/// Iterator over a [`RetransmitPlan`].
pub struct RetransmitIter {
    plan: RetransmitPlan,
    next_offset: u32,
}

impl Iterator for RetransmitIter {
    type Item = FrameIndex;

    fn next(&mut self) -> Option<Self::Item> {
        let plan_len = self
            .plan
            .end_exclusive
            .saturating_sub(self.plan.start)
            .min(MAX_SACK_WINDOW as u32);
        if self.next_offset >= plan_len {
            return None;
        }
        if !self.plan.selective {
            let offset = self.next_offset;
            self.next_offset = offset + 1;
            return Some(FrameIndex(self.plan.start + offset));
        }
        let remaining_bits = self.plan.selected[0] >> self.next_offset;
        if remaining_bits == 0 {
            self.next_offset = plan_len;
            return None;
        }
        let offset = self.next_offset + remaining_bits.trailing_zeros();
        if offset >= plan_len {
            self.next_offset = plan_len;
            return None;
        }
        self.next_offset = offset + 1;
        Some(FrameIndex(self.plan.start + offset))
    }
}

/// Result of applying one PIPE SACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SackUpdate {
    /// Number of previously unacknowledged active frames newly acknowledged.
    pub newly_acked: u8,
    /// Number of contiguous frames retired from the front of the window.
    pub base_advanced: u8,
    /// Lowest logical index that remains unacknowledged.
    pub window_base: FrameIndex,
    /// Bounded retransmissions requested by this ACK.
    pub retransmit: RetransmitPlan,
}

/// Caller-owned sender bookkeeping for one PIPE transfer.
///
/// Payload bytes are deliberately not stored here. Keep each in-flight frame in
/// caller-owned storage until it is retired, or provide a repeatable source that
/// can reconstruct the exact payload for a [`FrameIndex`]. Process each returned
/// retransmit plan before applying the next ACK. A transport write failure should
/// abort the transfer; reserved frame IDs are treated as possibly received.
///
/// The wire SACK carries no sequence epoch. Before reserving logical frame `H + 256`,
/// the transport must ensure any SACK whose true highest frame is `H` has been
/// delivered or discarded. The same rule applies across transfers. Such an old SACK
/// is indistinguishable from a current one once the sequence value is reused. The
/// 32-frame negotiated cap lies within the modulo half-range, but does not add an
/// epoch to the wire.
#[derive(Debug)]
pub struct SackWindow {
    window_base: u32,
    next_to_send: u32,
    window_limit: u8,
    retry_budget: u32,
    retries_scheduled: u32,
    acked: [u32; WINDOW_BITMAP_WORDS],
    retry_ack_counters: [u8; RETRY_COUNTER_BYTES],
}

impl SackWindow {
    /// Start a transfer with the negotiated active-window size and resend budget.
    ///
    /// `window_limit` must be in `1..=32`, matching PIPE START negotiation.
    pub fn new(window_limit: u8, retry_budget: u32) -> Result<Self, SackError> {
        if window_limit == 0 {
            return Err(SackError::ZeroWindow);
        }
        if usize::from(window_limit) > MAX_SACK_WINDOW {
            return Err(SackError::WindowTooLarge);
        }
        Ok(Self {
            window_base: 0,
            next_to_send: 0,
            window_limit,
            retry_budget,
            retries_scheduled: 0,
            acked: [0; WINDOW_BITMAP_WORDS],
            retry_ack_counters: [INITIAL_RETRY_COUNTER_BYTE; RETRY_COUNTER_BYTES],
        })
    }

    #[cfg(kani)]
    pub(crate) const fn kani_at_base(window_limit: u8, retry_budget: u32, base: u32) -> Self {
        Self {
            window_base: base,
            next_to_send: base,
            window_limit,
            retry_budget,
            retries_scheduled: 0,
            acked: [0; WINDOW_BITMAP_WORDS],
            retry_ack_counters: [INITIAL_RETRY_COUNTER_BYTE; RETRY_COUNTER_BYTES],
        }
    }

    pub const fn window_base(&self) -> FrameIndex {
        FrameIndex(self.window_base)
    }

    pub const fn next_to_send(&self) -> FrameIndex {
        FrameIndex(self.next_to_send)
    }

    pub const fn in_flight(&self) -> u8 {
        (self.next_to_send - self.window_base) as u8
    }

    pub const fn retries_scheduled(&self) -> u32 {
        self.retries_scheduled
    }

    pub const fn retries_remaining(&self) -> u32 {
        self.retry_budget - self.retries_scheduled
    }

    pub(crate) const fn peek_next(&self) -> Result<Option<FrameIndex>, SackError> {
        if self.next_to_send - self.window_base >= self.window_limit as u32 {
            return Ok(None);
        }
        if self.next_to_send == u32::MAX {
            return Err(SackError::IndexExhausted);
        }
        Ok(Some(FrameIndex(self.next_to_send)))
    }

    /// Reserve the next never-sent frame if negotiated window credit is available.
    ///
    /// The sequence number is `FrameIndex::sequence()`. Reserve before writing to
    /// an async or synchronous transport so an immediately received ACK is valid.
    /// If the transport write fails, abort this transfer instead of rolling back.
    pub fn reserve_next(&mut self) -> Result<Option<FrameIndex>, SackError> {
        let Some(reserved) = self.peek_next()? else {
            return Ok(None);
        };
        let after_reserved = reserved.0 + 1;
        self.clear_acked(reserved);
        self.set_retry_state(reserved, RETRY_STATE_NEVER_SENT);
        self.next_to_send = after_reserved;
        Ok(Some(reserved))
    }

    /// Apply a SACK. `ack_mask` is the little-endian wire field decoded as `u32`.
    ///
    /// Stale indices below `window_base` and future indices at or beyond
    /// `next_to_send` are ignored. Gaps below a valid highest ACK are returned as
    /// selective resends. A duplicate hole ACK waits two later ACKs between
    /// repeated retransmissions, matching `PIPE_RETX_ACK_SPACING` in the pinned
    /// `py-opendisplay` client. If selective repeat was not negotiated, any gap
    /// returns the whole active range as a rewind plan.
    pub fn apply_sack(
        &mut self,
        highest_seen: u8,
        ack_mask: u32,
        selective_repeat: bool,
    ) -> Result<SackUpdate, SackError> {
        let old_base = self.window_base;
        let recorded = self.record_sack(highest_seen, ack_mask);

        self.advance_acked_prefix();

        let retransmit = self.plan_retransmit(recorded.accepted, selective_repeat);
        self.charge_retry_budget(retransmit.retry_cost())?;

        Ok(SackUpdate {
            newly_acked: recorded.newly_acked,
            base_advanced: (self.window_base - old_base) as u8,
            window_base: FrameIndex(self.window_base),
            retransmit,
        })
    }

    fn plan_retransmit(&mut self, accepted_sack: bool, selective_repeat: bool) -> RetransmitPlan {
        let mut selective_holes = [0u32; WINDOW_BITMAP_WORDS];
        let mut holes_found = false;
        // The Python sender retains out-of-order ACKs across SACKs. Use the
        // highest accumulated ACK so reordered packets still age each hole.
        let in_flight = (self.next_to_send - self.window_base).min(u32::from(self.window_limit));
        let mut highest_valid_ack = None;
        if accepted_sack {
            for rev in 0..self.window_limit {
                let rev_u32 = u32::from(rev);
                if rev_u32 >= in_flight {
                    break;
                }
                let offset = in_flight - 1 - rev_u32;
                let logical_index = self.window_base + offset;
                if self.is_acked(FrameIndex(logical_index)) {
                    highest_valid_ack = Some(logical_index);
                    break;
                }
            }
        }
        if let Some(highest_ack) = highest_valid_ack {
            let span = (highest_ack - self.window_base).min(u32::from(self.window_limit));
            for off in 0..self.window_limit {
                let off_u32 = u32::from(off);
                if off_u32 >= span {
                    break;
                }
                let logical_index = self.window_base + off_u32;
                let index = FrameIndex(logical_index);
                if self.is_acked(index) {
                    continue;
                }
                holes_found = true;
                if selective_repeat && self.should_retransmit_hole(index) {
                    let offset = usize::from(off);
                    selective_holes[offset / ACK_BITMAP_WORD_BITS] |=
                        1u32 << (offset % ACK_BITMAP_WORD_BITS);
                }
            }
        }

        if !holes_found {
            RetransmitPlan::empty(self.window_base)
        } else if selective_repeat {
            RetransmitPlan {
                start: self.window_base,
                end_exclusive: highest_valid_ack.unwrap_or(self.window_base),
                selected: selective_holes,
                selective: true,
            }
        } else {
            RetransmitPlan::rewind(self.window_base, self.next_to_send)
        }
    }

    fn record_sack(&mut self, highest_seen: u8, ack_mask: u32) -> RecordedSack {
        match self.classify_sack(highest_seen) {
            SackClassification::Stale => RecordedSack {
                newly_acked: 0,
                accepted: true,
            },
            SackClassification::Future => RecordedSack {
                newly_acked: 0,
                accepted: false,
            },
            SackClassification::Active => {
                let LogicalIndex::InRange(highest) =
                    resolve_highest(highest_seen, self.window_base)
                else {
                    return RecordedSack {
                        newly_acked: 0,
                        accepted: false,
                    };
                };
                let highest_offset = highest - self.window_base;
                let below_bits = if highest_offset == 0 {
                    0
                } else {
                    ack_mask.reverse_bits() >> (32 - highest_offset)
                };
                let active_ack_mask = (1u32 << highest_offset) | below_bits;
                let base_slot = self.window_base & 31;
                let slot_mask = active_ack_mask.rotate_left(base_slot);
                let newly_mask = slot_mask & !self.acked[0];
                self.acked[0] |= slot_mask;
                let nibble_mask = expand_bits_to_nibbles(slot_mask);
                self.retry_ack_counters = reset_retry_nibbles(self.retry_ack_counters, nibble_mask);
                RecordedSack {
                    newly_acked: newly_mask.count_ones() as u8,
                    accepted: true,
                }
            }
        }
    }

    fn classify_sack(&self, highest_seen: u8) -> SackClassification {
        match resolve_highest(highest_seen, self.window_base) {
            LogicalIndex::InRange(index) if index < self.window_base => SackClassification::Stale,
            LogicalIndex::InRange(index) if index < self.next_to_send => SackClassification::Active,
            _ => SackClassification::Future,
        }
    }

    #[cfg(kani)]
    fn record_ack(&mut self, index: FrameIndex) -> bool {
        if index.0 < self.window_base || index.0 >= self.next_to_send {
            return false;
        }
        let newly_acked = !self.is_acked(index);
        self.set_acked(index);
        self.set_retry_state(index, RETRY_STATE_NEVER_SENT);
        newly_acked
    }

    fn advance_acked_prefix(&mut self) {
        let in_flight = self.next_to_send - self.window_base;
        if in_flight == 0 {
            return;
        }
        let base_slot = self.window_base & 31;
        let advance = (!self.acked[0].rotate_right(base_slot))
            .trailing_zeros()
            .min(in_flight);
        if advance == 0 {
            return;
        }
        let clear_mask = if advance == 32 {
            u32::MAX
        } else {
            ((1u32 << advance) - 1).rotate_left(base_slot)
        };
        self.acked[0] &= !clear_mask;
        let nibble_clear_mask = if advance == 32 {
            u128::MAX
        } else {
            ((1u128 << (advance * 4)) - 1).rotate_left(base_slot * 4)
        };
        self.retry_ack_counters = reset_retry_nibbles(self.retry_ack_counters, nibble_clear_mask);
        self.window_base += advance;
    }

    /// Request retransmission of the oldest outstanding frame after a timeout
    /// (e.g. a 1-frame tail-flush probe to elicit a missing cadence SACK).
    pub fn timeout_retransmit(&mut self) -> Result<RetransmitPlan, SackError> {
        if self.window_base == self.next_to_send {
            return Ok(RetransmitPlan::empty(self.window_base));
        }
        let plan = RetransmitPlan::rewind(self.window_base, self.window_base + 1);
        self.charge_retry_budget(plan.len())?;
        Ok(plan)
    }

    /// Request retransmission of every unacknowledged frame in the active window
    /// after a full PTO timeout, recovering a contiguous burst loss in O(1) PTOs
    /// while charging a single retry event against the retry budget.
    pub fn timeout_retransmit_window(&mut self) -> Result<RetransmitPlan, SackError> {
        if self.window_base == self.next_to_send {
            return Ok(RetransmitPlan::empty(self.window_base));
        }
        let in_flight = self.next_to_send - self.window_base;
        let base_slot = self.slot(FrameIndex(self.window_base)) as u32;
        let active_mask = if in_flight == ACK_BITMAP_WORD_BITS as u32 {
            u32::MAX
        } else {
            (1u32 << in_flight) - 1
        };
        let aligned_acked = self.acked[0].rotate_right(base_slot);
        let unacked_mask = (!aligned_acked) & active_mask;
        if unacked_mask == 0 {
            return Ok(RetransmitPlan::empty(self.window_base));
        }
        self.charge_retry_budget(1)?;
        Ok(RetransmitPlan {
            start: self.window_base,
            end_exclusive: self.next_to_send,
            selected: [unacked_mask],
            selective: true,
        })
    }

    fn slot(&self, index: FrameIndex) -> usize {
        (index.0 % MAX_SACK_WINDOW as u32) as usize
    }

    fn is_acked(&self, index: FrameIndex) -> bool {
        let slot = self.slot(index);
        let word = slot / ACK_BITMAP_WORD_BITS;
        let bit = slot % ACK_BITMAP_WORD_BITS;
        self.acked[word] & (1u32 << bit) != 0
    }

    #[cfg(kani)]
    fn set_acked(&mut self, index: FrameIndex) {
        let slot = self.slot(index);
        let word = slot / ACK_BITMAP_WORD_BITS;
        let bit = slot % ACK_BITMAP_WORD_BITS;
        self.acked[word] |= 1u32 << bit;
    }

    fn clear_acked(&mut self, index: FrameIndex) {
        let slot = self.slot(index);
        let word = slot / ACK_BITMAP_WORD_BITS;
        let bit = slot % ACK_BITMAP_WORD_BITS;
        self.acked[word] &= !(1u32 << bit);
    }

    fn should_retransmit_hole(&mut self, index: FrameIndex) -> bool {
        match self.retry_state(index) {
            RETRY_STATE_NEVER_SENT | RETRY_STATE_ONE_ACK => {
                self.set_retry_state(index, RETRY_STATE_JUST_SENT);
                true
            }
            RETRY_STATE_JUST_SENT => {
                self.set_retry_state(index, RETRY_STATE_ONE_ACK);
                false
            }
            _ => {
                // Every defined nibble value is accounted for above; recover as a fresh retry
                // if that representation changes in a future edit.
                self.set_retry_state(index, RETRY_STATE_JUST_SENT);
                true
            }
        }
    }

    fn retry_state(&self, index: FrameIndex) -> u8 {
        let slot = self.slot(index);
        let byte = slot / RETRY_COUNTERS_PER_BYTE;
        let shift = (slot % RETRY_COUNTERS_PER_BYTE) * RETRY_COUNTER_BITS;
        (self.retry_ack_counters[byte] >> shift) & RETRY_COUNTER_MASK
    }

    fn set_retry_state(&mut self, index: FrameIndex, state: u8) {
        let slot = self.slot(index);
        let byte = slot / RETRY_COUNTERS_PER_BYTE;
        let shift = (slot % RETRY_COUNTERS_PER_BYTE) * RETRY_COUNTER_BITS;
        let state_mask = RETRY_COUNTER_MASK << shift;
        self.retry_ack_counters[byte] =
            (self.retry_ack_counters[byte] & !state_mask) | (state << shift);
    }

    fn charge_retry_budget(&mut self, requested: usize) -> Result<(), SackError> {
        let requested = requested as u32;
        let Some(total) = self.retries_scheduled.checked_add(requested) else {
            return Err(SackError::RetryBudgetExceeded);
        };
        if total > self.retry_budget {
            return Err(SackError::RetryBudgetExceeded);
        }
        self.retries_scheduled = total;
        Ok(())
    }
}

const NEVER_SENT_NIBBLES: u128 = 0x7777_7777_7777_7777_7777_7777_7777_7777_u128;

fn reset_retry_nibbles(
    counters: [u8; RETRY_COUNTER_BYTES],
    nibble_mask: u128,
) -> [u8; RETRY_COUNTER_BYTES] {
    let updated =
        (u128::from_le_bytes(counters) & !nibble_mask) | (NEVER_SENT_NIBBLES & nibble_mask);
    updated.to_le_bytes()
}

fn expand_bits_to_nibbles(mask: u32) -> u128 {
    let mut x = u128::from(mask);
    x = (x | (x << 48)) & 0x0000_0000_0000_FFFF_0000_0000_0000_FFFF_u128;
    x = (x | (x << 24)) & 0x0000_00FF_0000_00FF_0000_00FF_0000_00FF_u128;
    x = (x | (x << 12)) & 0x000F_000F_000F_000F_000F_000F_000F_000F_u128;
    x = (x | (x << 6)) & 0x0303_0303_0303_0303_0303_0303_0303_0303_u128;
    x = (x | (x << 3)) & 0x1111_1111_1111_1111_1111_1111_1111_1111_u128;
    x | (x << 1) | (x << 2) | (x << 3)
}

/// Compute the pinned Python client's retry budget for a transfer.
///
/// The policy is `max(3 * window, ceil(total_chunks / 2))` from
/// `py-opendisplay` revision `f4065cf`. The caller may select a
/// stricter budget when constructing [`SackWindow`].
pub fn recommended_retry_budget(total_chunks: u32, window_limit: u8) -> Option<u32> {
    if window_limit == 0 || usize::from(window_limit) > MAX_SACK_WINDOW {
        return None;
    }
    let window_budget = u32::from(window_limit) * RETRY_BUDGET_WINDOW_MULTIPLIER;
    let transfer_budget = total_chunks / RETRY_BUDGET_FRACTION_DENOMINATOR
        + total_chunks % RETRY_BUDGET_FRACTION_DENOMINATOR;
    Some(window_budget.max(transfer_budget))
}
