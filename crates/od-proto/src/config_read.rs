//! Reassemble CONFIG_READ notifications in caller-owned storage.
use crate::config::{decode_config, validate_config_packets, ConfigError};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireReader;

pub const FIRST_DATA_LEN: usize = wire::MAX_RESPONSE_DATA_SIZE as usize - 6;
pub const NEXT_DATA_LEN: usize = wire::MAX_RESPONSE_DATA_SIZE as usize - 4;
/// Minimum valid outer config envelope length (2-byte length + 1-byte version + 2-byte CRC).
pub(crate) const MIN_CONFIG_ENVELOPE_LEN: usize =
    crate::config::CONFIG_HEADER_LEN + crate::config::CONFIG_CRC_LEN;
/// Per-chunk metadata supplied by the caller. Each chunk may contain as little
/// as one byte, so a caller chooses the maximum chunk count it can support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkSlot {
    start: u16,
    len: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    Response(DecodeError),
    Refused,
    Truncated,
    InvalidChunk,
    Capacity,
    ExceedsDeviceBudget,
    ConflictingDuplicate,
    Config(ConfigError),
    Terminal,
}

/// Fixed-capacity caller storage for `ConfigReader` with compile-time RAM budget.
#[derive(Debug)]
pub struct ConfigReaderStorage<const CAP: usize, const SLOTS: usize> {
    staging: [u8; CAP],
    slots: [ChunkSlot; SLOTS],
}

impl<const CAP: usize, const SLOTS: usize> ConfigReaderStorage<CAP, SLOTS> {
    pub const fn new() -> Self {
        Self {
            staging: [0; CAP],
            slots: [ChunkSlot { start: 0, len: 0 }; SLOTS],
        }
    }

    /// Borrows this fixed-capacity storage as a `ConfigReader`.
    pub fn reader(&mut self) -> ConfigReader<'_> {
        ConfigReader::new(&mut self.staging, &mut self.slots)
    }
}

impl<const CAP: usize, const SLOTS: usize> Default for ConfigReaderStorage<CAP, SLOTS> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadProgress {
    Pending,
    Duplicate,
    NoConfig,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Receiving,
    NoConfig,
    Complete,
    Failed,
}

/// Serializable, slice-free snapshot of [`ConfigReader`] state for pause/resume.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigReaderState {
    received: u16,
    total: Option<core::num::NonZeroU16>,
    state: State,
}

impl ConfigReaderState {
    pub const fn new() -> Self {
        Self {
            received: 0,
            total: None,
            state: State::Receiving,
        }
    }
}

impl Default for ConfigReaderState {
    fn default() -> Self {
        Self::new()
    }
}

/// Reassembles one read in a single payload buffer. Allocate one slot per supported chunk;
/// the protocol permits one data byte per chunk. If slots are exhausted,
/// the read fails with Capacity. Metadata and payloads can arrive out of order.
///
/// A completed config has a valid outer CRC and every known packet has passed
/// its generated decoder. Required-record and device-specific validation belong
/// to the consumer. Unknown legacy IDs cannot be framed and fail the read;
/// unknown length-prefixed and burned IDs are retained as opaque data.
///
/// Retire the old transport receive path before retrying after cancellation.
pub struct ConfigReader<'a> {
    staging: &'a mut [u8],
    slots: &'a mut [ChunkSlot],
    received: usize,
    total: Option<usize>,
    state: State,
}

impl<'a> ConfigReader<'a> {
    pub fn new(staging: &'a mut [u8], slots: &'a mut [ChunkSlot]) -> Self {
        slots.fill(ChunkSlot::default());
        Self {
            staging,
            slots,
            received: 0,
            total: None,
            state: State::Receiving,
        }
    }

    /// Resume a [`ConfigReader`] from a previously saved [`ConfigReaderState`], preserving
    /// `staging` and `slots` contents and validating buffer bounds and chunk-slot invariants.
    pub fn resume(
        state: ConfigReaderState,
        staging: &'a mut [u8],
        slots: &'a mut [ChunkSlot],
    ) -> Result<Self, ReadError> {
        let received = usize::from(state.received);
        let total = state.total.map(|value| usize::from(value.get()));
        if staging.len() < received {
            return Err(ReadError::Capacity);
        }
        if let Some(total) = total {
            if total > staging.len() {
                return Err(ReadError::Capacity);
            }
        }
        match state.state {
            State::NoConfig => {
                if received != 0
                    || total.is_some()
                    || slots.iter().any(|slot| *slot != ChunkSlot::default())
                {
                    return Err(ReadError::InvalidChunk);
                }
            }
            State::Failed => {}
            State::Complete => {
                let Some(total) = total else {
                    return Err(ReadError::InvalidChunk);
                };
                if total < MIN_CONFIG_ENVELOPE_LEN || received != total {
                    return Err(ReadError::InvalidChunk);
                }
                validate_slots_partition(slots, received, Some(total), true)?;
                validate_received(&staging[..total])?;
            }
            State::Receiving => {
                match total {
                    Some(total) => {
                        if total < MIN_CONFIG_ENVELOPE_LEN || received >= total {
                            return Err(ReadError::InvalidChunk);
                        }
                        let Some(first) = slots.first() else {
                            return Err(ReadError::Capacity);
                        };
                        if first.len == 0 {
                            return Err(ReadError::InvalidChunk);
                        }
                    }
                    None => {
                        if slots.first().is_some_and(|first| first.len != 0) {
                            return Err(ReadError::InvalidChunk);
                        }
                    }
                }
                validate_slots_partition(slots, received, total, false)?;
            }
        }
        Ok(Self {
            staging,
            slots,
            received,
            total,
            state: state.state,
        })
    }

    /// Extract the slice-free [`ConfigReaderState`] so the caller can release buffer borrows.
    pub fn into_state(self) -> ConfigReaderState {
        ConfigReaderState {
            received: self.received as u16,
            total: self
                .total
                .and_then(|value| u16::try_from(value).ok())
                .and_then(core::num::NonZeroU16::new),
            state: self.state,
        }
    }

    /// Consume a complete plaintext CONFIG_READ response from a streaming Session.
    pub fn push(&mut self, frame: &[u8]) -> Result<ReadProgress, ReadError> {
        self.push_with_validator(frame, validate_received)
    }

    fn push_with_validator(
        &mut self,
        frame: &[u8],
        validate: impl FnOnce(&[u8]) -> Result<(), ReadError>,
    ) -> Result<ReadProgress, ReadError> {
        if self.state != State::Receiving {
            return Err(ReadError::Terminal);
        }
        let result = self.accept(frame, validate);
        if result.is_err() {
            self.state = State::Failed;
        }
        result
    }

    /// Publish only after all chunks, outer CRC and known TLVs are valid.
    pub fn completed(&self) -> Option<&[u8]> {
        if self.state != State::Complete {
            return None;
        }
        Some(&self.staging[..self.total?])
    }

    fn accept(
        &mut self,
        frame: &[u8],
        validate: impl FnOnce(&[u8]) -> Result<(), ReadError>,
    ) -> Result<ReadProgress, ReadError> {
        if frame.len() > wire::MAX_RESPONSE_DATA_SIZE as usize {
            return Err(ReadError::InvalidChunk);
        }
        let response = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_CONFIG_READ as u16),
            SessionPhase::Reply,
            frame,
        )
        .map_err(ReadError::Response)?;
        let data = match response {
            Response::Nack { data: [0, 0], .. } => {
                if self.received != 0 {
                    return Err(ReadError::InvalidChunk);
                }
                self.state = State::NoConfig;
                return Ok(ReadProgress::NoConfig);
            }
            Response::Ack { data, .. } => data,
            _ => return Err(ReadError::Refused),
        };
        let mut reader = WireReader::new(data);
        let index = usize::from(reader.u16_le().map_err(|_| ReadError::Truncated)?);
        let total = if index == 0 {
            Some(usize::from(
                reader.u16_le().map_err(|_| ReadError::Truncated)?,
            ))
        } else {
            None
        };
        let payload = reader.remaining();
        if total == Some(0) {
            if !payload.is_empty() || self.received != 0 {
                return Err(ReadError::InvalidChunk);
            }
            self.state = State::NoConfig;
            return Ok(ReadProgress::NoConfig);
        }
        let capacity = if index == 0 {
            FIRST_DATA_LEN
        } else {
            NEXT_DATA_LEN
        };
        if payload.is_empty() || payload.len() > capacity {
            return Err(ReadError::InvalidChunk);
        }
        let slot = *self.slots.get(index).ok_or(ReadError::Capacity)?;
        if slot.len != 0 {
            let start = usize::from(slot.start);
            if usize::from(slot.len) != payload.len()
                || self.staging[start..start + payload.len()] != *payload
                || total.is_some_and(|value| self.total != Some(value))
            {
                return Err(ReadError::ConflictingDuplicate);
            }
            return Ok(ReadProgress::Duplicate);
        }
        if let Some(total) = total {
            if total < MIN_CONFIG_ENVELOPE_LEN {
                return Err(ReadError::InvalidChunk);
            }
            if total > self.staging.len() {
                return Err(ReadError::ExceedsDeviceBudget);
            }
            if self.received + payload.len() > total {
                return Err(ReadError::InvalidChunk);
            }
            let mut slot_index = total;
            while slot_index < self.slots.len() {
                if self.slots[slot_index].len != 0 {
                    return Err(ReadError::InvalidChunk);
                }
                slot_index += 1;
            }
            self.total = Some(total);
        }
        let end = self
            .received
            .checked_add(payload.len())
            .ok_or(ReadError::ExceedsDeviceBudget)?;
        if end > self.staging.len() {
            return Err(ReadError::ExceedsDeviceBudget);
        }
        if end > u16::MAX as usize {
            return Err(ReadError::Capacity);
        }
        if let Some(total) = self.total {
            if index >= total || end > total {
                return Err(ReadError::InvalidChunk);
            }
        }
        self.staging[self.received..end].copy_from_slice(payload);
        self.slots[index] = ChunkSlot {
            start: self.received as u16,
            len: payload.len() as u8,
        };
        self.received = end;
        if self.total == Some(self.received) {
            self.order_chunks_in_place()?;
            let total = self.total.ok_or(ReadError::InvalidChunk)?;
            validate(&self.staging[..total])?;
            self.state = State::Complete;
            return Ok(ReadProgress::Complete);
        }
        Ok(ReadProgress::Pending)
    }

    /// Insertion-sort variable-size chunk ranges into wire order in place via
    /// three linear reversals. No second config-sized buffer is needed.
    fn order_chunks_in_place(&mut self) -> Result<(), ReadError> {
        let total = self.total.ok_or(ReadError::InvalidChunk)?;
        if total > self.staging.len() {
            return Err(ReadError::InvalidChunk);
        }
        let mut target_start = 0usize;
        let mut chunk_index = 0usize;
        while chunk_index < self.slots.len() {
            let target = self.slots[chunk_index];
            if target_start >= total {
                if target.len != 0 {
                    return Err(ReadError::InvalidChunk);
                }
                chunk_index += 1;
                continue;
            }
            if target.len == 0 {
                return Err(ReadError::InvalidChunk);
            }
            let target_len = usize::from(target.len);
            let current_start = usize::from(target.start);
            let current_end = current_start
                .checked_add(target_len)
                .ok_or(ReadError::InvalidChunk)?;
            if current_start < target_start || current_end > total {
                return Err(ReadError::InvalidChunk);
            }
            if current_start > target_start {
                // Rotate `staging[target_start..current_end]` right by `target_len` in place
                // via three linear reversals: O(n) moves and O(1) extra space.
                reverse_range(self.staging, target_start, current_start);
                reverse_range(self.staging, current_start, current_end);
                reverse_range(self.staging, target_start, current_end);
                let mut index = chunk_index + 1;
                while index < self.slots.len() {
                    if self.slots[index].len != 0 {
                        let start = usize::from(self.slots[index].start);
                        if start >= target_start && start < current_start {
                            self.slots[index].start = u16::try_from(start + target_len)
                                .map_err(|_| ReadError::InvalidChunk)?;
                        }
                    }
                    index += 1;
                }
                self.slots[chunk_index].start =
                    u16::try_from(target_start).map_err(|_| ReadError::InvalidChunk)?;
            }
            target_start = target_start
                .checked_add(target_len)
                .ok_or(ReadError::InvalidChunk)?;
            chunk_index += 1;
        }
        if target_start < total {
            return Err(ReadError::InvalidChunk);
        }
        Ok(())
    }
}

// Manual element swap avoids `slice::swap`'s internal raw-pointer path so CBMC
// verifies bounds-checked indexing directly without extra pointer-aliasing checks.
#[allow(clippy::manual_swap)]
fn reverse_range(bytes: &mut [u8], mut left: usize, mut right: usize) {
    while left + 1 < right {
        right -= 1;
        let tmp = bytes[left];
        bytes[left] = bytes[right];
        bytes[right] = tmp;
        left += 1;
    }
}

fn validate_slots_partition(
    slots: &[ChunkSlot],
    received: usize,
    total: Option<usize>,
    require_ordered: bool,
) -> Result<(), ReadError> {
    let mut range_sum = 0usize;
    let mut seen_empty_in_ordered = false;
    for (slot_index, &slot) in slots.iter().enumerate() {
        if slot.len == 0 {
            if slot != ChunkSlot::default() {
                return Err(ReadError::InvalidChunk);
            }
            seen_empty_in_ordered = true;
            continue;
        }
        if require_ordered && seen_empty_in_ordered {
            return Err(ReadError::InvalidChunk);
        }
        let length = usize::from(slot.len);
        let start = usize::from(slot.start);
        let capacity = if slot_index == 0 {
            FIRST_DATA_LEN
        } else {
            NEXT_DATA_LEN
        };
        if length > capacity {
            return Err(ReadError::InvalidChunk);
        }
        if let Some(total) = total {
            if slot_index >= total {
                return Err(ReadError::InvalidChunk);
            }
        }
        if require_ordered && start != range_sum {
            return Err(ReadError::InvalidChunk);
        }
        let end = start.checked_add(length).ok_or(ReadError::InvalidChunk)?;
        if end > received {
            return Err(ReadError::InvalidChunk);
        }
        range_sum = range_sum
            .checked_add(length)
            .ok_or(ReadError::InvalidChunk)?;
        if !require_ordered {
            for earlier in &slots[..slot_index] {
                if earlier.len != 0 {
                    let earlier_start = usize::from(earlier.start);
                    let earlier_end = earlier_start + usize::from(earlier.len);
                    if start < earlier_end && earlier_start < end {
                        return Err(ReadError::InvalidChunk);
                    }
                }
            }
        }
    }
    if range_sum != received {
        return Err(ReadError::InvalidChunk);
    }
    Ok(())
}

fn validate_received(bytes: &[u8]) -> Result<(), ReadError> {
    let packets = decode_config(bytes).map_err(ReadError::Config)?;
    validate_config_packets(packets).map_err(ReadError::Config)
}

#[cfg(kani)]
mod proofs {
    use super::{ChunkSlot, ConfigReader, ReadProgress, State};

    // The smallest valid outer config (length 5, version 1, no packets) split
    // 4 + 1 bytes. A small config keeps the CRC and copy loops short; chunk
    // sizes are not tied to the wire maximum, so two chunks still exercise every
    // transition.
    const CONFIG_LEN: usize = 5;
    const FIRST_CHUNK_DATA_LEN: usize = 4;
    const FIRST_CHUNK_FRAME_LEN: usize = 10;
    const ACK: u8 = 0x00;
    const CONFIG_READ: u8 = 0x40;
    const CHUNK_ZERO: usize = 0;
    const CHUNK_ONE: usize = 1;

    // Outer length 5, version 1, and the CRC-16/CCITT-FALSE of [0, 0, 1],
    // 0xdcbd, taken from the upstream vector rather than computed here.
    const CONFIG: [u8; CONFIG_LEN] = [CONFIG_LEN as u8, 0, 1, 0xbd, 0xdc];

    // Responses include the response status/opcode header and chunk metadata.
    const CHUNK_ZERO_FRAME: [u8; FIRST_CHUNK_FRAME_LEN] = {
        let mut frame = [0; FIRST_CHUNK_FRAME_LEN];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = 0;
        frame[3] = 0;
        frame[4] = CONFIG_LEN as u8;
        frame[5] = 0;
        let mut index = 0;
        while index < FIRST_CHUNK_DATA_LEN {
            frame[6 + index] = CONFIG[index];
            index += 1;
        }
        frame
    };
    const CHUNK_ONE_FRAME: [u8; 5] = [ACK, CONFIG_READ, 1, 0, CONFIG[CONFIG_LEN - 1]];

    // A three-chunk partition of the same valid config. These short payloads
    // make the receiver transition graph exhaustive while keeping CRC work at
    // the five-byte config boundary.
    const CHUNK_ZERO_THREE_FRAME: [u8; 8] = [
        ACK,
        CONFIG_READ,
        0,
        0,
        CONFIG_LEN as u8,
        0,
        CONFIG[0],
        CONFIG[1],
    ];
    const CHUNK_ONE_THREE_FRAME: [u8; 6] = [ACK, CONFIG_READ, 1, 0, CONFIG[2], CONFIG[3]];
    const CHUNK_TWO_THREE_FRAME: [u8; 5] = [ACK, CONFIG_READ, 2, 0, CONFIG[4]];
    const THREE_CHUNK_LENGTHS: [usize; 3] = [2, 2, 1];

    /// State relation for this two-chunk trace: accepted slot ranges partition
    /// exactly `0..received` and contain their indexed pieces of CONFIG.
    fn reader_invariant(reader: &ConfigReader<'_>, accepted_mask: u8, probe: usize) -> bool {
        const CHUNK_ZERO_BIT: u8 = 1;
        const CHUNK_ONE_BIT: u8 = 2;
        let has_zero = accepted_mask & CHUNK_ZERO_BIT != 0;
        let has_one = accepted_mask & CHUNK_ONE_BIT != 0;
        let expected_received = usize::from(has_zero) * FIRST_CHUNK_DATA_LEN
            + usize::from(has_one) * (CONFIG_LEN - FIRST_CHUNK_DATA_LEN);
        if reader.received != expected_received
            || reader.total != if has_zero { Some(CONFIG_LEN) } else { None }
            || reader.slots.len() != 2
        {
            return false;
        }
        if reader.state
            != if accepted_mask == 0b11 {
                State::Complete
            } else {
                State::Receiving
            }
        {
            return false;
        }

        let slot_zero = reader.slots[CHUNK_ZERO];
        let slot_one = reader.slots[CHUNK_ONE];
        if has_zero {
            let expected_start = usize::from(has_one && slot_one.start == 0);
            let actual_start = usize::from(slot_zero.start);
            if usize::from(slot_zero.len) != FIRST_CHUNK_DATA_LEN
                || actual_start != expected_start
                || actual_start + FIRST_CHUNK_DATA_LEN > reader.received
            {
                return false;
            }
            if probe < FIRST_CHUNK_DATA_LEN && reader.staging[actual_start + probe] != CONFIG[probe]
            {
                return false;
            }
        } else if slot_zero != ChunkSlot::default() {
            return false;
        }

        if has_one {
            let expected_start = if has_zero && slot_zero.start == 0 {
                FIRST_CHUNK_DATA_LEN
            } else {
                0
            };
            let actual_start = usize::from(slot_one.start);
            if slot_one.len != 1
                || actual_start != expected_start
                || actual_start >= reader.received
                || reader.staging[actual_start] != CONFIG[CONFIG_LEN - 1]
            {
                return false;
            }
        } else if slot_one != ChunkSlot::default() {
            return false;
        }

        match reader.completed() {
            Some(completed) => {
                accepted_mask == 0b11
                    && completed.len() == CONFIG_LEN
                    && completed[probe] == CONFIG[probe]
            }
            None => accepted_mask != 0b11,
        }
    }

    /// Invariant over every reachable subset of the three fixed config chunks.
    /// Occupied ranges are disjoint and partition exactly `0..received`, and
    /// each range contains the byte sequence belonging to its slot index.
    fn three_chunk_reader_invariant(
        reader: &ConfigReader<'_>,
        accepted_mask: u8,
        probe: usize,
    ) -> bool {
        let has_zero = accepted_mask & 0b001 != 0;
        let has_one = accepted_mask & 0b010 != 0;
        let has_two = accepted_mask & 0b100 != 0;
        let expected_received = usize::from(has_zero) * THREE_CHUNK_LENGTHS[0]
            + usize::from(has_one) * THREE_CHUNK_LENGTHS[1]
            + usize::from(has_two) * THREE_CHUNK_LENGTHS[2];
        if reader.received != expected_received
            || reader.total != if has_zero { Some(CONFIG_LEN) } else { None }
            || reader.slots.len() != 3
        {
            return false;
        }
        if reader.state
            != if accepted_mask == 0b111 {
                State::Complete
            } else {
                State::Receiving
            }
        {
            return false;
        }

        let mut range_sum = 0;
        let mut probe_cover_count = 0;
        let mut slot_index = 0;
        while slot_index < 3 {
            let slot = reader.slots[slot_index];
            let is_accepted = accepted_mask & (1 << slot_index) != 0;
            if !is_accepted {
                if slot != ChunkSlot::default() {
                    return false;
                }
                slot_index += 1;
                continue;
            }

            let length = THREE_CHUNK_LENGTHS[slot_index];
            let start = usize::from(slot.start);
            let end = start + length;
            if usize::from(slot.len) != length || end > reader.received {
                return false;
            }
            range_sum += length;
            let config_start = match slot_index {
                0 => 0,
                1 => 2,
                2 => 4,
                _ => return false,
            };
            let mut byte_index = 0;
            while byte_index < length {
                if reader.staging[start + byte_index] != CONFIG[config_start + byte_index] {
                    return false;
                }
                byte_index += 1;
            }

            let mut earlier_slot = 0;
            while earlier_slot < slot_index {
                if accepted_mask & (1 << earlier_slot) != 0 {
                    let earlier = reader.slots[earlier_slot];
                    let earlier_start = usize::from(earlier.start);
                    let earlier_end = earlier_start + usize::from(earlier.len);
                    if start < earlier_end && earlier_start < end {
                        return false;
                    }
                }
                earlier_slot += 1;
            }

            if probe >= start && probe < end {
                probe_cover_count += 1;
                if probe < reader.received
                    && reader.staging[probe] != CONFIG[config_start + probe - start]
                {
                    return false;
                }
            }
            slot_index += 1;
        }
        if range_sum != reader.received {
            return false;
        }
        if probe < reader.received && probe_cover_count != 1 {
            return false;
        }

        match reader.completed() {
            Some(completed) => accepted_mask == 0b111 && completed == &CONFIG[..],
            None => accepted_mask != 0b111,
        }
    }

    /// Structural invariant for any partial read supported by three slots.
    /// Occupied ranges are disjoint and cover exactly `0..received`; chunk zero
    /// is present exactly when its advertised total is known.
    /// Written without nested loops so CBMC verifies every slot and pair directly.
    fn partial_reader_invariant(reader: &ConfigReader<'_>) -> bool {
        if reader.slots.len() != 3
            || reader.state != State::Receiving
            || reader.received > reader.staging.len()
            || reader.completed().is_some()
        {
            return false;
        }
        let s0 = reader.slots[0];
        let s1 = reader.slots[1];
        let s2 = reader.slots[2];
        match reader.total {
            Some(total) => {
                if total < super::MIN_CONFIG_ENVELOPE_LEN
                    || total > reader.staging.len()
                    || reader.received >= total
                    || s0.len == 0
                {
                    return false;
                }
            }
            None => {
                if s0.len != 0 {
                    return false;
                }
            }
        }

        let valid_slot = |idx: usize, slot: ChunkSlot| -> bool {
            if slot.len == 0 {
                return slot.start == 0;
            }
            let len = usize::from(slot.len);
            let start = usize::from(slot.start);
            let cap = if idx == 0 {
                super::FIRST_DATA_LEN
            } else {
                super::NEXT_DATA_LEN
            };
            if len > cap || start + len > reader.received {
                return false;
            }
            if let Some(total) = reader.total {
                if idx >= total {
                    return false;
                }
            }
            true
        };
        if !valid_slot(0, s0) || !valid_slot(1, s1) || !valid_slot(2, s2) {
            return false;
        }

        let disjoint = |a: ChunkSlot, b: ChunkSlot| -> bool {
            if a.len == 0 || b.len == 0 {
                return true;
            }
            let a_start = usize::from(a.start);
            let a_end = a_start + usize::from(a.len);
            let b_start = usize::from(b.start);
            let b_end = b_start + usize::from(b.len);
            !(a_start < b_end && b_start < a_end)
        };
        if !disjoint(s0, s1) || !disjoint(s0, s2) || !disjoint(s1, s2) {
            return false;
        }

        usize::from(s0.len) + usize::from(s1.len) + usize::from(s2.len) == reader.received
    }

    /// One arrival order: `first` then a duplicate of `first`, then `second`.
    /// A separate harness per order keeps each proof small; the shared
    /// invariant holds before and after every transition.
    macro_rules! two_chunk_order_proof {
        ($harness:ident, $first_frame:ident, $first_mask:expr, $second_frame:ident, $first_progress:expr) => {
            #[kani::proof]
            #[kani::unwind(12)]
            fn $harness() {
                let mut staging = [0; CONFIG_LEN];
                let mut slots = [ChunkSlot::default(); 2];
                let mut reader = ConfigReader::new(&mut staging, &mut slots);
                let probe: usize = kani::any();
                kani::assume(probe < CONFIG_LEN);
                assert!(reader_invariant(&reader, 0, probe));
                assert!(reader.push(&$first_frame) == Ok($first_progress));
                assert!(reader_invariant(&reader, $first_mask, probe));
                let received_before_duplicate = reader.received;
                let total_before_duplicate = reader.total;
                let state_before_duplicate = reader.state;
                let mut staging_before_duplicate = [0; CONFIG_LEN];
                staging_before_duplicate.copy_from_slice(reader.staging);
                let slots_before_duplicate = [reader.slots[0], reader.slots[1]];
                assert!(reader.push(&$first_frame) == Ok(ReadProgress::Duplicate));
                assert!(reader.received == received_before_duplicate);
                assert!(reader.total == total_before_duplicate);
                assert!(reader.state == state_before_duplicate);
                assert!(reader.staging == staging_before_duplicate);
                assert!(reader.slots == slots_before_duplicate);
                assert!(reader_invariant(&reader, $first_mask, probe));
                assert!(reader.push(&$second_frame) == Ok(ReadProgress::Complete));
                assert!(reader_invariant(&reader, 0b11, probe));
                assert!(reader.completed() == Some(&CONFIG[..]));
            }
        };
    }

    two_chunk_order_proof!(
        proof_config_reader_chunk_zero_first,
        CHUNK_ZERO_FRAME,
        0b01,
        CHUNK_ONE_FRAME,
        ReadProgress::Pending
    );
    two_chunk_order_proof!(
        proof_config_reader_chunk_one_first,
        CHUNK_ONE_FRAME,
        0b10,
        CHUNK_ZERO_FRAME,
        ReadProgress::Pending
    );

    macro_rules! three_chunk_completion_proof {
        ($harness:ident, $first:ident, $first_mask:expr, $second:ident, $second_mask:expr, $last:ident) => {
            #[kani::proof]
            #[kani::unwind(12)]
            fn $harness() {
                let mut staging = [0; CONFIG_LEN];
                let mut slots = [ChunkSlot::default(); 3];
                let mut reader = ConfigReader::new(&mut staging, &mut slots);
                let probe: usize = kani::any();
                kani::assume(probe < CONFIG_LEN);
                assert!(three_chunk_reader_invariant(&reader, 0, probe));
                assert!(reader.push(&$first) == Ok(ReadProgress::Pending));
                assert!(three_chunk_reader_invariant(&reader, $first_mask, probe));
                assert!(reader.push(&$second) == Ok(ReadProgress::Pending));
                assert!(three_chunk_reader_invariant(&reader, $second_mask, probe));
                assert!(reader.push(&$last) == Ok(ReadProgress::Complete));
                assert!(three_chunk_reader_invariant(&reader, 0b111, probe));
                assert!(reader.completed() == Some(&CONFIG[..]));
            }
        };
    }

    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_012,
        CHUNK_ZERO_THREE_FRAME,
        0b001,
        CHUNK_ONE_THREE_FRAME,
        0b011,
        CHUNK_TWO_THREE_FRAME
    );
    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_021,
        CHUNK_ZERO_THREE_FRAME,
        0b001,
        CHUNK_TWO_THREE_FRAME,
        0b101,
        CHUNK_ONE_THREE_FRAME
    );
    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_102,
        CHUNK_ONE_THREE_FRAME,
        0b010,
        CHUNK_ZERO_THREE_FRAME,
        0b011,
        CHUNK_TWO_THREE_FRAME
    );
    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_120,
        CHUNK_ONE_THREE_FRAME,
        0b010,
        CHUNK_TWO_THREE_FRAME,
        0b110,
        CHUNK_ZERO_THREE_FRAME
    );
    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_201,
        CHUNK_TWO_THREE_FRAME,
        0b100,
        CHUNK_ZERO_THREE_FRAME,
        0b101,
        CHUNK_ONE_THREE_FRAME
    );
    three_chunk_completion_proof!(
        proof_config_reader_three_chunks_210,
        CHUNK_TWO_THREE_FRAME,
        0b100,
        CHUNK_ONE_THREE_FRAME,
        0b110,
        CHUNK_ZERO_THREE_FRAME
    );

    /// Every non-empty two-chunk split reorders from reverse arrival and
    /// updates both chunk offsets to their wire positions.
    macro_rules! symbolic_two_chunk_reorder_proof {
        ($harness:ident, $total:expr) => {
            #[kani::proof]
            #[kani::unwind(16)]
            fn $harness() {
                const TOTAL: usize = $total;
                let first_len = usize::from(kani::any::<u8>());
                kani::assume((1..TOTAL).contains(&first_len));
                let second_len = TOTAL - first_len;
                let mut staging = [0; TOTAL];
                let mut index = 0;
                while index < second_len {
                    staging[index] = (first_len + index) as u8;
                    index += 1;
                }
                index = 0;
                while index < first_len {
                    staging[second_len + index] = index as u8;
                    index += 1;
                }
                let mut slots = [
                    ChunkSlot {
                        start: second_len as u16,
                        len: first_len as u8,
                    },
                    ChunkSlot {
                        start: 0,
                        len: second_len as u8,
                    },
                ];
                let mut reader = ConfigReader {
                    staging: &mut staging,
                    slots: &mut slots,
                    received: TOTAL,
                    total: Some(TOTAL),
                    state: State::Receiving,
                };
                assert_eq!(reader.order_chunks_in_place(), Ok(()));
                let mut byte = 0;
                while byte < TOTAL {
                    assert_eq!(reader.staging[byte], byte as u8);
                    byte += 1;
                }
                assert_eq!(reader.slots[0].start, 0);
                assert_eq!(usize::from(reader.slots[1].start), first_len);
                kani::cover!(first_len == 1);
                kani::cover!(first_len == TOTAL - 1);
            }
        };
    }

    symbolic_two_chunk_reorder_proof!(proof_config_reader_symbolic_two_chunk_partition_5, 5);
    symbolic_two_chunk_reorder_proof!(proof_config_reader_symbolic_two_chunk_partition_7, 7);

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_config_reader_initial_state_and_bad_total() {
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot { start: 7, len: 1 }; 3];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.received == 0);
        assert!(reader.total.is_none());
        assert!(reader.completed().is_none());
        assert!(partial_reader_invariant(&reader));
        assert!(reader
            .slots
            .iter()
            .all(|slot| *slot == ChunkSlot::default()));

        let invalid_total: u16 = kani::any();
        kani::assume(invalid_total < 5);
        let [lo, hi] = invalid_total.to_le_bytes();
        let frame = [ACK, CONFIG_READ, 0, 0, lo, hi, 1];
        assert!(
            reader.push_with_validator(&frame, |_| panic!("validator must not run on bad total"))
                == Err(super::ReadError::InvalidChunk)
        );
        assert!(reader.completed().is_none());
        assert!(
            reader.push_with_validator(&frame, |_| panic!("validator must not run when terminal"))
                == Err(super::ReadError::Terminal)
        );

        // Also exercise the public `push` entrypoint across all 5 concrete totals < 5.
        let mut i = 0u8;
        while i < 5 {
            let mut s = [0; CONFIG_LEN];
            let mut sl = [ChunkSlot::default(); 3];
            let mut r = ConfigReader::new(&mut s, &mut sl);
            let f = [ACK, CONFIG_READ, 0, 0, i, 0, 1];
            assert!(r.push(&f) == Err(super::ReadError::InvalidChunk));
            assert!(r.completed().is_none());
            assert!(r.push(&f) == Err(super::ReadError::Terminal));
            i += 1;
        }
    }

    #[kani::proof]
    fn proof_config_reader_conflicting_duplicate_no_publish() {
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&CHUNK_ZERO_FRAME) == Ok(ReadProgress::Pending));
        let conflicting = [ACK, CONFIG_READ, 0, 0, CONFIG_LEN as u8, 0, CONFIG[0] ^ 1];
        assert!(reader.push(&conflicting) == Err(super::ReadError::ConflictingDuplicate));
        assert!(reader.completed().is_none());
        assert!(reader.push(&CHUNK_ONE_FRAME) == Err(super::ReadError::Terminal));
    }

    #[kani::proof]
    fn proof_config_reader_duplicate_with_equal_length_conflicting_data() {
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert_eq!(reader.push(&CHUNK_ZERO_FRAME), Ok(ReadProgress::Pending));
        let mut conflicting = CHUNK_ZERO_FRAME;
        let changed: u8 = kani::any();
        kani::assume(changed != CONFIG[0]);
        conflicting[6] = changed;
        assert_eq!(
            reader.push(&conflicting),
            Err(super::ReadError::ConflictingDuplicate)
        );
        assert!(reader.completed().is_none());
        kani::cover!(changed == (CONFIG[0] ^ 1));
    }

    #[kani::proof]
    fn proof_config_reader_duplicate_with_conflicting_total() {
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert_eq!(reader.push(&CHUNK_ZERO_FRAME), Ok(ReadProgress::Pending));
        let mut conflicting = CHUNK_ZERO_FRAME;
        let different_total: u8 = kani::any();
        kani::assume(different_total != 0 && usize::from(different_total) != CONFIG_LEN);
        conflicting[4] = different_total;
        assert_eq!(
            reader.push(&conflicting),
            Err(super::ReadError::ConflictingDuplicate)
        );
        assert!(reader.completed().is_none());
        kani::cover!(different_total == (CONFIG_LEN as u8) + 1);
    }

    #[kani::proof]
    fn proof_config_reader_capacity_no_publish() {
        let mut staging = [0; CONFIG_LEN - 1];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&CHUNK_ZERO_FRAME) == Err(super::ReadError::ExceedsDeviceBudget));
        assert!(reader.completed().is_none());
    }

    #[kani::proof]
    fn proof_config_reader_missing_index_no_publish() {
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 3];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&CHUNK_ZERO_FRAME) == Ok(ReadProgress::Pending));
        let skipped_index_two = [ACK, CONFIG_READ, 2, 0, CONFIG[CONFIG_LEN - 1]];
        assert!(reader.push(&skipped_index_two) == Err(super::ReadError::InvalidChunk));
        assert!(reader.completed().is_none());
    }

    #[kani::proof]
    fn proof_config_reader_corrupt_crc_no_publish() {
        let mut corrupt = CONFIG;
        corrupt[CONFIG_LEN - 1] ^= 1;
        let first = [
            ACK,
            CONFIG_READ,
            0,
            0,
            CONFIG_LEN as u8,
            0,
            corrupt[0],
            corrupt[1],
            corrupt[2],
            corrupt[3],
        ];
        let second = [ACK, CONFIG_READ, 1, 0, corrupt[4]];
        let mut staging = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&first) == Ok(ReadProgress::Pending));
        assert!(
            reader.push(&second)
                == Err(super::ReadError::Config(
                    crate::config::ConfigError::InvalidCrc
                ))
        );
        assert!(reader.completed().is_none());
    }

    #[kani::proof]
    #[kani::unwind(32)]
    fn proof_config_reader_tolerates_future_reserved_bits() {
        const TOTAL: usize = 29;
        const FIRST_DATA_LEN: usize = TOTAL - 1;
        let mut config = [0; TOTAL];
        config[0] = TOTAL as u8;
        config[2] = 1;
        config[4] = 0x01; // SystemConfig is a known 22-byte legacy TLV.
        config[3 + 2 + 2] = 0x80; // Reserved SystemConfig communication mode bit.
        let crc = crate::config::config_crc(&config[..TOTAL - 2]).unwrap();
        config[TOTAL - 2..].copy_from_slice(&crc.to_le_bytes());

        let mut first = [0; 2 + 4 + FIRST_DATA_LEN];
        first[0] = ACK;
        first[1] = CONFIG_READ;
        first[4] = TOTAL as u8;
        first[6..].copy_from_slice(&config[..FIRST_DATA_LEN]);
        let last = [ACK, CONFIG_READ, 1, 0, config[TOTAL - 1]];

        let mut staging = [0; TOTAL];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&first) == Ok(ReadProgress::Pending));
        assert!(reader.push(&last) == Ok(ReadProgress::Complete));
        assert!(reader.completed() == Some(&config[..]));
    }

    #[kani::proof]
    #[kani::unwind(32)]
    fn proof_config_reader_invalid_known_tlv_no_publish() {
        const TOTAL: usize = 20;
        const FIRST_DATA_LEN: usize = TOTAL - 1;
        let mut config = [0; TOTAL];
        config[0] = TOTAL as u8;
        config[2] = 1;
        config[4] = 0xB1; // DisplayPanel has a 13-byte head plus variable sleep sequence.
        config[5 + 12] = 1; // sleep_sequence_length = 1 with 0 tail bytes is genuinely invalid.
        let crc = crate::config::config_crc(&config[..TOTAL - 2]).unwrap();
        config[TOTAL - 2..].copy_from_slice(&crc.to_le_bytes());

        let mut first = [0; 2 + 4 + FIRST_DATA_LEN];
        first[0] = ACK;
        first[1] = CONFIG_READ;
        first[4] = TOTAL as u8;
        first[6..].copy_from_slice(&config[..FIRST_DATA_LEN]);
        let last = [ACK, CONFIG_READ, 1, 0, config[TOTAL - 1]];

        let mut staging = [0; TOTAL];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert!(reader.push(&first) == Ok(ReadProgress::Pending));
        assert!(
            reader.push(&last)
                == Err(super::ReadError::Config(
                    crate::config::ConfigError::InvalidBody
                ))
        );
        assert!(reader.completed().is_none());
    }
    macro_rules! symbolic_three_chunk_completion_proof {
        ($harness:ident, $order:expr) => {
            #[kani::proof]
            #[kani::unwind(16)]
            fn $harness() {
                const TOTAL: usize = 11;
                let config: [u8; TOTAL] = kani::any();
                let first = [
                    ACK,
                    CONFIG_READ,
                    0,
                    0,
                    TOTAL as u8,
                    0,
                    config[0],
                    config[1],
                    config[2],
                    config[3],
                ];
                let second = [
                    ACK,
                    CONFIG_READ,
                    1,
                    0,
                    config[4],
                    config[5],
                    config[6],
                    config[7],
                ];
                let last = [ACK, CONFIG_READ, 2, 0, config[8], config[9], config[10]];
                let mut staging = [0; TOTAL];
                let mut slots = [ChunkSlot::default(); 3];
                let mut reader = ConfigReader::new(&mut staging, &mut slots);
                let frames = [&first[..], &second[..], &last[..]];
                assert_eq!(
                    reader.push_with_validator(frames[($order)[0]], |_| panic!("early validation")),
                    Ok(ReadProgress::Pending)
                );
                assert_eq!(
                    reader.push_with_validator(frames[($order)[1]], |_| panic!("early validation")),
                    Ok(ReadProgress::Pending)
                );
                let witness = usize::from(kani::any::<u8>());
                kani::assume(witness < TOTAL);
                let mut called = false;
                assert_eq!(
                    reader.push_with_validator(frames[($order)[2]], |bytes| {
                        called = true;
                        assert_eq!(bytes.len(), TOTAL);
                        assert_eq!(bytes[witness], config[witness]);
                        Ok(())
                    }),
                    Ok(ReadProgress::Complete)
                );
                assert!(called);
                assert_eq!(reader.received, TOTAL);
                assert_eq!(reader.total, Some(TOTAL));
                assert_eq!(reader.completed().unwrap()[witness], config[witness]);
            }
        };
    }

    symbolic_three_chunk_completion_proof!(proof_config_reader_symbolic_bytes_forward, [0, 1, 2]);
    symbolic_three_chunk_completion_proof!(proof_config_reader_symbolic_bytes_reverse, [2, 1, 0]);
    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_symbolic_opaque_packet_validation() {
        let payload: [u8; 2] = kani::any();
        let packets = [0, 0x80, 2, 0, payload[0], payload[1]];
        assert_eq!(crate::config::validate_config_packets(&packets), Ok(()));
        kani::cover!(payload == [0, 0xff]);
        kani::cover!(payload == [0xff, 0]);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_config_reader_resume_iff_partial_invariant() {
        const MAX_STAGING: usize = 8;
        let mut staging_backing = [0u8; MAX_STAGING];
        let staging_len: usize = kani::any();
        kani::assume(staging_len <= MAX_STAGING);

        let received_u16: u16 = kani::any();
        let has_total: bool = kani::any();
        let raw_total_u16: u16 = kani::any();
        kani::assume(
            usize::from(received_u16) <= MAX_STAGING + 2
                && usize::from(raw_total_u16) <= MAX_STAGING + 2,
        );
        let received = usize::from(received_u16);
        let total_nz = if has_total {
            core::num::NonZeroU16::new(raw_total_u16)
        } else {
            None
        };
        let total = total_nz.map(|v| usize::from(v.get()));

        let mut slots = [
            ChunkSlot {
                start: kani::any(),
                len: kani::any(),
            },
            ChunkSlot {
                start: kani::any(),
                len: kani::any(),
            },
            ChunkSlot {
                start: kani::any(),
                len: kani::any(),
            },
        ];

        // Check what partial_reader_invariant would say on the raw fields if constructed directly.
        let expected_valid = {
            let direct = ConfigReader {
                staging: &mut staging_backing[..staging_len],
                slots: &mut slots,
                received,
                total,
                state: State::Receiving,
            };
            partial_reader_invariant(&direct)
        };

        let saved = super::ConfigReaderState {
            received: received_u16,
            total: total_nz,
            state: State::Receiving,
        };
        let resumed = ConfigReader::resume(saved, &mut staging_backing[..staging_len], &mut slots);
        match resumed {
            Ok(reader) => {
                assert!(expected_valid);
                assert!(partial_reader_invariant(&reader));
                kani::cover!(reader.total.is_some());
                kani::cover!(reader.total.is_none() && reader.received > 0);
            }
            Err(_) => {
                assert!(!expected_valid);
                kani::cover!(true);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_config_reader_resume_malformed_snapshots() {
        // 1. NoConfig rejects non-zero received, Some(total), or non-default slots.
        let mut staging = [0u8; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        assert!(ConfigReader::resume(
            super::ConfigReaderState {
                received: 0,
                total: None,
                state: State::NoConfig,
            },
            &mut staging,
            &mut slots,
        )
        .is_ok());
        assert_eq!(
            ConfigReader::resume(
                super::ConfigReaderState {
                    received: 1,
                    total: None,
                    state: State::NoConfig,
                },
                &mut staging,
                &mut slots,
            )
            .err(),
            Some(super::ReadError::InvalidChunk)
        );
        slots[0] = ChunkSlot { start: 0, len: 1 };
        assert_eq!(
            ConfigReader::resume(
                super::ConfigReaderState {
                    received: 0,
                    total: None,
                    state: State::NoConfig,
                },
                &mut staging,
                &mut slots,
            )
            .err(),
            Some(super::ReadError::InvalidChunk)
        );

        // 2. Failed resumes cleanly and rejects further pushes as Terminal.
        slots = [ChunkSlot::default(); 2];
        let mut failed = ConfigReader::resume(
            super::ConfigReaderState {
                received: 0,
                total: None,
                state: State::Failed,
            },
            &mut staging,
            &mut slots,
        )
        .unwrap();
        assert_eq!(
            failed.push(&CHUNK_ZERO_FRAME),
            Err(super::ReadError::Terminal)
        );

        // 3. Complete rejects corrupted CRC and out-of-order slots.
        staging = CONFIG;
        staging[CONFIG_LEN - 1] ^= 1;
        slots = [
            ChunkSlot { start: 0, len: 4 },
            ChunkSlot { start: 4, len: 1 },
        ];
        assert_eq!(
            ConfigReader::resume(
                super::ConfigReaderState {
                    received: CONFIG_LEN as u16,
                    total: core::num::NonZeroU16::new(CONFIG_LEN as u16),
                    state: State::Complete,
                },
                &mut staging,
                &mut slots,
            )
            .err(),
            Some(super::ReadError::Config(
                crate::config::ConfigError::InvalidCrc
            ))
        );
        staging = CONFIG;
        slots = [
            ChunkSlot { start: 1, len: 4 },
            ChunkSlot { start: 0, len: 1 },
        ];
        assert_eq!(
            ConfigReader::resume(
                super::ConfigReaderState {
                    received: CONFIG_LEN as u16,
                    total: core::num::NonZeroU16::new(CONFIG_LEN as u16),
                    state: State::Complete,
                },
                &mut staging,
                &mut slots,
            )
            .err(),
            Some(super::ReadError::InvalidChunk)
        );

        // 4. Oversized slot.len > FIRST_DATA_LEN / NEXT_DATA_LEN is rejected on 256-byte staging.
        let mut large_staging = [0u8; 256];
        let mut large_slots = [
            ChunkSlot {
                start: 0,
                len: (super::FIRST_DATA_LEN + 1) as u8,
            },
            ChunkSlot::default(),
        ];
        assert_eq!(
            ConfigReader::resume(
                super::ConfigReaderState {
                    received: (super::FIRST_DATA_LEN + 1) as u16,
                    total: core::num::NonZeroU16::new(256),
                    state: State::Receiving,
                },
                &mut large_staging,
                &mut large_slots,
            )
            .err(),
            Some(super::ReadError::InvalidChunk)
        );
        kani::cover!(true);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_config_reader_resume_complete_and_noconfig() {
        // Complete state resumes cleanly, publishes CONFIG, and rejects further pushes as Terminal.
        let mut staging = CONFIG;
        let mut slots = [
            ChunkSlot {
                start: 0,
                len: FIRST_CHUNK_DATA_LEN as u8,
            },
            ChunkSlot {
                start: FIRST_CHUNK_DATA_LEN as u16,
                len: 1,
            },
        ];
        let mut complete = ConfigReader::resume(
            super::ConfigReaderState {
                received: CONFIG_LEN as u16,
                total: core::num::NonZeroU16::new(CONFIG_LEN as u16),
                state: State::Complete,
            },
            &mut staging,
            &mut slots,
        )
        .unwrap();
        assert_eq!(complete.completed(), Some(&CONFIG[..]));
        assert_eq!(
            complete.push(&CHUNK_ZERO_FRAME),
            Err(super::ReadError::Terminal)
        );

        // NoConfig state resumes cleanly, publishes None, and rejects further pushes as Terminal.
        let mut nc_staging = [0u8; CONFIG_LEN];
        let mut nc_slots = [ChunkSlot::default(); 2];
        let mut noconfig = ConfigReader::resume(
            super::ConfigReaderState {
                received: 0,
                total: None,
                state: State::NoConfig,
            },
            &mut nc_staging,
            &mut nc_slots,
        )
        .unwrap();
        assert_eq!(noconfig.completed(), None);
        assert_eq!(
            noconfig.push(&CHUNK_ZERO_FRAME),
            Err(super::ReadError::Terminal)
        );
    }

    macro_rules! pause_resume_two_chunk_proof {
        ($harness:ident, $first_frame:ident, $first_mask:expr, $second_frame:ident) => {
            #[kani::proof]
            #[kani::unwind(12)]
            fn $harness() {
                let mut staging = [0u8; CONFIG_LEN];
                let mut slots = [ChunkSlot::default(); 2];
                let probe: usize = kani::any();
                kani::assume(probe < CONFIG_LEN);

                let r_state = {
                    let mut reader = ConfigReader::new(&mut staging, &mut slots);
                    assert_eq!(reader.push(&$first_frame), Ok(ReadProgress::Pending));
                    assert!(reader_invariant(&reader, $first_mask, probe));
                    reader.into_state()
                };

                let mut reader = ConfigReader::resume(r_state, &mut staging, &mut slots).unwrap();
                assert!(reader_invariant(&reader, $first_mask, probe));
                assert_eq!(reader.push(&$first_frame), Ok(ReadProgress::Duplicate));
                assert_eq!(reader.push(&$second_frame), Ok(ReadProgress::Complete));
                assert!(reader_invariant(&reader, 0b11, probe));
                assert_eq!(reader.completed(), Some(&CONFIG[..]));
            }
        };
    }

    pause_resume_two_chunk_proof!(
        proof_config_reader_pause_resume_forward,
        CHUNK_ZERO_FRAME,
        0b01,
        CHUNK_ONE_FRAME
    );
    pause_resume_two_chunk_proof!(
        proof_config_reader_pause_resume_reverse,
        CHUNK_ONE_FRAME,
        0b10,
        CHUNK_ZERO_FRAME
    );

    /// Build an arbitrary valid non-complete pre-state with `prior_count` in
    /// `min_prior..=max_prior` distinct chunks in ANY subset and ANY arrival order
    /// (`SLOTS = 3`, `CAP = 7`, symbolic `total in 5..=7`, variable chunk lengths
    /// `1..=2`, arbitrary symbolic staging bytes).
    fn build_symbolic_partial_state_3(
        min_prior: usize,
        max_prior: usize,
    ) -> (
        usize,
        usize,
        [usize; 2],
        usize,
        bool,
        [u8; 7],
        [ChunkSlot; 3],
    ) {
        const CAP: usize = 7;
        const SLOTS: usize = 3;

        let total = usize::from(kani::any::<u8>());
        kani::assume((super::MIN_CONFIG_ENVELOPE_LEN..=CAP).contains(&total));
        let prior_count = usize::from(kani::any::<u8>());
        kani::assume((min_prior..=max_prior).contains(&prior_count));

        let staging: [u8; CAP] = kani::any();
        let mut slots = [ChunkSlot::default(); SLOTS];
        let mut prior_idx = [SLOTS; 2];
        let mut prior_received = 0usize;
        let mut has_chunk_0 = false;

        if prior_count >= 1 {
            let i0 = usize::from(kani::any::<u8>());
            let l0 = usize::from(kani::any::<u8>());
            kani::assume(i0 < SLOTS && (l0 == 1 || l0 == 2));
            prior_idx[0] = i0;
            slots[i0] = ChunkSlot {
                start: 0,
                len: l0 as u8,
            };
            prior_received = l0;
            if i0 == 0 {
                has_chunk_0 = true;
            }
        }
        if prior_count >= 2 {
            let i1 = usize::from(kani::any::<u8>());
            let l1 = usize::from(kani::any::<u8>());
            kani::assume(i1 < SLOTS && i1 != prior_idx[0] && (l1 == 1 || l1 == 2));
            prior_idx[1] = i1;
            slots[i1] = ChunkSlot {
                start: prior_received as u16,
                len: l1 as u8,
            };
            prior_received += l1;
            if i1 == 0 {
                has_chunk_0 = true;
            }
        }

        (
            total,
            prior_count,
            prior_idx,
            prior_received,
            has_chunk_0,
            staging,
            slots,
        )
    }

    fn verify_inductive_pending<const INCOMING_IS_CHUNK_ZERO: bool, const NEW_LEN: usize>(
    ) -> (usize, usize, [usize; 2], bool, usize) {
        const CAP: usize = 7;
        const SLOTS: usize = 3;

        let (total, prior_count, prior_idx, prior_received, has_chunk_0, mut staging, mut slots) =
            build_symbolic_partial_state_3(0, 2);

        let new_idx = if INCOMING_IS_CHUNK_ZERO {
            0
        } else {
            let idx = usize::from(kani::any::<u8>());
            kani::assume(idx == 1 || idx == 2);
            idx
        };
        kani::assume(new_idx != prior_idx[0] && new_idx != prior_idx[1]);
        kani::assume(prior_received + NEW_LEN < total);

        let staging_before = staging;
        let slots_before = slots;
        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: prior_received,
            total: if has_chunk_0 { Some(total) } else { None },
            state: State::Receiving,
        };
        assert!(partial_reader_invariant(&reader));

        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let payload_start = if INCOMING_IS_CHUNK_ZERO { 6 } else { 4 };
        let frame_len = payload_start + NEW_LEN;
        let mut frame = [0u8; 8];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = new_idx as u8;
        if INCOMING_IS_CHUNK_ZERO {
            frame[4] = total as u8;
        }
        frame[payload_start] = b0;
        if NEW_LEN == 2 {
            frame[payload_start + 1] = b1;
        }

        let mut validated = false;
        let res = reader.push_with_validator(&frame[..frame_len], |_| {
            validated = true;
            Ok(())
        });
        assert!(res == Ok(ReadProgress::Pending));
        assert!(!validated);
        assert!(partial_reader_invariant(&reader));
        assert!(reader.completed().is_none());
        assert!(reader.received == prior_received + NEW_LEN);
        assert!(
            reader.total
                == if has_chunk_0 || INCOMING_IS_CHUNK_ZERO {
                    Some(total)
                } else {
                    None
                }
        );

        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < CAP);
        if byte_witness < prior_received || byte_witness >= prior_received + NEW_LEN {
            assert!(reader.staging[byte_witness] == staging_before[byte_witness]);
        } else if byte_witness == prior_received {
            assert!(reader.staging[byte_witness] == b0);
        } else {
            assert!(reader.staging[byte_witness] == b1);
        }

        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < SLOTS);
        if slot_witness == new_idx {
            assert!(
                reader.slots[slot_witness].start == prior_received as u16
                    && reader.slots[slot_witness].len == NEW_LEN as u8
            );
        } else {
            assert!(
                reader.slots[slot_witness].start == slots_before[slot_witness].start
                    && reader.slots[slot_witness].len == slots_before[slot_witness].len
            );
        }

        (total, prior_count, prior_idx, has_chunk_0, new_idx)
    }

    /// OD-99 generalized induction (pending transitions):
    /// Together these four harnesses cover EVERY incoming chunk index `0..3`,
    /// EVERY incoming payload length `1..=2`, EVERY non-complete pre-existing
    /// subset (`0..=2` chunks in ANY arrival order) of `SLOTS = 3`, `CAP = 7`,
    /// symbolic `total in 5..=7`, variable prior lengths `1..=2`, and arbitrary
    /// symbolic staging and incoming bytes.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_pending_chunk_zero_len1() {
        let (total, prior_count, prior_idx, _has_chunk_0, _new_idx) =
            verify_inductive_pending::<true, 1>();
        kani::cover!(prior_count == 0 && total == 5);
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && prior_idx[0] < prior_idx[1]);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_pending_chunk_zero_len2() {
        let (total, prior_count, prior_idx, _has_chunk_0, _new_idx) =
            verify_inductive_pending::<true, 2>();
        kani::cover!(prior_count == 0 && total == 5);
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && prior_idx[0] < prior_idx[1] && total == 7);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && total == 7);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_pending_nonzero_len1() {
        let (_total, prior_count, prior_idx, has_chunk_0, new_idx) =
            verify_inductive_pending::<false, 1>();
        kani::cover!(prior_count == 0 && new_idx == 1);
        kani::cover!(prior_count == 0 && new_idx == 2);
        kani::cover!(prior_count == 1 && !has_chunk_0);
        kani::cover!(prior_count == 1 && has_chunk_0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_pending_nonzero_len2() {
        let (total, prior_count, prior_idx, has_chunk_0, new_idx) =
            verify_inductive_pending::<false, 2>();
        kani::cover!(prior_count == 0 && new_idx == 1);
        kani::cover!(prior_count == 0 && new_idx == 2);
        kani::cover!(prior_count == 1 && !has_chunk_0);
        kani::cover!(prior_count == 1 && has_chunk_0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && total == 7);
    }

    fn verify_inductive_duplicate<const DUP_IS_CHUNK_ZERO: bool, const DUP_LEN: usize>(
    ) -> (usize, [usize; 2], bool, usize) {
        const CAP: usize = 7;
        const SLOTS: usize = 3;

        let (total, prior_count, prior_idx, prior_received, has_chunk_0, mut staging, mut slots) =
            build_symbolic_partial_state_3(1, 2);
        kani::assume(prior_received < total);

        let dup_pos = usize::from(kani::any::<u8>());
        kani::assume(dup_pos < prior_count);
        let dup_idx = prior_idx[dup_pos];
        if DUP_IS_CHUNK_ZERO {
            kani::assume(dup_idx == 0);
        } else {
            kani::assume(dup_idx > 0);
        }
        let dup_slot = slots[dup_idx];
        kani::assume(usize::from(dup_slot.len) == DUP_LEN);
        let dup_start = usize::from(dup_slot.start);

        let payload_start = if DUP_IS_CHUNK_ZERO { 6 } else { 4 };
        let frame_len = payload_start + DUP_LEN;
        let mut frame = [0u8; 8];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = dup_idx as u8;
        if DUP_IS_CHUNK_ZERO {
            frame[4] = total as u8;
        }
        frame[payload_start] = staging[dup_start];
        if DUP_LEN == 2 {
            frame[payload_start + 1] = staging[dup_start + 1];
        }

        let staging_before = staging;
        let slots_before = slots;
        let total_before = if has_chunk_0 { Some(total) } else { None };
        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: prior_received,
            total: total_before,
            state: State::Receiving,
        };
        assert!(partial_reader_invariant(&reader));

        let mut validated = false;
        let res = reader.push_with_validator(&frame[..frame_len], |_| {
            validated = true;
            Ok(())
        });
        assert!(res == Ok(ReadProgress::Duplicate));
        assert!(!validated);
        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < CAP);
        assert!(reader.staging[byte_witness] == staging_before[byte_witness]);
        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < SLOTS);
        assert!(
            reader.slots[slot_witness].start == slots_before[slot_witness].start
                && reader.slots[slot_witness].len == slots_before[slot_witness].len
        );
        assert!(reader.received == prior_received);
        assert!(reader.total == total_before);
        assert!(reader.state == State::Receiving);
        assert!(partial_reader_invariant(&reader));

        (prior_count, prior_idx, has_chunk_0, dup_pos)
    }

    /// OD-99 generalized induction (exact duplicate preservation):
    /// Together these four harnesses cover EVERY occupied subset (`1..=2` chunks
    /// in ANY arrival order, `SLOTS = 3`, `CAP = 7`, symbolic `total in 5..=7`,
    /// variable prior lengths `1..=2`, arbitrary symbolic bytes) and re-delivery
    /// of ANY occupied chunk (`0..3`, length `1..=2`).
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_chunk_zero_len1() {
        let (prior_count, prior_idx, _has_chunk_0, dup_pos) =
            verify_inductive_duplicate::<true, 1>();
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && dup_pos == 0);
        kani::cover!(prior_count == 2 && dup_pos == 1 && prior_idx[0] > prior_idx[1]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_chunk_zero_len2() {
        let (prior_count, prior_idx, _has_chunk_0, dup_pos) =
            verify_inductive_duplicate::<true, 2>();
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && dup_pos == 0);
        kani::cover!(prior_count == 2 && dup_pos == 1 && prior_idx[0] > prior_idx[1]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_nonzero_len1() {
        let (prior_count, prior_idx, has_chunk_0, dup_pos) =
            verify_inductive_duplicate::<false, 1>();
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && has_chunk_0);
        kani::cover!(prior_count == 2 && !has_chunk_0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && dup_pos == 0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && dup_pos == 1);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_nonzero_len2() {
        let (prior_count, prior_idx, has_chunk_0, dup_pos) =
            verify_inductive_duplicate::<false, 2>();
        kani::cover!(prior_count == 1);
        kani::cover!(prior_count == 2 && has_chunk_0);
        kani::cover!(prior_count == 2 && !has_chunk_0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && dup_pos == 0);
        kani::cover!(prior_count == 2 && prior_idx[0] > prior_idx[1] && dup_pos == 1);
    }

    fn verify_inductive_duplicate_all_three_slots_pending<
        const DUP_IS_CHUNK_ZERO: bool,
        const DUP_LEN: usize,
    >() -> (usize, [usize; 3], usize) {
        const CAP: usize = 7;
        const SLOTS: usize = 3;

        let total = usize::from(kani::any::<u8>());
        kani::assume((super::MIN_CONFIG_ENVELOPE_LEN..=CAP).contains(&total));

        let i0 = usize::from(kani::any::<u8>());
        let i1 = usize::from(kani::any::<u8>());
        let i2 = usize::from(kani::any::<u8>());
        kani::assume(i0 < SLOTS && i1 < SLOTS && i2 < SLOTS);
        kani::assume(i0 != i1 && i0 != i2 && i1 != i2);
        let order = [i0, i1, i2];

        let l0 = usize::from(kani::any::<u8>());
        let l1 = usize::from(kani::any::<u8>());
        let l2 = usize::from(kani::any::<u8>());
        kani::assume((l0 == 1 || l0 == 2) && (l1 == 1 || l1 == 2) && (l2 == 1 || l2 == 2));
        let prior_received = l0 + l1 + l2;
        kani::assume(prior_received < total);

        let mut staging: [u8; CAP] = kani::any();
        let mut slots = [ChunkSlot::default(); SLOTS];
        slots[i0] = ChunkSlot {
            start: 0,
            len: l0 as u8,
        };
        slots[i1] = ChunkSlot {
            start: l0 as u16,
            len: l1 as u8,
        };
        slots[i2] = ChunkSlot {
            start: (l0 + l1) as u16,
            len: l2 as u8,
        };

        let dup_idx = if DUP_IS_CHUNK_ZERO {
            0
        } else {
            let idx = usize::from(kani::any::<u8>());
            kani::assume(idx == 1 || idx == 2);
            idx
        };
        let dup_slot = slots[dup_idx];
        kani::assume(usize::from(dup_slot.len) == DUP_LEN);
        let dup_start = usize::from(dup_slot.start);

        let payload_start = if DUP_IS_CHUNK_ZERO { 6 } else { 4 };
        let frame_len = payload_start + DUP_LEN;
        let mut frame = [0u8; 8];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = dup_idx as u8;
        if DUP_IS_CHUNK_ZERO {
            frame[4] = total as u8;
        }
        frame[payload_start] = staging[dup_start];
        if DUP_LEN == 2 {
            frame[payload_start + 1] = staging[dup_start + 1];
        }

        let staging_before = staging;
        let slots_before = slots;
        let total_before = Some(total);
        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: prior_received,
            total: total_before,
            state: State::Receiving,
        };
        assert!(partial_reader_invariant(&reader));

        let mut validated = false;
        let res = reader.push_with_validator(&frame[..frame_len], |_| {
            validated = true;
            Ok(())
        });
        assert!(res == Ok(ReadProgress::Duplicate));
        assert!(!validated);
        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < CAP);
        assert!(reader.staging[byte_witness] == staging_before[byte_witness]);
        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < SLOTS);
        assert!(
            reader.slots[slot_witness].start == slots_before[slot_witness].start
                && reader.slots[slot_witness].len == slots_before[slot_witness].len
        );
        assert!(reader.received == prior_received);
        assert!(reader.total == total_before);
        assert!(reader.state == State::Receiving);
        assert!(partial_reader_invariant(&reader));

        (total, order, dup_idx)
    }

    /// OD-99 follow-up witness: all three slots occupied while still pending
    /// (`l0 + l1 + l2 < total`, e.g. `3 × 1 B` chunks at `total = 5`).
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_all_three_slots_pending_chunk_zero() {
        let (total, order, _dup_idx) =
            verify_inductive_duplicate_all_three_slots_pending::<true, 1>();
        kani::cover!(total == 5);
        kani::cover!(total == 7);
        kani::cover!(order[0] > order[1] && order[1] > order[2]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_all_three_slots_pending_nonzero() {
        let (total, order, dup_idx) =
            verify_inductive_duplicate_all_three_slots_pending::<false, 1>();
        kani::cover!(total == 5 && dup_idx == 1);
        kani::cover!(total == 7 && dup_idx == 2);
        kani::cover!(order[0] > order[1] && order[1] > order[2]);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_all_three_slots_pending_chunk_zero_len2() {
        let (total, order, _) = verify_inductive_duplicate_all_three_slots_pending::<true, 2>();
        kani::cover!(total == 5);
        kani::cover!(total == 7);
        kani::cover!(order[0] == 2 && order[1] == 1 && order[2] == 0);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_duplicate_all_three_slots_pending_nonzero_len2() {
        let (total, order, dup_idx) =
            verify_inductive_duplicate_all_three_slots_pending::<false, 2>();
        kani::cover!(total == 5 && dup_idx == 1);
        kani::cover!(total == 7 && dup_idx == 2);
        kani::cover!(order[0] == 2 && order[1] == 1 && order[2] == 0);
    }

    fn verify_inductive_conflicting_duplicate<
        const DUP_IS_CHUNK_ZERO: bool,
        const BAD_LEN: usize,
    >() -> (usize, u8) {
        let (total, prior_count, prior_idx, prior_received, has_chunk_0, mut staging, mut slots) =
            build_symbolic_partial_state_3(1, 2);
        kani::assume(prior_received < total);

        let dup_pos = usize::from(kani::any::<u8>());
        kani::assume(dup_pos < prior_count);
        let dup_idx = prior_idx[dup_pos];
        if DUP_IS_CHUNK_ZERO {
            kani::assume(dup_idx == 0);
        } else {
            kani::assume(dup_idx > 0);
        }
        let dup_slot = slots[dup_idx];
        let dup_start = usize::from(dup_slot.start);
        let dup_len = usize::from(dup_slot.len);

        // 0 = mutated byte (same len), 1 = mismatched len, 2 = mismatched total (chunk 0 only)
        let conflict_kind: u8 = kani::any();
        if DUP_IS_CHUNK_ZERO {
            kani::assume(conflict_kind <= 2);
        } else {
            kani::assume(conflict_kind <= 1);
        }
        let mut b0 = staging[dup_start];
        let mut b1 = if dup_len == 2 {
            staging[dup_start + 1]
        } else {
            0
        };
        let mut bad_total = total;
        match conflict_kind {
            0 => {
                kani::assume(dup_len == BAD_LEN);
                let flip_second: bool = kani::any();
                let delta: u8 = kani::any();
                kani::assume(delta != 0);
                if flip_second && BAD_LEN == 2 {
                    b1 ^= delta;
                } else {
                    b0 ^= delta;
                }
            }
            1 => {
                kani::assume(dup_len != BAD_LEN);
                if BAD_LEN == 2 {
                    b1 = kani::any();
                }
            }
            _ => {
                kani::assume(dup_len == BAD_LEN);
                let alt_total = usize::from(kani::any::<u8>());
                kani::assume(alt_total != 0 && alt_total != total);
                bad_total = alt_total;
            }
        }

        let payload_start = if DUP_IS_CHUNK_ZERO { 6 } else { 4 };
        let frame_len = payload_start + BAD_LEN;
        let mut frame = [0u8; 8];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = dup_idx as u8;
        if DUP_IS_CHUNK_ZERO {
            frame[4] = bad_total as u8;
        }
        frame[payload_start] = b0;
        if BAD_LEN == 2 {
            frame[payload_start + 1] = b1;
        }

        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: prior_received,
            total: if has_chunk_0 { Some(total) } else { None },
            state: State::Receiving,
        };
        assert!(partial_reader_invariant(&reader));

        let mut validated = false;
        let res = reader.push_with_validator(&frame[..frame_len], |_| {
            validated = true;
            Ok(())
        });
        assert!(res == Err(super::ReadError::ConflictingDuplicate));
        assert!(!validated);
        assert!(reader.state == State::Failed);
        assert!(reader.completed().is_none());

        (prior_count, conflict_kind)
    }

    /// Negative companion to exact-duplicate induction:
    /// From ANY occupied subset (`1..=2` chunks in ANY order), any duplicate with
    /// a mutated payload byte, mismatched length, or mismatched advertised total
    /// fails with `ReadError::ConflictingDuplicate`, transitions to `State::Failed`,
    /// never calls the validator, and publishes nothing.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_conflicting_duplicate_chunk_zero_len1() {
        let (prior_count, conflict_kind) = verify_inductive_conflicting_duplicate::<true, 1>();
        kani::cover!(conflict_kind == 0 && prior_count == 2);
        kani::cover!(conflict_kind == 1 && prior_count == 2);
        kani::cover!(conflict_kind == 2 && prior_count == 2);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_conflicting_duplicate_chunk_zero_len2() {
        let (prior_count, conflict_kind) = verify_inductive_conflicting_duplicate::<true, 2>();
        kani::cover!(conflict_kind == 0 && prior_count == 2);
        kani::cover!(conflict_kind == 1 && prior_count == 2);
        kani::cover!(conflict_kind == 2 && prior_count == 2);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_conflicting_duplicate_nonzero_len1() {
        let (prior_count, conflict_kind) = verify_inductive_conflicting_duplicate::<false, 1>();
        kani::cover!(conflict_kind == 0 && prior_count == 2);
        kani::cover!(conflict_kind == 1 && prior_count == 2);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_conflicting_duplicate_nonzero_len2() {
        let (prior_count, conflict_kind) = verify_inductive_conflicting_duplicate::<false, 2>();
        kani::cover!(conflict_kind == 0 && prior_count == 2);
        kani::cover!(conflict_kind == 1 && prior_count == 2);
    }

    /// OD-99 generalized variable-size in-place reorder (3 chunks, ALL 6 arrival
    /// permutations, ALL non-empty variable splits for `total in 5..=8`, arbitrary
    /// symbolic payload bytes).
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_config_reader_reorder_three_chunks_all_orders_symbolic_bytes() {
        const CAP: usize = 8;
        const CHUNKS: usize = 3;

        let total = usize::from(kani::any::<u8>());
        kani::assume((super::MIN_CONFIG_ENVELOPE_LEN..=CAP).contains(&total));
        let cut1 = usize::from(kani::any::<u8>());
        let cut2 = usize::from(kani::any::<u8>());
        kani::assume(1 <= cut1 && cut1 < cut2 && cut2 < total);

        let wire_start = [0usize, cut1, cut2];
        let chunk_len = [cut1, cut2 - cut1, total - cut2];

        // Arbitrary arrival permutation of [0, 1, 2] (all 6 orders).
        let p0 = usize::from(kani::any::<u8>());
        let p1 = usize::from(kani::any::<u8>());
        let p2 = usize::from(kani::any::<u8>());
        kani::assume(p0 < CHUNKS && p1 < CHUNKS && p2 < CHUNKS);
        kani::assume(p0 != p1 && p0 != p2 && p1 != p2);

        let l0 = chunk_len[p0];
        let l1 = chunk_len[p1];
        let l2 = chunk_len[p2];
        let ws0 = wire_start[p0];
        let ws1 = wire_start[p1];
        let ws2 = wire_start[p2];

        let expected: [u8; CAP] = kani::any();
        let tail_fill: u8 = kani::any();
        let src_byte = |pos: usize| -> u8 {
            if pos < l0 {
                expected[ws0 + pos]
            } else if pos < l0 + l1 {
                expected[ws1 + (pos - l0)]
            } else if pos < total {
                expected[ws2 + (pos - l0 - l1)]
            } else {
                tail_fill
            }
        };
        let mut staging = [
            src_byte(0),
            src_byte(1),
            src_byte(2),
            src_byte(3),
            src_byte(4),
            src_byte(5),
            src_byte(6),
            src_byte(7),
        ];
        let mut slots = [ChunkSlot::default(); CHUNKS];
        slots[p0] = ChunkSlot {
            start: 0,
            len: l0 as u8,
        };
        slots[p1] = ChunkSlot {
            start: l0 as u16,
            len: l1 as u8,
        };
        slots[p2] = ChunkSlot {
            start: (l0 + l1) as u16,
            len: l2 as u8,
        };

        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: total,
            total: Some(total),
            state: State::Receiving,
        };
        assert!(reader.order_chunks_in_place() == Ok(()));

        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < CAP);
        if byte_witness < total {
            assert!(reader.staging[byte_witness] == expected[byte_witness]);
        } else {
            assert!(reader.staging[byte_witness] == tail_fill);
        }

        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < CHUNKS);
        assert!(
            reader.slots[slot_witness].start == wire_start[slot_witness] as u16
                && reader.slots[slot_witness].len == chunk_len[slot_witness] as u8
        );

        kani::cover!(p0 == 0 && p1 == 1 && p2 == 2);
        kani::cover!(p0 == 0 && p1 == 2 && p2 == 1);
        kani::cover!(p0 == 1 && p1 == 0 && p2 == 2);
        kani::cover!(p0 == 1 && p1 == 2 && p2 == 0);
        kani::cover!(p0 == 2 && p1 == 0 && p2 == 1);
        kani::cover!(p0 == 2 && p1 == 1 && p2 == 0);
        kani::cover!(total == 5 && chunk_len[0] != chunk_len[2]);
        kani::cover!(total == CAP && chunk_len[0] == 1 && chunk_len[2] == 1);
    }

    fn verify_reorder_four_chunks<const FIRST_CHUNK_HI: bool>(
    ) -> (usize, usize, usize, usize, usize, [usize; 4]) {
        const CAP: usize = 7;
        const CHUNKS: usize = 4;

        let total = usize::from(kani::any::<u8>());
        kani::assume((super::MIN_CONFIG_ENVELOPE_LEN..=CAP).contains(&total));
        let cut1 = usize::from(kani::any::<u8>());
        let cut2 = usize::from(kani::any::<u8>());
        let cut3 = usize::from(kani::any::<u8>());
        kani::assume(1 <= cut1 && cut1 < cut2 && cut2 < cut3 && cut3 < total);

        let wire_start = [0usize, cut1, cut2, cut3];
        let chunk_len = [cut1, cut2 - cut1, cut3 - cut2, total - cut3];

        let p0 = usize::from(kani::any::<u8>());
        let p1 = usize::from(kani::any::<u8>());
        let p2 = usize::from(kani::any::<u8>());
        let p3 = usize::from(kani::any::<u8>());
        if FIRST_CHUNK_HI {
            kani::assume(p0 == 2 || p0 == 3);
        } else {
            kani::assume(p0 == 0 || p0 == 1);
        }
        kani::assume(p1 < CHUNKS && p2 < CHUNKS && p3 < CHUNKS);
        kani::assume(p0 != p1 && p0 != p2 && p0 != p3 && p1 != p2 && p1 != p3 && p2 != p3);

        let l0 = chunk_len[p0];
        let l1 = chunk_len[p1];
        let l2 = chunk_len[p2];
        let l3 = chunk_len[p3];
        let ws0 = wire_start[p0];
        let ws1 = wire_start[p1];
        let ws2 = wire_start[p2];
        let ws3 = wire_start[p3];

        let expected: [u8; CAP] = kani::any();
        let tail_fill: u8 = kani::any();
        let src_byte = |pos: usize| -> u8 {
            if pos < l0 {
                expected[ws0 + pos]
            } else if pos < l0 + l1 {
                expected[ws1 + (pos - l0)]
            } else if pos < l0 + l1 + l2 {
                expected[ws2 + (pos - l0 - l1)]
            } else if pos < total {
                expected[ws3 + (pos - l0 - l1 - l2)]
            } else {
                tail_fill
            }
        };
        let mut staging = [
            src_byte(0),
            src_byte(1),
            src_byte(2),
            src_byte(3),
            src_byte(4),
            src_byte(5),
            src_byte(6),
        ];
        let mut slots = [ChunkSlot::default(); CHUNKS];
        slots[p0] = ChunkSlot {
            start: 0,
            len: l0 as u8,
        };
        slots[p1] = ChunkSlot {
            start: l0 as u16,
            len: l1 as u8,
        };
        slots[p2] = ChunkSlot {
            start: (l0 + l1) as u16,
            len: l2 as u8,
        };
        slots[p3] = ChunkSlot {
            start: (l0 + l1 + l2) as u16,
            len: l3 as u8,
        };

        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: total,
            total: Some(total),
            state: State::Receiving,
        };
        assert!(reader.order_chunks_in_place() == Ok(()));

        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < CAP);
        if byte_witness < total {
            assert!(reader.staging[byte_witness] == expected[byte_witness]);
        } else {
            assert!(reader.staging[byte_witness] == tail_fill);
        }

        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < CHUNKS);
        assert!(
            reader.slots[slot_witness].start == wire_start[slot_witness] as u16
                && reader.slots[slot_witness].len == chunk_len[slot_witness] as u8
        );

        (p0, p1, p2, p3, total, chunk_len)
    }

    /// OD-99 generalized variable-size in-place reorder (4 chunks, `p0 in {0, 1}`):
    /// Together with `proof_config_reader_reorder_four_chunks_first_hi_symbolic_bytes`,
    /// covers ALL 24 arrival permutations × ALL variable 4-chunk splits of
    /// `total in 5..=7` × arbitrary symbolic payload bytes.
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_config_reader_reorder_four_chunks_first_lo_symbolic_bytes() {
        let (p0, p1, p2, p3, total, chunk_len) = verify_reorder_four_chunks::<false>();
        kani::cover!(p0 == 0 && p1 == 1 && p2 == 2 && p3 == 3);
        kani::cover!(p0 == 1 && p1 == 3 && p2 == 0 && p3 == 2);
        kani::cover!(total == 7 && chunk_len[1] == 3 && chunk_len[2] == 2);
    }

    /// OD-99 generalized variable-size in-place reorder (4 chunks, `p0 in {2, 3}`):
    /// Companion half to `proof_config_reader_reorder_four_chunks_first_lo_symbolic_bytes`.
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_config_reader_reorder_four_chunks_first_hi_symbolic_bytes() {
        let (p0, p1, p2, p3, total, chunk_len) = verify_reorder_four_chunks::<true>();
        kani::cover!(p0 == 3 && p1 == 2 && p2 == 1 && p3 == 0);
        kani::cover!(p0 == 2 && p1 == 0 && p2 == 3 && p3 == 1);
        kani::cover!(total == 7 && chunk_len[0] == 3 && chunk_len[3] == 2);
    }

    fn verify_inductive_completion<const P2: usize, const LAST_LEN: usize>() {
        const TOTAL: usize = 6;
        const CHUNKS: usize = 3;
        let prior_received: usize = TOTAL - LAST_LEN;

        let p0 = usize::from(kani::any::<u8>());
        let p1 = usize::from(kani::any::<u8>());
        kani::assume(p0 < CHUNKS && p1 < CHUNKS && p0 != p1 && p0 != P2 && p1 != P2);

        let l0 = usize::from(kani::any::<u8>());
        kani::assume(1 <= l0 && l0 < prior_received);
        let l1 = prior_received - l0;

        let mut chunk_len = [0usize; CHUNKS];
        chunk_len[p0] = l0;
        chunk_len[p1] = l1;
        chunk_len[P2] = LAST_LEN;
        let wire_start = [0usize, chunk_len[0], chunk_len[0] + chunk_len[1]];

        let ws0 = wire_start[p0];
        let ws1 = wire_start[p1];
        let last_ws = wire_start[P2];

        let expected: [u8; TOTAL] = kani::any();
        let fill: u8 = kani::any();
        let src_byte = |pos: usize| -> u8 {
            if pos < l0 {
                expected[ws0 + pos]
            } else if pos < prior_received {
                expected[ws1 + (pos - l0)]
            } else {
                fill
            }
        };
        let mut staging = [
            src_byte(0),
            src_byte(1),
            src_byte(2),
            src_byte(3),
            src_byte(4),
            src_byte(5),
        ];
        let mut slots = [ChunkSlot::default(); CHUNKS];
        slots[p0] = ChunkSlot {
            start: 0,
            len: l0 as u8,
        };
        slots[p1] = ChunkSlot {
            start: l0 as u16,
            len: l1 as u8,
        };

        let has_chunk_0 = P2 != 0;
        let mut reader = ConfigReader {
            staging: &mut staging,
            slots: &mut slots,
            received: prior_received,
            total: if has_chunk_0 { Some(TOTAL) } else { None },
            state: State::Receiving,
        };
        assert!(partial_reader_invariant(&reader));

        let payload_start = if P2 == 0 { 6 } else { 4 };
        let frame_len = payload_start + LAST_LEN;
        let mut frame = [0u8; 10];
        frame[0] = ACK;
        frame[1] = CONFIG_READ;
        frame[2] = P2 as u8;
        if P2 == 0 {
            frame[4] = TOTAL as u8;
        }
        let mut i = 0usize;
        while i < LAST_LEN {
            frame[payload_start + i] = expected[last_ws + i];
            i += 1;
        }

        let byte_witness = usize::from(kani::any::<u8>());
        kani::assume(byte_witness < TOTAL);
        let mut validated = false;
        let res = reader.push_with_validator(&frame[..frame_len], |published| {
            validated = true;
            assert!(published.len() == TOTAL);
            assert!(published[byte_witness] == expected[byte_witness]);
            Ok(())
        });
        assert!(res == Ok(ReadProgress::Complete));
        assert!(validated);
        assert!(reader.state == State::Complete);
        assert!(reader.received == TOTAL);
        assert!(reader.total == Some(TOTAL));
        let completed = reader.completed();
        assert!(completed.is_some());
        if let Some(published) = completed {
            assert!(published.len() == TOTAL);
            assert!(published[byte_witness] == expected[byte_witness]);
        }

        let slot_witness = usize::from(kani::any::<u8>());
        kani::assume(slot_witness < CHUNKS);
        assert!(
            reader.slots[slot_witness].start == wire_start[slot_witness] as u16
                && reader.slots[slot_witness].len == chunk_len[slot_witness] as u8
        );

        kani::cover!(p0 < p1 && l0 != l1);
        kani::cover!(p0 > p1 && l0 != l1);
        kani::cover!(p0 > p1 && l0 == 1);
    }

    /// OD-99 generalized induction (completion step via `push_with_validator`):
    /// From ANY valid 2-chunk pre-state (`SLOTS = 3`, `CAP = 6`, `total = 6`,
    /// both arrival orders of the prior 2 chunks, symbolic variable prior lengths
    /// `1..=4` summing to `6 - LAST_LEN`, arbitrary symbolic payload bytes),
    /// pushing the completing chunk (index `0`, `1`, or `2`; length `1` or `2`)
    /// decodes, stages, reorders in place, validates canonical wire bytes, and
    /// publishes `completed()`. Full variable-split reorder across all 6
    /// three-chunk orders (`total in 5..=8`, `CAP = 8`) and all 24 four-chunk
    /// orders (`total in 5..=7`, `CAP = 7`) is proved in
    /// `proof_config_reader_reorder_*_symbolic_bytes`.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_0_len1() {
        verify_inductive_completion::<0, 1>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_0_len2() {
        verify_inductive_completion::<0, 2>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_1_len1() {
        verify_inductive_completion::<1, 1>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_1_len2() {
        verify_inductive_completion::<1, 2>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_2_len1() {
        verify_inductive_completion::<2, 1>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_config_reader_inductive_completion_last_chunk_2_len2() {
        verify_inductive_completion::<2, 2>();
    }
}
