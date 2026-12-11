//! Reassemble CONFIG_READ notifications in caller-owned storage.
use crate::config::{decode_config, validate_config_packets, ConfigError};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireReader;

const FIRST_DATA_LEN: usize = wire::MAX_RESPONSE_DATA_SIZE as usize - 6;
const NEXT_DATA_LEN: usize = wire::MAX_RESPONSE_DATA_SIZE as usize - 4;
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
    ConflictingDuplicate,
    Config(ConfigError),
    Terminal,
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

/// Reassembles one read with separate staging and output buffers. Each must
/// hold the advertised config length. Allocate one slot per supported chunk;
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
    output: &'a mut [u8],
    slots: &'a mut [ChunkSlot],
    received: usize,
    total: Option<usize>,
    state: State,
}

impl<'a> ConfigReader<'a> {
    pub fn new(staging: &'a mut [u8], output: &'a mut [u8], slots: &'a mut [ChunkSlot]) -> Self {
        slots.fill(ChunkSlot::default());
        Self {
            staging,
            output,
            slots,
            received: 0,
            total: None,
            state: State::Receiving,
        }
    }

    /// Consume a complete plaintext CONFIG_READ response from a streaming Session.
    pub fn push(&mut self, frame: &[u8]) -> Result<ReadProgress, ReadError> {
        if self.state != State::Receiving {
            return Err(ReadError::Terminal);
        }
        let result = self.accept(frame);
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
        Some(&self.output[..self.total?])
    }

    fn accept(&mut self, frame: &[u8]) -> Result<ReadProgress, ReadError> {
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
            if total < 5 {
                return Err(ReadError::InvalidChunk);
            }
            if total > self.output.len() || total > self.staging.len() {
                return Err(ReadError::Capacity);
            }
            if self.received + payload.len() > total
                || self
                    .slots
                    .iter()
                    .enumerate()
                    .any(|(i, slot)| slot.len != 0 && i >= total)
            {
                return Err(ReadError::InvalidChunk);
            }
            self.total = Some(total);
        }
        let end = self
            .received
            .checked_add(payload.len())
            .ok_or(ReadError::Capacity)?;
        if end > self.staging.len() || end > u16::MAX as usize {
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
            let mut written = 0;
            for slot in self.slots.iter() {
                if slot.len == 0 {
                    break;
                }
                let start = usize::from(slot.start);
                let len = usize::from(slot.len);
                self.output[written..written + len]
                    .copy_from_slice(&self.staging[start..start + len]);
                written += len;
                if written == self.received {
                    break;
                }
            }
            if written == self.received {
                let packets = decode_config(&self.output[..written]).map_err(ReadError::Config)?;
                validate_config_packets(packets).map_err(ReadError::Config)?;
                self.state = State::Complete;
                return Ok(ReadProgress::Complete);
            }
            return Err(ReadError::InvalidChunk);
        }
        Ok(ReadProgress::Pending)
    }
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
            let expected_start = usize::from(has_one);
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
            let expected_start = if has_zero { FIRST_CHUNK_DATA_LEN } else { 0 };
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

    /// One arrival order: `first` then a duplicate of `first`, then `second`.
    /// A separate harness per order keeps each proof small; the shared
    /// invariant holds before and after every transition.
    macro_rules! two_chunk_order_proof {
        ($harness:ident, $first_frame:ident, $first_mask:expr, $second_frame:ident, $first_progress:expr) => {
            #[kani::proof]
            #[kani::unwind(12)]
            fn $harness() {
                let mut staging = [0; CONFIG_LEN];
                let mut output = [0; CONFIG_LEN];
                let mut slots = [ChunkSlot::default(); 2];
                let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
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
                let mut output_before_duplicate = [0; CONFIG_LEN];
                output_before_duplicate.copy_from_slice(reader.output);
                let slots_before_duplicate = [reader.slots[0], reader.slots[1]];
                assert!(reader.push(&$first_frame) == Ok(ReadProgress::Duplicate));
                assert!(reader.received == received_before_duplicate);
                assert!(reader.total == total_before_duplicate);
                assert!(reader.state == state_before_duplicate);
                assert!(reader.staging == staging_before_duplicate);
                assert!(reader.output == output_before_duplicate);
                assert!(reader.slots == slots_before_duplicate);
                assert!(reader_invariant(&reader, $first_mask, probe));
                assert!(reader.push(&$second_frame) == Ok(ReadProgress::Complete));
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

    #[kani::proof]
    fn proof_config_reader_initial_state_and_bad_total() {
        let mut staging = [0; CONFIG_LEN];
        let mut output = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot { start: 7, len: 1 }; 2];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
        assert!(reader.received == 0);
        assert!(reader.total.is_none());
        assert!(reader.completed().is_none());
        assert!(reader
            .slots
            .iter()
            .all(|slot| *slot == ChunkSlot::default()));

        let invalid_total: u16 = kani::any();
        kani::assume(invalid_total < 5);
        let frame = [ACK, CONFIG_READ, 0, 0, invalid_total as u8, 0, 1];
        assert!(reader.push(&frame) == Err(super::ReadError::InvalidChunk));
        assert!(reader.completed().is_none());
        assert!(reader.push(&frame) == Err(super::ReadError::Terminal));
    }

    #[kani::proof]
    fn proof_config_reader_conflicting_duplicate_no_publish() {
        let mut staging = [0; CONFIG_LEN];
        let mut output = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
        assert!(reader.push(&CHUNK_ZERO_FRAME) == Ok(ReadProgress::Pending));
        let conflicting = [ACK, CONFIG_READ, 0, 0, CONFIG_LEN as u8, 0, CONFIG[0] ^ 1];
        assert!(reader.push(&conflicting) == Err(super::ReadError::ConflictingDuplicate));
        assert!(reader.completed().is_none());
        assert!(reader.push(&CHUNK_ONE_FRAME) == Err(super::ReadError::Terminal));
    }

    #[kani::proof]
    fn proof_config_reader_capacity_no_publish() {
        let mut staging = [0; CONFIG_LEN];
        let mut output = [0; CONFIG_LEN - 1];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
        assert!(reader.push(&CHUNK_ZERO_FRAME) == Err(super::ReadError::Capacity));
        assert!(reader.completed().is_none());
    }

    #[kani::proof]
    fn proof_config_reader_missing_index_no_publish() {
        let mut staging = [0; CONFIG_LEN];
        let mut output = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 3];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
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
        let mut output = [0; CONFIG_LEN];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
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
    fn proof_config_reader_invalid_known_tlv_no_publish() {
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
        let mut output = [0; TOTAL];
        let mut slots = [ChunkSlot::default(); 2];
        let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
        assert!(reader.push(&first) == Ok(ReadProgress::Pending));
        assert!(
            reader.push(&last)
                == Err(super::ReadError::Config(
                    crate::config::ConfigError::ReservedBits
                ))
        );
        assert!(reader.completed().is_none());
    }
}
