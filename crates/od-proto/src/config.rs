//! Outer configuration framing and CRC-16/CCITT-FALSE.

use crate::generated::tlv_schema::{
    self as tlv, legacy_body_len, ActionTable, DisplayCalibration, DisplayLut, DisplayMode,
    DisplayPanel,
};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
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
    TooLarge,
    AwaitingResponse,
    Failed,
    InvalidPacketOrder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteProgress<'a> {
    ChunkAccepted,
    Complete,
    Rejected { opcode: u16, details: &'a [u8] },
    AuthenticationRequired,
    IntegrityFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteReplyError {
    Unexpected,
    Decode(DecodeError),
}

/// Decode CONFIG_CLEAR's ACK/NACK separately from config-write replies.
pub fn decode_config_clear_reply(frame: &[u8]) -> Result<WriteProgress<'_>, WriteReplyError> {
    let response = ResponseDecoder::decode(
        wire::CommandOpcode(wire::CMD_CONFIG_CLEAR as u16),
        SessionPhase::Reply,
        frame,
    )
    .map_err(WriteReplyError::Decode)?;
    match response {
        Response::Ack { data: [], .. } | Response::Ack { data: [0, 0], .. } => {
            Ok(WriteProgress::Complete)
        }
        Response::Nack { opcode, data } => Ok(WriteProgress::Rejected {
            opcode: opcode.0,
            details: data,
        }),
        Response::AuthRequired { .. } => Ok(WriteProgress::AuthenticationRequired),
        Response::IntegrityFailure { .. } => Ok(WriteProgress::IntegrityFailure),
        _ => Err(WriteReplyError::Unexpected),
    }
}

const CONFIG_FORMAT_VERSION: u8 = 1;
const CONFIG_HEADER_LEN: usize = 3;
const CONFIG_CRC_LEN: usize = 2;

/// Build a complete outer config from already encoded TLV packets.
pub fn encode_config(packets: &[u8], output: &mut [u8]) -> Result<usize, ConfigError> {
    let total_len = CONFIG_HEADER_LEN + packets.len() + CONFIG_CRC_LEN;
    if total_len > ConfigWriter::MAX_SIZE {
        return Err(ConfigError::TooLarge);
    }
    validate_config_packets_inner(packets, true)?;
    let frame = output
        .get_mut(..total_len)
        .ok_or(ConfigError::BufferTooShort)?;
    frame[..2].copy_from_slice(&(total_len as u16).to_le_bytes());
    frame[2] = CONFIG_FORMAT_VERSION;
    frame[CONFIG_HEADER_LEN..CONFIG_HEADER_LEN + packets.len()].copy_from_slice(packets);
    let crc_offset = total_len - CONFIG_CRC_LEN;
    let crc = config_crc(&frame[..crc_offset])?;
    frame[crc_offset..].copy_from_slice(&crc.to_le_bytes());
    Ok(total_len)
}

/// Parse packet boundaries and validate bodies for every known generated TLV.
/// Unknown extended and burned packet IDs remain opaque, matching CONFIG_READ.
pub fn validate_config_packets(bytes: &[u8]) -> Result<(), ConfigError> {
    validate_config_packets_inner(bytes, false)
}

fn validate_config_packets_inner(
    bytes: &[u8],
    enforce_extended_last: bool,
) -> Result<(), ConfigError> {
    let mut reader = PacketReader::new(bytes);
    let mut extended_packet_seen = false;
    while let Some(packet) = reader.next_packet()? {
        let is_extended = packet.id >= LENGTH_PREFIXED_PACKET_ID;
        if enforce_extended_last && extended_packet_seen && !is_extended {
            return Err(ConfigError::InvalidPacketOrder);
        }
        extended_packet_seen |= is_extended;
        macro_rules! decode_known {
            ($($kind:ident),* $(,)?) => {
                match packet.id {
                    $(tlv::$kind::ID => { tlv::$kind::decode(packet.body)?; })*
                    _ => {}
                }
            };
        }
        decode_known!(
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
            ActionTable,
        );
    }
    Ok(())
}

/// One host-to-device frame in a Flex configuration write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigWriteFrame<'a> {
    pub opcode: u16,
    /// Complete frame including the two-byte big-endian command header.
    pub bytes: &'a [u8],
}

/// Produces complete CONFIG_WRITE (0x0041) and CONFIG_CHUNK (0x0042) frames.
/// `config` is a complete, CRC-validated outer configuration frame.
pub struct ConfigWriter<'a> {
    config: &'a [u8],
    offset: usize,
    started: bool,
    outstanding_opcode: Option<u16>,
    failed: bool,
}

#[derive(Clone, Copy)]
struct WriteFrameShape {
    opcode: u16,
    prefix_len: usize,
    data_len: usize,
}

impl<'a> ConfigWriter<'a> {
    pub const CHUNK_SIZE: usize = wire::CONFIG_CHUNK_SIZE as usize;
    pub const MAX_SIZE: usize = wire::MAX_CONFIG_CHUNKS as usize * wire::CONFIG_CHUNK_SIZE as usize;
    const LENGTH_PREFIX_LEN: usize = 2;

    pub fn new(config: &'a [u8]) -> Result<Self, ConfigError> {
        if config.len() > Self::MAX_SIZE {
            return Err(ConfigError::TooLarge);
        }
        let packets = decode_config(config)?;
        validate_config_packets_inner(packets, true)?;
        Ok(Self {
            config,
            offset: 0,
            started: false,
            outstanding_opcode: None,
            failed: false,
        })
    }

    /// Writes the next command header and payload into `output`.
    /// Returns `Ok(None)` once all config bytes have been emitted.
    pub fn next_frame<'b>(
        &mut self,
        output: &'b mut [u8],
    ) -> Result<Option<ConfigWriteFrame<'b>>, ConfigError> {
        if self.failed {
            return Err(ConfigError::Failed);
        }
        if self.outstanding_opcode.is_some() {
            return Err(ConfigError::AwaitingResponse);
        }
        if self.offset == self.config.len() {
            return Ok(None);
        }
        let shape = self.next_shape();
        let command_header_len = wire::BLE_CMD_HEADER_SIZE as usize;
        let payload_len = shape.prefix_len + shape.data_len;
        let frame_len = command_header_len + payload_len;
        let frame = output
            .get_mut(..frame_len)
            .ok_or(ConfigError::BufferTooShort)?;
        frame[..command_header_len].copy_from_slice(&shape.opcode.to_be_bytes());
        let payload = &mut frame[command_header_len..];
        if shape.prefix_len != 0 {
            payload[..Self::LENGTH_PREFIX_LEN]
                .copy_from_slice(&(self.config.len() as u16).to_le_bytes());
        }
        let data_end = self.offset + shape.data_len;
        payload[shape.prefix_len..].copy_from_slice(&self.config[self.offset..data_end]);
        self.offset = data_end;
        self.started = true;
        self.outstanding_opcode = Some(shape.opcode);
        Ok(Some(ConfigWriteFrame {
            opcode: shape.opcode,
            bytes: frame,
        }))
    }

    /// Consume the reply for the outstanding frame before emitting another.
    /// Rejection is terminal; construct a fresh writer to retry from the start.
    pub fn accept_response<'b>(
        &mut self,
        frame: &'b [u8],
    ) -> Result<WriteProgress<'b>, WriteReplyError> {
        if self.failed {
            return Err(WriteReplyError::Unexpected);
        }
        let opcode = self.outstanding_opcode.ok_or(WriteReplyError::Unexpected)?;
        let response =
            ResponseDecoder::decode(wire::CommandOpcode(opcode), SessionPhase::Reply, frame)
                .map_err(WriteReplyError::Decode)?;
        let progress = match response {
            Response::Ack { data: [], .. } | Response::Ack { data: [0, 0], .. }
                if self.offset == self.config.len() =>
            {
                WriteProgress::Complete
            }
            Response::Ack { data: [], .. } | Response::Ack { data: [0, 0], .. } => {
                WriteProgress::ChunkAccepted
            }
            Response::Nack { opcode, data } => WriteProgress::Rejected {
                opcode: opcode.0,
                details: data,
            },
            Response::AuthRequired { .. } => WriteProgress::AuthenticationRequired,
            Response::IntegrityFailure { .. } => WriteProgress::IntegrityFailure,
            _ => return Err(WriteReplyError::Unexpected),
        };
        self.outstanding_opcode = None;
        if matches!(
            progress,
            WriteProgress::Rejected { .. }
                | WriteProgress::AuthenticationRequired
                | WriteProgress::IntegrityFailure
        ) {
            self.failed = true;
        }
        Ok(progress)
    }

    fn next_shape(&self) -> WriteFrameShape {
        let needs_chunk_header = self.config.len() > Self::CHUNK_SIZE;
        if !self.started {
            return WriteFrameShape {
                opcode: wire::CMD_CONFIG_WRITE as u16,
                prefix_len: if needs_chunk_header {
                    Self::LENGTH_PREFIX_LEN
                } else {
                    0
                },
                data_len: if needs_chunk_header {
                    Self::CHUNK_SIZE
                } else {
                    self.config.len()
                },
            };
        }
        WriteFrameShape {
            opcode: wire::CMD_CONFIG_CHUNK as u16,
            prefix_len: 0,
            data_len: (self.config.len() - self.offset).min(Self::CHUNK_SIZE),
        }
    }
}

/// Encodes CONFIG_CLEAR. Its ACK/NACK is decoded with `ResponseDecoder` using opcode 0x0045.
pub const CONFIG_CLEAR_COMMAND: [u8; wire::BLE_CMD_HEADER_SIZE as usize] =
    [0, wire::CMD_CONFIG_CLEAR as u8];

/// Calculates the CRC of a configuration with its length bytes set to zero.
pub fn config_crc(bytes_without_crc: &[u8]) -> Result<u16, ConfigError> {
    if bytes_without_crc.len() < 3 {
        return Err(ConfigError::Truncated);
    }
    let mut crc = CRC16_INITIAL;
    for (index, byte) in bytes_without_crc.iter().enumerate() {
        let value = if index < 2 { 0 } else { *byte };
        crc = crc16_update(crc, value);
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

const CRC16_INITIAL: u16 = 0xffff;
const CRC16_POLYNOMIAL: u16 = 0x1021;

fn crc16(input: &[u8]) -> u16 {
    input.iter().copied().fold(CRC16_INITIAL, crc16_update)
}

fn crc16_update(mut crc: u16, byte: u8) -> u16 {
    crc ^= u16::from(byte) << 8;
    for _ in 0..8 {
        crc = if crc & 0x8000 != 0 {
            (crc << 1) ^ CRC16_POLYNOMIAL
        } else {
            crc << 1
        };
    }
    crc
}
