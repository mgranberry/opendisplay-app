//! Reassemble CONFIG_READ notifications in caller-owned storage.
use crate::config::{decode_config, ConfigError, PacketReader};
use crate::generated::{tlv_schema as tlv, wire_constants as wire};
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
                validate_packets(packets)?;
                self.state = State::Complete;
                return Ok(ReadProgress::Complete);
            }
            return Err(ReadError::InvalidChunk);
        }
        Ok(ReadProgress::Pending)
    }
}

fn validate_packets(bytes: &[u8]) -> Result<(), ReadError> {
    let mut reader = PacketReader::new(bytes);
    while let Some(packet) = reader.next_packet().map_err(ReadError::Config)? {
        macro_rules! check {
            ($($kind:ident),* $(,)?) => {
                match packet.id {
                    $(tlv::$kind::ID => { tlv::$kind::decode(packet.body).map_err(ReadError::Config)?; })*
                    // Burned legacy and unknown length-prefixed records remain opaque.
                    _ => {}
                }
            };
        }
        check!(
            SystemConfig,
            ManufacturerData,
            PowerOption,
            DisplayConfig,
            LedConfig,
            SensorData,
            DataBus,
            BinaryInputs,
            WifiConfig,
            SecurityConfig,
            TouchController,
            PassiveBuzzer,
            NfcConfig,
            FlashConfig,
            DataExtended,
            FindMyConfig,
            DisplayMode,
            DisplayLut,
            DisplayCalibration,
            DisplayPanel,
            ActionTable
        );
    }
    Ok(())
}
