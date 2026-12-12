//! Typed lifecycle and peripheral commands (`0x000F`, `0x0051`–`0x0053`, `0x0073`, `0x0075`, `0x0077`).

use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireWriter;

const CMD_REBOOT: u16 = wire::CMD_REBOOT as u16;
const CMD_ENTER_DFU: u16 = wire::CMD_ENTER_DFU as u16;
const CMD_POWER_OFF: u16 = wire::CMD_POWER_OFF as u16;
const CMD_DEEP_SLEEP: u16 = wire::CMD_DEEP_SLEEP as u16;
const CMD_LED_ACTIVATE: u16 = wire::CMD_LED_ACTIVATE as u16;
const CMD_LED_STOP: u16 = wire::CMD_LED_STOP as u16;
const CMD_BUZZER: u16 = wire::CMD_BUZZER as u16;

/// Typed lifecycle and peripheral command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleCommand<'a> {
    Reboot,
    EnterDfu,
    PowerOff,
    DeepSleep {
        wake_seconds: Option<u32>,
    },
    LedActivate {
        instance: u8,
        mode: u8,
        duration_s: u16,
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

impl LifecycleCommand<'_> {
    pub const fn opcode(&self) -> u16 {
        match self {
            Self::Reboot => CMD_REBOOT,
            Self::EnterDfu => CMD_ENTER_DFU,
            Self::PowerOff => CMD_POWER_OFF,
            Self::DeepSleep { .. } => CMD_DEEP_SLEEP,
            Self::LedActivate { .. } => CMD_LED_ACTIVATE,
            Self::LedStop { .. } => CMD_LED_STOP,
            Self::Buzzer { .. } => CMD_BUZZER,
        }
    }

    /// Returns `true` if a transport disconnect after sending this command is expected.
    pub const fn expects_disconnect(&self) -> bool {
        matches!(
            self,
            Self::Reboot | Self::EnterDfu | Self::PowerOff | Self::DeepSleep { .. }
        )
    }
}

/// Outcome of a lifecycle or peripheral command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleOutcome {
    Acked,
    DisconnectedExpected,
    TransportFailed,
    Rejected(u8),
    AuthRequired,
    IntegrityFailure,
}

/// Errors from encoding or decoding lifecycle commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    BufferTooShort,
    Decode(DecodeError),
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
    let needed = match cmd {
        LifecycleCommand::Reboot | LifecycleCommand::EnterDfu | LifecycleCommand::PowerOff => 2,
        LifecycleCommand::DeepSleep { wake_seconds } => {
            if wake_seconds.is_some() {
                6
            } else {
                2
            }
        }
        LifecycleCommand::LedActivate { .. } => 6,
        LifecycleCommand::LedStop { .. } => 3,
        LifecycleCommand::Buzzer { patterns, .. } => patterns
            .len()
            .checked_add(5)
            .ok_or(LifecycleError::BufferTooShort)?,
    };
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
                w.u32_le(secs).map_err(|_| LifecycleError::BufferTooShort)?;
            }
        }
        LifecycleCommand::LedActivate {
            instance,
            mode,
            duration_s,
        } => {
            w.u8(instance).map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(mode).map_err(|_| LifecycleError::BufferTooShort)?;
            w.u16_le(duration_s)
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
            let pattern_count =
                u8::try_from(patterns.len()).map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(instance).map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(outer_repeats)
                .map_err(|_| LifecycleError::BufferTooShort)?;
            w.u8(pattern_count)
                .map_err(|_| LifecycleError::BufferTooShort)?;
            w.write(patterns)
                .map_err(|_| LifecycleError::BufferTooShort)?;
        }
    }
    Ok(needed)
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
        Response::Nack { data, .. } => Ok(LifecycleOutcome::Rejected(
            data.first().copied().unwrap_or(0),
        )),
        Response::AuthRequired { .. } => Ok(LifecycleOutcome::AuthRequired),
        Response::IntegrityFailure { .. } => Ok(LifecycleOutcome::IntegrityFailure),
        _ => Ok(LifecycleOutcome::TransportFailed),
    }
}

/// Maps a transport disconnect to `DisconnectedExpected` or `TransportFailed` based on `cmd`.
pub const fn handle_disconnect(cmd: LifecycleCommand<'_>) -> LifecycleOutcome {
    if cmd.expects_disconnect() {
        LifecycleOutcome::DisconnectedExpected
    } else {
        LifecycleOutcome::TransportFailed
    }
}
