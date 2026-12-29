//! Outer configuration framing and CRC-16/CCITT-FALSE.

use crate::generated::tlv_schema::{
    self as tlv, legacy_body_len, ActionTable, DisplayCalibration, DisplayLut, DisplayMode,
    DisplayPanel,
};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireReader;
use core::marker::PhantomData;

const CALIBRATION_ENTRY_LEN: usize = 8;
const CALIBRATION_ABSOLUTE_WHITE_LEN: usize = 6;
const CALIBRATION_ABSOLUTE_WHITE_FLAG: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalibrationRecordEntry {
    pub codes: u16,
    pub lab_x100: [i16; 3],
}

impl DisplayCalibration<'_> {
    /// Read one checked entry using the shared 0xB0 wire stride.
    pub fn entry(&self, index: u8) -> Option<CalibrationRecordEntry> {
        if index >= self.entry_count() {
            return None;
        }
        let offset = usize::from(index).checked_mul(CALIBRATION_ENTRY_LEN)?;
        let entry = self.tail().get(offset..offset + CALIBRATION_ENTRY_LEN)?;
        Some(CalibrationRecordEntry {
            codes: u16::from_le_bytes([entry[0], entry[1]]),
            lab_x100: [
                i16::from_le_bytes([entry[2], entry[3]]),
                i16::from_le_bytes([entry[4], entry[5]]),
                i16::from_le_bytes([entry[6], entry[7]]),
            ],
        })
    }

    /// Read the optional six-byte ABS WHITE Lab tail.
    pub fn absolute_white_lab_x100(&self) -> Option<[i16; 3]> {
        if self.cal_flags() & CALIBRATION_ABSOLUTE_WHITE_FLAG == 0 {
            return None;
        }
        let offset = usize::from(self.entry_count()).checked_mul(CALIBRATION_ENTRY_LEN)?;
        let white = self
            .tail()
            .get(offset..offset + CALIBRATION_ABSOLUTE_WHITE_LEN)?;
        Some([
            i16::from_le_bytes([white[0], white[1]]),
            i16::from_le_bytes([white[2], white[3]]),
            i16::from_le_bytes([white[4], white[5]]),
        ])
    }
}

impl DisplayPanel<'_> {
    /// Returns the sleep sequence, excluding any bytes appended after it.
    ///
    /// `decode` validates that the tail contains at least `sleep_seq_len()`
    /// bytes, while preserving firmware-specific/versioned extension bytes.
    pub fn sleep_sequence(&self) -> &[u8] {
        &self.tail()[..usize::from(self.sleep_seq_len())]
    }

    /// Returns bytes appended after the declared sleep sequence.
    ///
    /// The pinned firmware uses a versioned extension here. Unknown extension
    /// contents remain available to callers and are retained by re-encoding.
    pub fn extension(&self) -> &[u8] {
        &self.tail()[usize::from(self.sleep_seq_len())..]
    }
}

/// First packet ID whose header carries a little-endian `u16` body length.
pub const LENGTH_PREFIXED_PACKET_ID: u8 = 0x80;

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
    TooManyPackets,
    MissingRequiredPacket,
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

pub const CONFIG_FORMAT_VERSION: u8 = 1;
pub const CONFIG_HEADER_LEN: usize = 3;
pub const CONFIG_CRC_LEN: usize = 2;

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

/// Validates and finalizes a FlexTLV envelope in place when the caller has
/// already written `payload_len` packet bytes into
/// `output[CONFIG_HEADER_LEN..CONFIG_HEADER_LEN + payload_len]`, avoiding any
/// intermediate stack staging buffer.
pub fn encode_config_in_place(payload_len: usize, output: &mut [u8]) -> Result<usize, ConfigError> {
    let total_len = CONFIG_HEADER_LEN
        .checked_add(payload_len)
        .and_then(|n| n.checked_add(CONFIG_CRC_LEN))
        .ok_or(ConfigError::TooLarge)?;
    if total_len > ConfigWriter::MAX_SIZE {
        return Err(ConfigError::TooLarge);
    }
    let frame = output
        .get_mut(..total_len)
        .ok_or(ConfigError::BufferTooShort)?;
    validate_config_packets_inner(
        &frame[CONFIG_HEADER_LEN..CONFIG_HEADER_LEN + payload_len],
        true,
    )?;
    frame[..2].copy_from_slice(&(total_len as u16).to_le_bytes());
    frame[2] = CONFIG_FORMAT_VERSION;
    let crc_offset = total_len - CONFIG_CRC_LEN;
    let crc = config_crc(&frame[..crc_offset])?;
    frame[crc_offset..].copy_from_slice(&crc.to_le_bytes());
    Ok(total_len)
}

/// Bounded per-ID instance counter driven by generated [`tlv::PACKET_MULTIPLICITY`].
/// Unknown extended and burned packet IDs are left opaque and untracked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PacketMultiplicityTracker {
    counts: [u8; tlv::KNOWN_PACKET_COUNT],
}

impl PacketMultiplicityTracker {
    pub(crate) const fn new() -> Self {
        Self {
            counts: [0; tlv::KNOWN_PACKET_COUNT],
        }
    }

    /// Preflight check that recording `id` will neither overflow nor exceed its generated limit.
    pub(crate) fn can_record(&self, id: u8) -> Result<(), ConfigError> {
        let Some(index) = tlv::packet_multiplicity_index(id) else {
            return Ok(());
        };
        let limit = tlv::PACKET_MULTIPLICITY[index].max_instances;
        let next = self.counts[index]
            .checked_add(1)
            .ok_or(ConfigError::TooManyPackets)?;
        if next > limit {
            return Err(ConfigError::TooManyPackets);
        }
        Ok(())
    }

    /// Record one occurrence of `id`, enforcing its generated maximum instance limit.
    pub(crate) fn record(&mut self, id: u8) -> Result<(), ConfigError> {
        let Some(index) = tlv::packet_multiplicity_index(id) else {
            return Ok(());
        };
        let limit = tlv::PACKET_MULTIPLICITY[index].max_instances;
        let next = self.counts[index]
            .checked_add(1)
            .ok_or(ConfigError::TooManyPackets)?;
        if next > limit {
            return Err(ConfigError::TooManyPackets);
        }
        self.counts[index] = next;
        Ok(())
    }

    /// Verify every `@required` packet type appeared at least once.
    pub(crate) fn check_required(&self) -> Result<(), ConfigError> {
        let mut i = 0;
        while i < tlv::KNOWN_PACKET_COUNT {
            if tlv::PACKET_MULTIPLICITY[i].required && self.counts[i] == 0 {
                return Err(ConfigError::MissingRequiredPacket);
            }
            i += 1;
        }
        Ok(())
    }

    #[cfg(kani)]
    pub(crate) fn count_of(&self, id: u8) -> u8 {
        match tlv::packet_multiplicity_index(id) {
            Some(index) => self.counts[index],
            None => 0,
        }
    }

    #[cfg(kani)]
    pub(crate) fn set_count_for_proof(&mut self, index: usize, count: u8) {
        self.counts[index] = count;
    }
}

/// Parse packet boundaries, enforce generated per-ID multiplicity limits, and validate
/// bodies for every known generated TLV. Unknown extended and burned packet IDs remain
/// opaque, matching CONFIG_READ. Required-record policy is checked separately via
/// [`validate_required_packets`] so partial/legacy callers stay unblocked.
pub fn validate_config_packets(bytes: &[u8]) -> Result<(), ConfigError> {
    validate_config_packets_inner(bytes, false).map(|_| ())
}

/// Perform full [`validate_config_packets`] checks and additionally require every
/// `@required` packet type (`SystemConfig`, `ManufacturerData`, `PowerOption`) to be present.
pub fn validate_required_packets(bytes: &[u8]) -> Result<(), ConfigError> {
    let tracker = validate_config_packets_inner(bytes, false)?;
    tracker.check_required()
}

fn validate_config_packets_inner(
    bytes: &[u8],
    enforce_extended_last: bool,
) -> Result<PacketMultiplicityTracker, ConfigError> {
    let mut reader = PacketReader::new(bytes);
    let mut extended_packet_seen = false;
    let mut tracker = PacketMultiplicityTracker::new();
    while let Some(packet) = reader.next_packet()? {
        let is_extended = packet.id >= LENGTH_PREFIXED_PACKET_ID;
        if enforce_extended_last && extended_packet_seen && !is_extended {
            return Err(ConfigError::InvalidPacketOrder);
        }
        extended_packet_seen |= is_extended;
        tracker.record(packet.id)?;
        tlv::validate_known_packet_body(packet.id, packet.body)?;
    }
    Ok(tracker)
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

/// Borrow-free snapshot of a [`ConfigWriter`], so a host driver can own the config bytes and the
/// writer position side by side (the same pause/resume shape as `ConfigReaderState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigWriterState {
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
        Ok(Self::initialize(config))
    }

    /// Initialize the state machine after an outer CRC and packet validation.
    /// Keep validation at `new`; this helper exists to isolate bounded state
    /// transition proofs from the linear CRC scan over the whole config.
    #[cfg(kani)]
    pub(crate) fn initialize(config: &'a [u8]) -> Self {
        Self::initialize_inner(config)
    }

    #[cfg(not(kani))]
    fn initialize(config: &'a [u8]) -> Self {
        Self::initialize_inner(config)
    }

    fn initialize_inner(config: &'a [u8]) -> Self {
        Self {
            config,
            offset: 0,
            started: false,
            outstanding_opcode: None,
            failed: false,
        }
    }

    /// Proof-only entry to the post-validation state machine. The caller must
    /// supply a CRC-valid config with valid, ordered TLV packets.
    #[cfg(kani)]
    pub(crate) fn from_validated_for_proof(config: &'a [u8]) -> Self {
        Self::initialize(config)
    }

    /// Snapshot the writer position so `config` can be released and re-borrowed later.
    pub fn pause(&self) -> ConfigWriterState {
        ConfigWriterState {
            offset: self.offset,
            started: self.started,
            outstanding_opcode: self.outstanding_opcode,
            failed: self.failed,
        }
    }

    /// Continue a paused writer over the same, already validated `config` bytes.
    /// Returns `InvalidLength` if the state does not fit `config`.
    pub fn resume(config: &'a [u8], state: ConfigWriterState) -> Result<Self, ConfigError> {
        if state.offset > config.len() {
            return Err(ConfigError::InvalidLength);
        }
        Ok(Self {
            config,
            offset: state.offset,
            started: state.started,
            outstanding_opcode: state.outstanding_opcode,
            failed: state.failed,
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

/// Outer Flex CRC from `(version, packets)`. The two leading length bytes are
/// hashed as zero and the trailing CRC field is excluded.
pub const fn config_crc_parts(version: u8, packets: &[u8]) -> u16 {
    crc16_extend(outer_crc_prefix(version), packets)
}

/// CRC state after the zeroed length bytes and the format `version`.
const fn outer_crc_prefix(version: u8) -> u16 {
    crc16_update(
        crc16_update(crc16_update(CRC16_INITIAL, 0x00), 0x00),
        version,
    )
}

/// Calculates the outer CRC of `bytes_without_crc` with `bytes[0..2]` treated as zero.
pub fn config_crc(bytes_without_crc: &[u8]) -> Result<u16, ConfigError> {
    let Some((&[_length_low, _length_high, version], packets)) =
        bytes_without_crc.split_first_chunk::<CONFIG_HEADER_LEN>()
    else {
        return Err(ConfigError::Truncated);
    };
    Ok(config_crc_parts(version, packets))
}

/// Validates an outer configuration and returns the bounded packet bytes.
pub fn decode_config(input: &[u8]) -> Result<&[u8], ConfigError> {
    if input.len() < CONFIG_HEADER_LEN + CONFIG_CRC_LEN {
        return Err(ConfigError::Truncated);
    }
    let length = u16::from_le_bytes([input[0], input[1]]) as usize;
    if length != 0 && length != input.len() {
        return Err(ConfigError::InvalidLength);
    }
    if input[2] != CONFIG_FORMAT_VERSION {
        return Err(ConfigError::UnsupportedVersion);
    }
    let crc_offset = input.len() - CONFIG_CRC_LEN;
    let expected = u16::from_le_bytes([input[crc_offset], input[crc_offset + 1]]);
    if config_crc(&input[..crc_offset])? != expected {
        return Err(ConfigError::InvalidCrc);
    }
    Ok(&input[CONFIG_HEADER_LEN..crc_offset])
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
            crc16_ccitt_false(tail) == stored_crc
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
            tail.len() >= usize::from(sleep_sequence_length)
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

const DISPLAY_MODE_SEQ_LENGTH_MASK: u16 = 0x7fff;
const DISPLAY_MODE_SEQ_COMPRESSED: u16 = 1 << 15;

/// Returns the optional extension bytes after a DisplayMode's stored sequence.
/// Shared by packet validation and consumers of the versioned extension.
pub fn display_mode_extension(sequence_length: u16, tail: &[u8]) -> Option<&[u8]> {
    tail.get(usize::from(sequence_length & DISPLAY_MODE_SEQ_LENGTH_MASK)..)
}

/// Returns stored uncompressed sequence bytes, or `None` for compressed or truncated sequences.
pub(crate) fn display_mode_sequence(sequence_length: u16, tail: &[u8]) -> Option<&[u8]> {
    if sequence_length & DISPLAY_MODE_SEQ_COMPRESSED != 0 {
        return None;
    }
    display_mode_stored_sequence(sequence_length, tail)
}

/// Returns the stored sequence bytes, whether raw or compressed.
pub(crate) fn display_mode_stored_sequence(sequence_length: u16, tail: &[u8]) -> Option<&[u8]> {
    tail.get(..usize::from(sequence_length & DISPLAY_MODE_SEQ_LENGTH_MASK))
}

pub const fn display_mode_sequence_is_compressed(sequence_length: u16) -> bool {
    sequence_length & DISPLAY_MODE_SEQ_COMPRESSED != 0
}

fn display_mode_tail_is_valid(sequence_length: u16, tail: &[u8]) -> bool {
    display_mode_extension(sequence_length, tail).is_some()
}

fn calibration_tail_is_valid(flags: u8, entry_count: u8, tail_len: usize) -> bool {
    const MAX_ENTRIES: u8 = 32;

    let extra_len = if flags & CALIBRATION_ABSOLUTE_WHITE_FLAG != 0 {
        CALIBRATION_ABSOLUTE_WHITE_LEN
    } else {
        0
    };
    (1..=MAX_ENTRIES).contains(&entry_count)
        && tail_len >= usize::from(entry_count) * CALIBRATION_ENTRY_LEN + extra_len
}

fn action_entries_are_valid(mut remaining: &[u8]) -> bool {
    const ENTRY_HEADER_LEN: usize = 6;
    const STEP_LEN: usize = 4;
    const MAX_STEPS: usize = 8;

    // Firmware ignores a trailing fragment shorter than an entry header.
    while let [length, _, _, _, _flags, steps, ..] = remaining {
        let length = usize::from(*length);
        let steps = usize::from(*steps);
        if steps > MAX_STEPS
            || length < ENTRY_HEADER_LEN + STEP_LEN * steps
            || length > remaining.len()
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

pub const CRC16_INITIAL: u16 = 0xffff;
pub const CRC16_POLYNOMIAL: u16 = 0x1021;

/// Advances CRC-16/CCITT-FALSE (polynomial `0x1021`) by one byte.
///
/// This is the algebraic form of eight shift-and-XOR steps, so it has no loop
/// for a model checker to unroll. Independent CRC vectors are checked in
/// the config codec tests.
#[inline(always)]
pub const fn crc16_update(crc: u16, byte: u8) -> u16 {
    let mut x = (crc >> 8) ^ (byte as u16);
    x ^= x >> 4;
    (crc << 8) ^ (x << 12) ^ (x << 5) ^ x
}

/// CRC-16/CCITT-FALSE over a whole slice, as stored in the inner `DisplayLut`
/// (0xAF) record. The outer Flex envelope uses `config_crc_parts` instead.
pub const fn crc16_ccitt_false(input: &[u8]) -> u16 {
    crc16_extend(CRC16_INITIAL, input)
}

/// Feeds `input` through `crc16_update`; the one byte loop behind every CRC here.
pub const fn crc16_extend(mut crc: u16, input: &[u8]) -> u16 {
    let mut index = 0;
    while index < input.len() {
        crc = crc16_update(crc, input[index]);
        index += 1;
    }
    crc
}

/// Borrows a fixed-width field from `buf`; the bound is checked at compile time.
#[inline(always)]
pub const fn sub_array<const N: usize, const OFFSET: usize, const WIDTH: usize>(
    buf: &[u8; N],
) -> &[u8; WIDTH] {
    const { assert!(OFFSET + WIDTH <= N) };
    let (_, tail) = buf.split_at(OFFSET);
    match tail.first_chunk::<WIDTH>() {
        Some(field) => field,
        None => unreachable!(),
    }
}

/// Reads one TLV record body without copying it.
pub trait TlvDecode<'a, Tag: Copy + Eq = u8>: Sized {
    const ID: Tag;
    fn decode_tlv(body: &'a [u8]) -> Result<Self, ConfigError>;
}

/// Writes one TLV record body.
pub trait TlvEncode<Tag: Copy + Eq = u8> {
    const ID: Tag;
    /// Exact body size that `encode_tlv` writes. This value must be stable between calls.
    fn encoded_len(&self) -> usize;
    /// Writes the body and returns its encoded length. An error may leave `output` modified.
    fn encode_tlv(&self, output: &mut [u8]) -> Result<usize, ConfigError>;
}

/// Packet header layout of one TLV dialect.
pub trait TlvFraming {
    type Tag: Copy + Eq;

    /// Reads the next packet and advances `cursor`; an error leaves it unchanged.
    fn take_next<'a>(cursor: &mut &'a [u8]) -> Result<Option<Packet<'a>>, ConfigError>
    where
        Self: Sized;

    /// Writes header and body into `output` and returns the bytes written.
    fn write_record<R: TlvEncode<Self::Tag>>(
        output: &mut [u8],
        seq: u8,
        record: &R,
    ) -> Result<usize, ConfigError>;
}

/// Flex packets: `[seq, id, body]` below `0x80` with a fixed per-ID body length,
/// `[seq, id, len_lo, len_hi, body]` from `0x80`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlexFraming;

/// Header bytes before the body of a legacy packet: sequence and ID.
const LEGACY_HEADER_LEN: usize = 2;
/// Header bytes before the body of a length-prefixed packet: sequence, ID and `u16` length.
const LENGTH_PREFIXED_HEADER_LEN: usize = 4;

const fn header_len(id: u8) -> usize {
    if id >= LENGTH_PREFIXED_PACKET_ID {
        LENGTH_PREFIXED_HEADER_LEN
    } else {
        LEGACY_HEADER_LEN
    }
}

impl TlvFraming for FlexFraming {
    type Tag = u8;

    fn take_next<'a>(cursor: &mut &'a [u8]) -> Result<Option<Packet<'a>>, ConfigError> {
        let mut reader = PacketReader::new(cursor);
        let packet = reader.next_packet()?;
        *cursor = reader.remaining();
        Ok(packet)
    }

    fn write_record<R: TlvEncode<u8>>(
        output: &mut [u8],
        seq: u8,
        record: &R,
    ) -> Result<usize, ConfigError> {
        let id = R::ID;
        let body_len = record.encoded_len();
        let header_len = header_len(id);
        if id >= LENGTH_PREFIXED_PACKET_ID {
            let wire_len = u16::try_from(body_len).map_err(|_| ConfigError::TooLarge)?;
            let slot = output
                .get_mut(..header_len + body_len)
                .ok_or(ConfigError::BufferTooShort)?;
            let (header, body) = slot.split_at_mut(header_len);
            let [length_low, length_high] = wire_len.to_le_bytes();
            header.copy_from_slice(&[seq, id, length_low, length_high]);
            if record.encode_tlv(body)? != body_len {
                return Err(ConfigError::InvalidBody);
            }
        } else {
            let expected = legacy_body_len(id).ok_or(ConfigError::UnknownPacket)?;
            if body_len != expected {
                return Err(ConfigError::InvalidBody);
            }
            let slot = output
                .get_mut(..header_len + expected)
                .ok_or(ConfigError::BufferTooShort)?;
            let (header, body) = slot.split_at_mut(header_len);
            header.copy_from_slice(&[seq, id]);
            if record.encode_tlv(body)? != expected {
                return Err(ConfigError::InvalidBody);
            }
        }
        Ok(header_len + body_len)
    }
}

/// Zero-allocation lookup over the packet region of a validated envelope.
#[derive(Clone, Copy, Debug)]
pub struct TlvView<'a, F = FlexFraming> {
    packets: &'a [u8],
    framing: PhantomData<F>,
}

impl<'a, F: TlvFraming<Tag = u8>> TlvView<'a, F> {
    pub const fn new(packets: &'a [u8]) -> Self {
        Self {
            packets,
            framing: PhantomData,
        }
    }

    pub const fn packets(&self) -> &'a [u8] {
        self.packets
    }

    /// Decodes the first packet with `R::ID`; unrelated packets are skipped.
    pub fn get<R: TlvDecode<'a, u8>>(&self) -> Result<Option<R>, ConfigError> {
        match self.iter_of::<R>().next() {
            Some(Ok((_, record))) => Ok(Some(record)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    /// Yields `(sequence number, record)` for every packet with `R::ID`.
    pub fn iter_of<R: TlvDecode<'a, u8>>(&self) -> TypedTlvIter<'a, F, R> {
        TypedTlvIter {
            cursor: self.packets,
            failed: false,
            marker: PhantomData,
        }
    }
}

/// Iterator returned by `TlvView::iter_of`; it stops after yielding an error.
#[derive(Clone, Debug)]
pub struct TypedTlvIter<'a, F, R> {
    cursor: &'a [u8],
    failed: bool,
    marker: PhantomData<(F, R)>,
}

impl<'a, F: TlvFraming<Tag = u8>, R: TlvDecode<'a, u8>> Iterator for TypedTlvIter<'a, F, R> {
    type Item = Result<(u8, R), ConfigError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            match F::take_next(&mut self.cursor) {
                Ok(None) => return None,
                Ok(Some(packet)) if packet.id == R::ID => {
                    let decoded = R::decode_tlv(packet.body).map(|record| (packet.number, record));
                    self.failed = decoded.is_err();
                    return Some(decoded);
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    self.failed = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

/// A Flex outer envelope whose length, version and CRC have been checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlexEnvelope<'a> {
    raw: &'a [u8],
    packets: &'a [u8],
}

impl<'a> FlexEnvelope<'a> {
    /// Checks the outer length, version and CRC. Packet bodies are not decoded.
    pub fn parse(raw: &'a [u8]) -> Result<Self, ConfigError> {
        let packets = decode_config(raw)?;
        Ok(Self { raw, packets })
    }

    /// `parse`, then validates every known packet, including inner `DisplayLut` CRCs.
    pub fn parse_validated(raw: &'a [u8]) -> Result<Self, ConfigError> {
        let envelope = Self::parse(raw)?;
        validate_config_packets(envelope.packets)?;
        Ok(envelope)
    }

    pub const fn raw(&self) -> &'a [u8] {
        self.raw
    }

    pub fn stored_crc(&self) -> u16 {
        let (_, crc) = self.raw.split_at(self.raw.len() - CONFIG_CRC_LEN);
        match crc {
            [low, high] => u16::from_le_bytes([*low, *high]),
            _ => unreachable!(),
        }
    }

    pub const fn tlvs(&self) -> TlvView<'a, FlexFraming> {
        TlvView::new(self.packets)
    }
}

/// `DisplayLut` (0xAF) writer that stamps the inner CRC-16 over `lut_bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayLutWrite<'a> {
    pub instance_number: u8,
    pub lut_slot: u8,
    pub lut_bytes: &'a [u8],
}

impl TlvEncode<u8> for DisplayLutWrite<'_> {
    const ID: u8 = DisplayLut::ID;

    fn encoded_len(&self) -> usize {
        DisplayLut::HEAD_LEN + self.lut_bytes.len()
    }

    fn encode_tlv(&self, output: &mut [u8]) -> Result<usize, ConfigError> {
        if self.lut_slot & !DisplayLut::LUT_SLOT_MASK != 0 {
            return Err(ConfigError::ReservedBits);
        }
        let total = self.encoded_len();
        let slot = output.get_mut(..total).ok_or(ConfigError::BufferTooShort)?;
        let (head, tail) = slot.split_at_mut(DisplayLut::HEAD_LEN);
        let [crc_low, crc_high] = crc16_ccitt_false(self.lut_bytes).to_le_bytes();
        head[DisplayLut::INSTANCE_NUMBER_OFFSET] = self.instance_number;
        head[DisplayLut::LUT_SLOT_OFFSET] = self.lut_slot;
        head[DisplayLut::CRC16_OFFSET] = crc_low;
        head[DisplayLut::CRC16_OFFSET + 1] = crc_high;
        tail.copy_from_slice(self.lut_bytes);
        Ok(total)
    }
}

/// Builds a Flex envelope in caller storage, maintaining the outer CRC as
/// records are pushed so `finish` needs no second scan.
#[derive(Debug)]
pub struct FlexBuilder<'a> {
    output: &'a mut [u8],
    cursor: usize,
    next_seq: u16,
    extended_seen: bool,
    running_crc: u16,
    multiplicity: PacketMultiplicityTracker,
}

impl<'a> FlexBuilder<'a> {
    pub fn new(output: &'a mut [u8]) -> Result<Self, ConfigError> {
        if output.len() < CONFIG_HEADER_LEN + CONFIG_CRC_LEN {
            return Err(ConfigError::BufferTooShort);
        }
        Ok(Self {
            output,
            cursor: CONFIG_HEADER_LEN,
            next_seq: 0,
            extended_seen: false,
            running_crc: outer_crc_prefix(CONFIG_FORMAT_VERSION),
            multiplicity: PacketMultiplicityTracker::new(),
        })
    }

    /// Appends `record` and returns its sequence number. Legacy records must
    /// precede length-prefixed ones, and generated per-ID multiplicity limits
    /// are checked before mutating builder state or output storage.
    pub fn push<R: TlvEncode<u8>>(&mut self, record: &R) -> Result<u8, ConfigError> {
        let seq = u8::try_from(self.next_seq).map_err(|_| ConfigError::TooLarge)?;
        let is_extended = R::ID >= LENGTH_PREFIXED_PACKET_ID;
        if self.extended_seen && !is_extended {
            return Err(ConfigError::InvalidPacketOrder);
        }
        self.multiplicity.can_record(R::ID)?;
        let needed = header_len(R::ID)
            .checked_add(record.encoded_len())
            .ok_or(ConfigError::TooLarge)?;
        let end = self
            .cursor
            .checked_add(needed)
            .ok_or(ConfigError::TooLarge)?;
        let end_with_crc = end
            .checked_add(CONFIG_CRC_LEN)
            .ok_or(ConfigError::TooLarge)?;
        if end_with_crc > ConfigWriter::MAX_SIZE {
            return Err(ConfigError::TooLarge);
        }
        if end_with_crc > self.output.len() {
            return Err(ConfigError::BufferTooShort);
        }
        let slot = self
            .output
            .get_mut(self.cursor..end)
            .ok_or(ConfigError::BufferTooShort)?;
        let written = FlexFraming::write_record(slot, seq, record)?;
        self.multiplicity.record(R::ID)?;
        self.running_crc = crc16_extend(self.running_crc, &slot[..written]);
        self.cursor += written;
        self.next_seq += 1;
        self.extended_seen |= is_extended;
        Ok(seq)
    }

    /// Appends a raw packet `(id, body)` preserving ordering, multiplicity,
    /// capacity, and CRC invariants without mutating state on rejection.
    pub fn push_raw(&mut self, id: u8, body: &[u8]) -> Result<u8, ConfigError> {
        let seq = u8::try_from(self.next_seq).map_err(|_| ConfigError::TooLarge)?;
        let is_extended = id >= LENGTH_PREFIXED_PACKET_ID;
        if self.extended_seen && !is_extended {
            return Err(ConfigError::InvalidPacketOrder);
        }
        self.multiplicity.can_record(id)?;
        let hdr_len = header_len(id);
        let needed = hdr_len
            .checked_add(body.len())
            .ok_or(ConfigError::TooLarge)?;
        let end = self
            .cursor
            .checked_add(needed)
            .ok_or(ConfigError::TooLarge)?;
        let end_with_crc = end
            .checked_add(CONFIG_CRC_LEN)
            .ok_or(ConfigError::TooLarge)?;
        if end_with_crc > ConfigWriter::MAX_SIZE {
            return Err(ConfigError::TooLarge);
        }
        if end_with_crc > self.output.len() {
            return Err(ConfigError::BufferTooShort);
        }
        let slot = self
            .output
            .get_mut(self.cursor..end)
            .ok_or(ConfigError::BufferTooShort)?;
        let (header, dst_body) = slot.split_at_mut(hdr_len);
        if is_extended {
            let wire_len = u16::try_from(body.len()).map_err(|_| ConfigError::TooLarge)?;
            let [lo, hi] = wire_len.to_le_bytes();
            header.copy_from_slice(&[seq, id, lo, hi]);
        } else {
            let expected = legacy_body_len(id).ok_or(ConfigError::UnknownPacket)?;
            if body.len() != expected {
                return Err(ConfigError::InvalidBody);
            }
            header.copy_from_slice(&[seq, id]);
        }
        dst_body.copy_from_slice(body);
        self.multiplicity.record(id)?;
        self.running_crc = crc16_extend(self.running_crc, slot);
        self.cursor += needed;
        self.next_seq += 1;
        self.extended_seen |= is_extended;
        Ok(seq)
    }

    /// The outer CRC of everything pushed so far.
    pub const fn running_crc(&self) -> u16 {
        self.running_crc
    }

    #[cfg(kani)]
    pub(crate) fn set_multiplicity_for_proof(&mut self, id: u8, count: u8) {
        if let Some(idx) = tlv::packet_multiplicity_index(id) {
            self.multiplicity.set_count_for_proof(idx, count);
        }
    }

    /// Stamps length, version and CRC, and returns the finished envelope bytes.
    pub fn finish(self) -> Result<&'a [u8], ConfigError> {
        let Self {
            output,
            cursor,
            running_crc,
            ..
        } = self;
        let total_len = cursor + CONFIG_CRC_LEN;
        let wire_len = u16::try_from(total_len).map_err(|_| ConfigError::TooLarge)?;
        let frame = output
            .get_mut(..total_len)
            .ok_or(ConfigError::BufferTooShort)?;
        let (header, crc) = frame.split_at_mut(CONFIG_HEADER_LEN);
        let [length_low, length_high] = wire_len.to_le_bytes();
        header.copy_from_slice(&[length_low, length_high, CONFIG_FORMAT_VERSION]);
        let crc_start = crc.len() - CONFIG_CRC_LEN;
        crc[crc_start..].copy_from_slice(&running_crc.to_le_bytes());
        Ok(frame)
    }
}
