//! Outer configuration framing and CRC-16/CCITT-FALSE.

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
        0xae if head.len() == 37 => {
            let len = u16::from_le_bytes([head[35], head[36]]) as usize & 0x7fff;
            tail.len() >= len
                && (tail.len() < len + 2 || tail[len] != 1 || tail[len + 1] & 0xf8 == 0)
        }
        0xaf if head.len() == 4 => {
            let expected = u16::from_le_bytes([head[2], head[3]]);
            crc16(tail) == expected
        }
        0xb0 if head.len() == 4 => {
            (1..=32).contains(&head[3])
                && tail.len() == usize::from(head[3]) * 8 + if head[2] & 0x08 != 0 { 6 } else { 0 }
        }
        0xb1 if head.len() == 13 => tail.len() == usize::from(head[12]),
        0xb2 if head.is_empty() => {
            let mut remaining = tail;
            let mut valid = true;
            while !remaining.is_empty() {
                if remaining.len() < 6 {
                    break;
                }
                let len = usize::from(remaining[0]);
                let count = usize::from(remaining[5]);
                if count > 8
                    || len != 6 + 4 * count
                    || len > remaining.len()
                    || remaining[4] & 0xfe != 0
                {
                    valid = false;
                    break;
                }
                remaining = &remaining[len..];
            }
            valid
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidBody)
    }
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
        if self.remaining.len() < 2 {
            return Err(ConfigError::Truncated);
        }
        let number = self.remaining[0];
        let id = self.remaining[1];
        let (header_len, body_len) = if id >= 0x80 {
            if self.remaining.len() < 4 {
                return Err(ConfigError::Truncated);
            }
            (
                4,
                u16::from_le_bytes([self.remaining[2], self.remaining[3]]) as usize,
            )
        } else {
            let length = crate::generated::tlv_schema::legacy_body_len(id)
                .ok_or(ConfigError::UnknownPacket)?;
            (2, length)
        };
        let end = header_len + body_len;
        if end > self.remaining.len() {
            return Err(ConfigError::Truncated);
        }
        let body = &self.remaining[header_len..end];
        self.remaining = &self.remaining[end..];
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
