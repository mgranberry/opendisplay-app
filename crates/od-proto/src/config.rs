//! Outer configuration framing and CRC-16/CCITT-FALSE.

use crate::generated::tlv_schema::{
    legacy_body_len, ActionTable, DisplayCalibration, DisplayLut, DisplayMode, DisplayPanel,
};
use crate::wire::WireReader;

const LENGTH_PREFIXED_PACKET_ID: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Truncated,
    InvalidLength,
    UnsupportedVersion,
    InvalidCrc,
    InvalidBody,
    UnknownPacket,
    ReservedBits,
    BufferTooShort,
}

/// Calculates the CRC of a configuration with its length bytes set to zero.
pub fn config_crc(bytes_without_crc: &[u8]) -> Result<u16, ConfigError> {
    if bytes_without_crc.len() < 3 {
        return Err(ConfigError::Truncated);
    }
    let mut crc = 0xffffu16;
    for (index, byte) in bytes_without_crc.iter().enumerate() {
        let value = if index < 2 { 0 } else { *byte };
        crc ^= u16::from(value) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    Ok(crc)
}

/// Validates an outer configuration and returns the bounded packet bytes.
pub fn decode_config(input: &[u8]) -> Result<&[u8], ConfigError> {
    if input.len() < 5 {
        return Err(ConfigError::Truncated);
    }
    let length = u16::from_le_bytes([input[0], input[1]]) as usize;
    if length != 0 && length != input.len() {
        return Err(ConfigError::InvalidLength);
    }
    if input[2] != 1 {
        return Err(ConfigError::UnsupportedVersion);
    }
    let crc_offset = input.len() - 2;
    let expected = u16::from_le_bytes([input[crc_offset], input[crc_offset + 1]]);
    if config_crc(&input[..crc_offset])? != expected {
        return Err(ConfigError::InvalidCrc);
    }
    Ok(&input[3..crc_offset])
}

impl From<crate::wire::BufferTooShort> for ConfigError {
    fn from(_: crate::wire::BufferTooShort) -> Self {
        Self::BufferTooShort
    }
}

/// Validate length-prefixed packet payloads before decoding their fields.
pub fn validate_tail(id: u8, head: &[u8], tail: &[u8]) -> Result<(), ConfigError> {
    let valid = match id {
        DisplayMode::ID if head.len() == DisplayMode::HEAD_LEN => {
            let offset = DisplayMode::SEQ_LEN_OFFSET;
            let sequence_length = u16::from_le_bytes([head[offset], head[offset + 1]]);
            display_mode_tail_is_valid(sequence_length, tail)
        }
        DisplayLut::ID if head.len() == DisplayLut::HEAD_LEN => {
            let offset = DisplayLut::CRC16_OFFSET;
            let stored_crc = u16::from_le_bytes([head[offset], head[offset + 1]]);
            crc16(tail) == stored_crc
        }
        DisplayCalibration::ID if head.len() == DisplayCalibration::HEAD_LEN => {
            calibration_tail_is_valid(
                head[DisplayCalibration::CAL_FLAGS_OFFSET],
                head[DisplayCalibration::ENTRY_COUNT_OFFSET],
                tail.len(),
            )
        }
        DisplayPanel::ID if head.len() == DisplayPanel::HEAD_LEN => {
            let sleep_sequence_length = head[DisplayPanel::SLEEP_SEQ_LEN_OFFSET];
            tail.len() == usize::from(sleep_sequence_length)
        }
        ActionTable::ID if head.is_empty() => action_entries_are_valid(tail),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidBody)
    }
}

fn display_mode_tail_is_valid(sequence_length: u16, tail: &[u8]) -> bool {
    const STORED_LENGTH_MASK: u16 = 0x7fff;
    const EXTENSION_VERSION: u8 = 1;
    const RESERVED_MODE_FLAGS: u8 = 0xf8;

    let sequence_len = usize::from(sequence_length & STORED_LENGTH_MASK);
    let Some(extension) = tail.get(sequence_len..) else {
        return false;
    };
    // Only version 1 defines a flags byte that this parser understands.
    match extension {
        [EXTENSION_VERSION, flags, ..] => flags & RESERVED_MODE_FLAGS == 0,
        _ => true,
    }
}

fn calibration_tail_is_valid(flags: u8, entry_count: u8, tail_len: usize) -> bool {
    const ENTRY_LEN: usize = 8;
    const MAX_ENTRIES: u8 = 32;
    const ABSOLUTE_WHITE_FLAG: u8 = 0x08;
    const ABSOLUTE_WHITE_LEN: usize = 6;

    let extra_len = if flags & ABSOLUTE_WHITE_FLAG != 0 {
        ABSOLUTE_WHITE_LEN
    } else {
        0
    };
    (1..=MAX_ENTRIES).contains(&entry_count)
        && tail_len == usize::from(entry_count) * ENTRY_LEN + extra_len
}

fn action_entries_are_valid(mut remaining: &[u8]) -> bool {
    const ENTRY_HEADER_LEN: usize = 6;
    const STEP_LEN: usize = 4;
    const MAX_STEPS: usize = 8;
    const RESERVED_ENTRY_FLAGS: u8 = 0xfe;

    // Firmware ignores a trailing fragment shorter than an entry header.
    while let [length, _, _, _, flags, steps, ..] = remaining {
        let length = usize::from(*length);
        let steps = usize::from(*steps);
        if steps > MAX_STEPS
            || length != ENTRY_HEADER_LEN + STEP_LEN * steps
            || length > remaining.len()
            || flags & RESERVED_ENTRY_FLAGS != 0
        {
            return false;
        }
        remaining = &remaining[length..];
    }
    true
}

/// A packet body borrowed from an already validated outer configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub number: u8,
    pub id: u8,
    pub body: &'a [u8],
}

/// Steps through a configuration's legacy and length-prefixed packets.
pub struct PacketReader<'a> {
    remaining: &'a [u8],
}

impl<'a> PacketReader<'a> {
    pub fn new(packets: &'a [u8]) -> Self {
        Self { remaining: packets }
    }

    pub fn remaining(&self) -> &'a [u8] {
        self.remaining
    }

    pub fn next_packet(&mut self) -> Result<Option<Packet<'a>>, ConfigError> {
        if self.remaining.is_empty() {
            return Ok(None);
        }
        // Read into a local cursor so an error leaves the packet reader in place.
        let mut reader = WireReader::new(self.remaining);
        let number = reader.u8().map_err(|_| ConfigError::Truncated)?;
        let id = reader.u8().map_err(|_| ConfigError::Truncated)?;
        let body_len = if id >= LENGTH_PREFIXED_PACKET_ID {
            usize::from(reader.u16_le().map_err(|_| ConfigError::Truncated)?)
        } else {
            legacy_body_len(id).ok_or(ConfigError::UnknownPacket)?
        };
        let body = reader.take(body_len).map_err(|_| ConfigError::Truncated)?;
        self.remaining = reader.remaining();
        Ok(Some(Packet { number, id, body }))
    }
}

fn crc16(input: &[u8]) -> u16 {
    let mut crc = 0xffffu16;
    for byte in input {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}
