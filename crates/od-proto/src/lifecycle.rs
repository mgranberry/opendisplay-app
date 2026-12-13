//! Typed lifecycle and peripheral commands (`0x000F`, `0x0051`–`0x0053`, `0x0073`, `0x0075`, `0x0077`).

use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::session::Outcome;
use crate::wire::{WireReader, WireWriter};
use core::num::NonZeroU16;

/// Maximum buzzer melody bytes accepted by the pinned firmware handler.
/// See `docs/BUZZER_MUSIC_PROTOCOL_REFERENCE.md` in the protocol submodule.
const MAX_BUZZER_PAYLOAD_LEN: usize = 256;
const BUZZER_STEP_LEN: usize = 2;

/// Typed lifecycle and peripheral command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleCommand<'a> {
    Reboot,
    EnterDfu,
    PowerOff,
    DeepSleep {
        wake_seconds: Option<NonZeroU16>,
    },
    LedActivate {
        instance: u8,
        pattern: LedFlashPattern,
    },
    LedStop {
        instance: u8,
    },
    Buzzer {
        instance: u8,
        outer_repeats: u8,
        patterns: &'a [u8],
    },
}

/// The 12-byte `LedFlashPattern` payload defined in the pinned structs header.
/// The reserved final byte is always encoded as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LedFlashPattern {
    pub mode_brightness: u8,
    pub color1: u8,
    pub loop1_delay_count: u8,
    pub inter_loop_delay1: u8,
    pub color2: u8,
    pub loop2_delay_count: u8,
    pub inter_loop_delay2: u8,
    pub color3: u8,
    pub loop3_delay_count: u8,
    pub inter_loop_delay3: u8,
    pub group_repeats: u8,
}

impl LedFlashPattern {
    const WIRE_LEN: usize = 12;

    const fn wire_bytes(self) -> [u8; Self::WIRE_LEN] {
        [
            self.mode_brightness,
            self.color1,
            self.loop1_delay_count,
            self.inter_loop_delay1,
            self.color2,
            self.loop2_delay_count,
            self.inter_loop_delay2,
            self.color3,
            self.loop3_delay_count,
            self.inter_loop_delay3,
            self.group_repeats,
            0,
        ]
    }
}

impl LifecycleCommand<'_> {
    pub const fn opcode(&self) -> u16 {
        match self {
            Self::Reboot => wire::CMD_REBOOT as u16,
            Self::EnterDfu => wire::CMD_ENTER_DFU as u16,
            Self::PowerOff => wire::CMD_POWER_OFF as u16,
            Self::DeepSleep { .. } => wire::CMD_DEEP_SLEEP as u16,
            Self::LedActivate { .. } => wire::CMD_LED_ACTIVATE as u16,
            Self::LedStop { .. } => wire::CMD_LED_STOP as u16,
            Self::Buzzer { .. } => wire::CMD_BUZZER as u16,
        }
    }

    /// Returns `true` if a transport disconnect after sending this command is expected.
    pub const fn expects_disconnect(&self) -> bool {
        matches!(
            self,
            Self::Reboot | Self::EnterDfu | Self::PowerOff | Self::DeepSleep { .. }
        )
    }

    /// These commands have no required reply; complete when the transport sends them.
    pub const fn is_send_only(&self) -> bool {
        self.expects_disconnect()
    }

    pub(crate) fn encoded_layout(self) -> Result<(usize, u8), LifecycleError> {
        match self {
            Self::Reboot | Self::EnterDfu | Self::PowerOff => Ok((2, 0)),
            Self::DeepSleep { wake_seconds } => {
                Ok((2 + 2 * usize::from(wake_seconds.is_some()), 0))
            }
            Self::LedActivate { .. } => Ok((2 + 1 + LedFlashPattern::WIRE_LEN, 0)),
            Self::LedStop { .. } => Ok((3, 0)),
            Self::Buzzer { patterns, .. } => {
                let payload_len = 3usize
                    .checked_add(patterns.len())
                    .ok_or(LifecycleError::BuzzerMelodyTooLong)?;
                if payload_len > MAX_BUZZER_PAYLOAD_LEN {
                    return Err(LifecycleError::BuzzerMelodyTooLong);
                }
                let count = validate_buzzer_patterns(patterns)?;
                let frame_len = 2usize
                    .checked_add(payload_len)
                    .ok_or(LifecycleError::BuzzerMelodyTooLong)?;
                Ok((frame_len, count))
            }
        }
    }
}

/// Caller knowledge for the exact command form on the selected target.
/// For example, some targets accept short sleep but ignore its wake duration.
/// The protocol has no common capability bitmap for these operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationCapability {
    Supported,
    Unsupported,
    Unknown,
}

/// Outcome of a lifecycle or peripheral command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleOutcome {
    Acked,
    DisconnectedExpected,
    SentUnconfirmed,
    TransportFailed,
    Unsupported,
    Rejected(u8),
    RejectedWithoutCode,
    AuthRequired,
    IntegrityFailure,
    SecureSessionGone,
    SecureOversize,
    SecureCryptoEngineFailure,
}

/// Errors from encoding or decoding lifecycle commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    BufferTooShort,
    MissingNackCode,
    InvalidBuzzerPatterns,
    TooManyBuzzerPatterns,
    BuzzerMelodyTooLong,
    InvalidCommand,
    Decode(DecodeError),
}

/// Decodes a typed lifecycle or peripheral command frame from `frame`.
pub fn decode_lifecycle_command(frame: &[u8]) -> Result<LifecycleCommand<'_>, LifecycleError> {
    let mut reader = WireReader::new(frame);
    let opcode = reader
        .u16_be()
        .map_err(|_| LifecycleError::InvalidCommand)?;
    match u32::from(opcode) {
        wire::CMD_REBOOT => {
            if !reader.remaining().is_empty() {
                return Err(LifecycleError::InvalidCommand);
            }
            Ok(LifecycleCommand::Reboot)
        }
        wire::CMD_ENTER_DFU => {
            if !reader.remaining().is_empty() {
                return Err(LifecycleError::InvalidCommand);
            }
            Ok(LifecycleCommand::EnterDfu)
        }
        wire::CMD_POWER_OFF => {
            if !reader.remaining().is_empty() {
                return Err(LifecycleError::InvalidCommand);
            }
            Ok(LifecycleCommand::PowerOff)
        }
        wire::CMD_DEEP_SLEEP => match reader.remaining() {
            [] => Ok(LifecycleCommand::DeepSleep { wake_seconds: None }),
            [_, _] => {
                let raw = reader
                    .u16_be()
                    .map_err(|_| LifecycleError::InvalidCommand)?;
                let wake_seconds = NonZeroU16::new(raw).ok_or(LifecycleError::InvalidCommand)?;
                Ok(LifecycleCommand::DeepSleep {
                    wake_seconds: Some(wake_seconds),
                })
            }
            _ => Err(LifecycleError::InvalidCommand),
        },
        wire::CMD_LED_ACTIVATE => {
            let instance = reader.u8().map_err(|_| LifecycleError::InvalidCommand)?;
            let raw = reader
                .take(LedFlashPattern::WIRE_LEN)
                .map_err(|_| LifecycleError::InvalidCommand)?;
            if !reader.remaining().is_empty() || raw[LedFlashPattern::WIRE_LEN - 1] != 0 {
                return Err(LifecycleError::InvalidCommand);
            }
            Ok(LifecycleCommand::LedActivate {
                instance,
                pattern: LedFlashPattern {
                    mode_brightness: raw[0],
                    color1: raw[1],
                    loop1_delay_count: raw[2],
                    inter_loop_delay1: raw[3],
                    color2: raw[4],
                    loop2_delay_count: raw[5],
                    inter_loop_delay2: raw[6],
                    color3: raw[7],
                    loop3_delay_count: raw[8],
                    inter_loop_delay3: raw[9],
                    group_repeats: raw[10],
                },
            })
        }
        wire::CMD_LED_STOP => {
            let instance = reader.u8().map_err(|_| LifecycleError::InvalidCommand)?;
            if !reader.remaining().is_empty() {
                return Err(LifecycleError::InvalidCommand);
            }
            Ok(LifecycleCommand::LedStop { instance })
        }
        wire::CMD_BUZZER => {
            let instance = reader.u8().map_err(|_| LifecycleError::InvalidCommand)?;
            let outer_repeats = reader.u8().map_err(|_| LifecycleError::InvalidCommand)?;
            let declared_count = reader.u8().map_err(|_| LifecycleError::InvalidCommand)?;
            let patterns = reader.remaining();
            let payload_len = 3usize
                .checked_add(patterns.len())
                .ok_or(LifecycleError::BuzzerMelodyTooLong)?;
            if payload_len > MAX_BUZZER_PAYLOAD_LEN {
                return Err(LifecycleError::BuzzerMelodyTooLong);
            }
            let actual_count = validate_buzzer_patterns(patterns)?;
            if declared_count != actual_count {
                return Err(LifecycleError::InvalidBuzzerPatterns);
            }
            Ok(LifecycleCommand::Buzzer {
                instance,
                outer_repeats,
                patterns,
            })
        }
        _ => Err(LifecycleError::InvalidCommand),
    }
}

impl From<DecodeError> for LifecycleError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}

/// Encodes `cmd` into `out` and returns the byte length.
pub fn encode_lifecycle_command(
    cmd: LifecycleCommand<'_>,
    out: &mut [u8],
) -> Result<usize, LifecycleError> {
    let (needed, buzzer_pattern_count) = cmd.encoded_layout()?;
    let slot = out
        .get_mut(..needed)
        .ok_or(LifecycleError::BufferTooShort)?;
    let mut w = WireWriter::new(slot);
    w.u16_be(cmd.opcode())
        .map_err(|_| LifecycleError::BufferTooShort)?;
    match cmd {
        LifecycleCommand::Reboot | LifecycleCommand::EnterDfu | LifecycleCommand::PowerOff => {}
        LifecycleCommand::DeepSleep { wake_seconds } => {
            if let Some(secs) = wake_seconds {
                w.u16_be(secs.get())
                    .map_err(|_| LifecycleError::BufferTooShort)?;
            }
        }
        LifecycleCommand::LedActivate { instance, pattern } => {
            w.u8(instance).map_err(|_| LifecycleError::BufferTooShort)?;
            w.write(&pattern.wire_bytes())
                .map_err(|_| LifecycleError::BufferTooShort)?;
        }
        LifecycleCommand::LedStop { instance } => {
            w.u8(instance).map_err(|_| LifecycleError::BufferTooShort)?;
        }
        LifecycleCommand::Buzzer {
            instance,
            outer_repeats,
            patterns,
        } => {
            w.u8(instance).map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(outer_repeats)
                .map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(buzzer_pattern_count)
                .map_err(|_| LifecycleError::BufferTooShort)?;
            w.write(patterns)
                .map_err(|_| LifecycleError::BufferTooShort)?;
        }
    }
    Ok(needed)
}

/// Validates nested `[step_count][frequency,duration]...` records and returns
/// the number of records. Rejects malformed data before the output is touched.
fn validate_buzzer_patterns(patterns: &[u8]) -> Result<u8, LifecycleError> {
    let mut reader = WireReader::new(patterns);
    let mut count = 0u8;
    while !reader.remaining().is_empty() {
        let step_count = usize::from(
            reader
                .u8()
                .map_err(|_| LifecycleError::InvalidBuzzerPatterns)?,
        );
        let step_bytes = step_count
            .checked_mul(BUZZER_STEP_LEN)
            .ok_or(LifecycleError::InvalidBuzzerPatterns)?;
        reader
            .take(step_bytes)
            .map_err(|_| LifecycleError::InvalidBuzzerPatterns)?;
        count = count
            .checked_add(1)
            .ok_or(LifecycleError::TooManyBuzzerPatterns)?;
    }
    if count == 0 {
        return Err(LifecycleError::InvalidBuzzerPatterns);
    }
    Ok(count)
}

/// Decodes a reply frame in the context of `cmd`.
pub fn decode_lifecycle_reply(
    cmd: LifecycleCommand<'_>,
    frame: &[u8],
) -> Result<LifecycleOutcome, LifecycleError> {
    let resp = ResponseDecoder::decode(
        wire::CommandOpcode(cmd.opcode()),
        SessionPhase::Reply,
        frame,
    )?;
    match resp {
        Response::Ack { .. } => Ok(LifecycleOutcome::Acked),
        Response::Nack { data, .. } => {
            let Some(&code) = data.first() else {
                return if matches!(
                    cmd,
                    LifecycleCommand::LedActivate { .. }
                        | LifecycleCommand::LedStop { .. }
                        | LifecycleCommand::Buzzer { .. }
                ) {
                    Ok(LifecycleOutcome::RejectedWithoutCode)
                } else {
                    Err(LifecycleError::MissingNackCode)
                };
            };
            if code == 0
                && matches!(
                    cmd,
                    LifecycleCommand::PowerOff | LifecycleCommand::DeepSleep { .. }
                )
            {
                Ok(LifecycleOutcome::Unsupported)
            } else {
                Ok(LifecycleOutcome::Rejected(code))
            }
        }
        Response::AuthRequired { .. } => Ok(LifecycleOutcome::AuthRequired),
        Response::IntegrityFailure { .. } => Ok(LifecycleOutcome::IntegrityFailure),
        _ => Ok(LifecycleOutcome::TransportFailed),
    }
}

/// Interpret a generic session completion with lifecycle command context.
pub fn map_session_outcome(
    cmd: LifecycleCommand<'_>,
    outcome: Outcome<'_>,
) -> Result<LifecycleOutcome, LifecycleError> {
    match outcome {
        Outcome::Reply(frame) => decode_lifecycle_reply(cmd, frame),
        Outcome::Sent => Ok(LifecycleOutcome::SentUnconfirmed),
        Outcome::Disconnected { frame_sent: true } if cmd.expects_disconnect() => {
            Ok(LifecycleOutcome::DisconnectedExpected)
        }
        Outcome::TimedOut { frame_sent: true } if cmd.expects_disconnect() => {
            Ok(LifecycleOutcome::SentUnconfirmed)
        }
        Outcome::TransportFailed | Outcome::Disconnected { .. } => {
            Ok(LifecycleOutcome::TransportFailed)
        }
        Outcome::Aborted | Outcome::ReplyTooLarge => Ok(LifecycleOutcome::TransportFailed),
        Outcome::SecureSessionGone => Ok(LifecycleOutcome::SecureSessionGone),
        Outcome::SecureFailure(crate::session::SecureFailure::Oversize) => {
            Ok(LifecycleOutcome::SecureOversize)
        }
        Outcome::SecureFailure(crate::session::SecureFailure::CryptoEngine) => {
            Ok(LifecycleOutcome::SecureCryptoEngineFailure)
        }
        Outcome::Finished | Outcome::TimedOut { .. } => Ok(LifecycleOutcome::TransportFailed),
    }
}
