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
                validate_receiving_resume(slots, received, total)?;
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

    /// Consume the reader and return the validated configuration slice directly
    /// from the caller's staging buffer (`'a`) once reassembly is complete.
    pub fn into_completed(self) -> Option<&'a [u8]> {
        if self.state != State::Complete {
            return None;
        }
        let total = self.total?;
        Some(&self.staging[..total])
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
            return self.check_duplicate_slot(slot, payload, total);
        }
        if let Some(total) = total {
            self.apply_chunk_zero_total(total, payload.len())?;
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

    #[inline(always)]
    fn check_duplicate_slot(
        &self,
        slot: ChunkSlot,
        payload: &[u8],
        total: Option<usize>,
    ) -> Result<ReadProgress, ReadError> {
        let start = usize::from(slot.start);
        if usize::from(slot.len) != payload.len()
            || self.staging[start..start + payload.len()] != *payload
            || total.is_some_and(|value| self.total != Some(value))
        {
            return Err(ReadError::ConflictingDuplicate);
        }
        Ok(ReadProgress::Duplicate)
    }

    #[inline(always)]
    fn apply_chunk_zero_total(
        &mut self,
        total: usize,
        payload_len: usize,
    ) -> Result<(), ReadError> {
        if total < MIN_CONFIG_ENVELOPE_LEN {
            return Err(ReadError::InvalidChunk);
        }
        if total > self.staging.len() {
            return Err(ReadError::ExceedsDeviceBudget);
        }
        if self.received + payload_len > total {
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
        Ok(())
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
                self.rotate_chunk_into_place(
                    chunk_index,
                    target_start,
                    current_start,
                    current_end,
                )?;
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

    #[inline(always)]
    fn rotate_chunk_into_place(
        &mut self,
        chunk_index: usize,
        target_start: usize,
        current_start: usize,
        current_end: usize,
    ) -> Result<(), ReadError> {
        // Rotate `staging[target_start..current_end]` right by `target_len` in place
        // via three linear reversals: O(n) moves and O(1) extra space.
        let target_len = current_end - current_start;
        reverse_range(self.staging, target_start, current_start);
        reverse_range(self.staging, current_start, current_end);
        reverse_range(self.staging, target_start, current_end);
        let mut index = chunk_index + 1;
        while index < self.slots.len() {
            let slot = self.slots[index];
            let start = usize::from(slot.start);
            if slot.len != 0 && start >= target_start && start < current_start {
                self.slots[index].start =
                    u16::try_from(start + target_len).map_err(|_| ReadError::InvalidChunk)?;
            }
            index += 1;
        }
        self.slots[chunk_index].start =
            u16::try_from(target_start).map_err(|_| ReadError::InvalidChunk)?;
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

#[inline(always)]
fn validate_receiving_resume(
    slots: &[ChunkSlot],
    received: usize,
    total: Option<usize>,
) -> Result<(), ReadError> {
    if let Some(total) = total {
        if total < MIN_CONFIG_ENVELOPE_LEN || received >= total {
            return Err(ReadError::InvalidChunk);
        }
        let Some(first) = slots.first() else {
            return Err(ReadError::Capacity);
        };
        if first.len == 0 {
            return Err(ReadError::InvalidChunk);
        }
    } else if slots.first().is_some_and(|first| first.len != 0) {
        return Err(ReadError::InvalidChunk);
    }
    validate_slots_partition(slots, received, total, false)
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
        if total.is_some_and(|t| slot_index >= t) {
            return Err(ReadError::InvalidChunk);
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
        if !require_ordered && has_overlapping_slot(&slots[..slot_index], start, end) {
            return Err(ReadError::InvalidChunk);
        }
    }
    if range_sum != received {
        return Err(ReadError::InvalidChunk);
    }
    Ok(())
}

#[inline(always)]
fn has_overlapping_slot(earlier_slots: &[ChunkSlot], start: usize, end: usize) -> bool {
    for earlier in earlier_slots {
        if earlier.len == 0 {
            continue;
        }
        let earlier_start = usize::from(earlier.start);
        let earlier_end = earlier_start + usize::from(earlier.len);
        if start < earlier_end && earlier_start < end {
            return true;
        }
    }
    false
}

fn validate_received(bytes: &[u8]) -> Result<(), ReadError> {
    let packets = decode_config(bytes).map_err(ReadError::Config)?;
    validate_config_packets(packets).map_err(ReadError::Config)
}

#[cfg(kani)]
mod proofs;
