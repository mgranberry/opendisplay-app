//! Checked decoding of plaintext host-to-device command frames.

use crate::direct::{
    partial_flags_valid, DirectRefreshMode, DriveStartConfig, PartialNack, PartialStartConfig,
    PARTIAL_PIXEL_ALIGNMENT,
};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::lifecycle::{decode_lifecycle_command, LifecycleCommand};
use crate::pipe::{PipePartial, PipeRefreshMode, PipeStartConfig, PipeStartNack, PIPE_MIN_WINDOW};
use crate::wire::{BufferTooShort, WireReader};

const PIPE_MAX_DATA_PAYLOAD: usize =
    (crate::pipe::PIPE_MAX_FRAME_IP as usize) - (wire::PIPE_FRAME_OVERHEAD as usize);
const DIRECT_MAX_DATA_PAYLOAD: usize = (wire::OD_LAN_MAX_PAYLOAD as usize) - size_of::<u16>();
const CONFIG_WRITE_FIRST_HEADER_LEN: usize = size_of::<u16>();

/// Error returned when decoding a host-to-device command frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandDecodeError {
    Truncated,
    TrailingBytes,
    UnknownOpcode,
    InvalidConfig,
    InvalidPipePartial(PipeStartNack),
    InvalidPartialStart(PartialNack),
    InvalidDriveStart { mode: u8, code: u8 },
    InvalidRefreshMode,
    InvalidPayload,
}

impl From<BufferTooShort> for CommandDecodeError {
    fn from(_: BufferTooShort) -> Self {
        Self::Truncated
    }
}

/// Decoded payload for `CMD_DIRECT_WRITE_START` (`0x0070`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectStart<'a> {
    Bare,
    Compressed {
        uncompressed_size: u32,
        initial_zlib: &'a [u8],
    },
}

/// Decoded parameters for `CMD_DIRECT_WRITE_END` (`0x0072`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectEnd {
    pub refresh: DirectRefreshMode,
    pub new_etag: Option<u32>,
    pub bare: bool,
}

/// Decoded payload for `CMD_CONFIG_WRITE` (`0x0041`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigWritePayload<'a> {
    Single { data: &'a [u8] },
    FirstChunk { total_len: u16, data: &'a [u8] },
}

/// Typed host-to-device command frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command<'a> {
    ReadConfig,
    ConfigWrite(ConfigWritePayload<'a>),
    ConfigChunk(&'a [u8]),
    ConfigClear,
    ReadIdent,
    ReadMsd,
    DirectWriteStart(DirectStart<'a>),
    PartialWriteStart {
        config: PartialStartConfig,
        initial_stream: &'a [u8],
    },
    DriveWriteStart {
        config: DriveStartConfig,
        initial_data: &'a [u8],
    },
    DirectWriteData(&'a [u8]),
    DirectWriteEnd(DirectEnd),
    PipeWriteStart(PipeStartConfig),
    PipeWriteData {
        seq: u8,
        data: &'a [u8],
    },
    PipeWriteEnd {
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
    },
    Lifecycle(LifecycleCommand<'a>),
}

/// Stateless decoder for plaintext host-to-device command frames.
pub struct CommandDecoder;

impl CommandDecoder {
    /// Decode one plaintext host-to-device Direct upload command frame.
    pub fn decode_direct(frame: &[u8]) -> Result<Command<'_>, CommandDecodeError> {
        let mut reader = WireReader::new(frame);
        let opcode = reader.u16_be()?;
        Self::decode_direct_body(u32::from(opcode), &mut reader)
    }

    /// Decode one plaintext host-to-device Pipe upload command frame.
    pub fn decode_pipe(frame: &[u8]) -> Result<Command<'_>, CommandDecodeError> {
        let mut reader = WireReader::new(frame);
        let opcode = reader.u16_be()?;
        Self::decode_pipe_body(u32::from(opcode), &mut reader)
    }

    fn decode_direct_body<'a>(
        opcode: u32,
        reader: &mut WireReader<'a>,
    ) -> Result<Command<'a>, CommandDecodeError> {
        match opcode {
            wire::CMD_DIRECT_WRITE_START => decode_direct_start(reader),
            wire::CMD_PARTIAL_WRITE_START => decode_partial_start(reader),
            wire::CMD_DRIVE_WRITE_START => decode_drive_start(reader),
            wire::CMD_DIRECT_WRITE_DATA => {
                let data = reader.remaining();
                if data.is_empty() || data.len() > DIRECT_MAX_DATA_PAYLOAD {
                    return Err(CommandDecodeError::InvalidPayload);
                }
                Ok(Command::DirectWriteData(data))
            }
            wire::CMD_DIRECT_WRITE_END => decode_direct_end(reader),
            _ => Err(CommandDecodeError::UnknownOpcode),
        }
    }

    fn decode_pipe_body<'a>(
        opcode: u32,
        reader: &mut WireReader<'a>,
    ) -> Result<Command<'a>, CommandDecodeError> {
        match opcode {
            wire::CMD_PIPE_WRITE_START => decode_pipe_start(reader),
            wire::CMD_PIPE_WRITE_DATA => {
                let seq = reader.u8()?;
                let data = reader.remaining();
                if data.is_empty() || data.len() > PIPE_MAX_DATA_PAYLOAD {
                    return Err(CommandDecodeError::InvalidPayload);
                }
                Ok(Command::PipeWriteData { seq, data })
            }
            wire::CMD_PIPE_WRITE_END => decode_pipe_end(reader),
            _ => Err(CommandDecodeError::UnknownOpcode),
        }
    }

    /// Decode one plaintext host-to-device command frame.
    pub fn decode(frame: &[u8]) -> Result<Command<'_>, CommandDecodeError> {
        let mut reader = WireReader::new(frame);
        let opcode = reader.u16_be()?;
        let op = u32::from(opcode);
        match op {
            wire::CMD_CONFIG_READ => {
                require_empty(&reader)?;
                Ok(Command::ReadConfig)
            }
            wire::CMD_CONFIG_CLEAR => {
                require_empty(&reader)?;
                Ok(Command::ConfigClear)
            }
            wire::CMD_READ_IDENT => {
                require_empty(&reader)?;
                Ok(Command::ReadIdent)
            }
            wire::CMD_READ_MSD => {
                require_empty(&reader)?;
                Ok(Command::ReadMsd)
            }
            wire::CMD_CONFIG_WRITE => decode_config_write(&mut reader),
            wire::CMD_CONFIG_CHUNK => {
                let data = reader.remaining();
                if data.is_empty() || data.len() > wire::CONFIG_CHUNK_SIZE as usize {
                    return Err(CommandDecodeError::InvalidPayload);
                }
                Ok(Command::ConfigChunk(data))
            }
            wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_DRIVE_WRITE_START
            | wire::CMD_DIRECT_WRITE_DATA
            | wire::CMD_DIRECT_WRITE_END => Self::decode_direct_body(op, &mut reader),
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END => {
                Self::decode_pipe_body(op, &mut reader)
            }
            wire::CMD_REBOOT
            | wire::CMD_ENTER_DFU
            | wire::CMD_POWER_OFF
            | wire::CMD_DEEP_SLEEP
            | wire::CMD_LED_ACTIVATE
            | wire::CMD_LED_STOP
            | wire::CMD_BUZZER => decode_lifecycle_command(frame)
                .map(Command::Lifecycle)
                .map_err(|_| CommandDecodeError::InvalidPayload),
            _ => Err(CommandDecodeError::UnknownOpcode),
        }
    }
}

fn require_empty(reader: &WireReader<'_>) -> Result<(), CommandDecodeError> {
    if reader.remaining().is_empty() {
        Ok(())
    } else {
        Err(CommandDecodeError::TrailingBytes)
    }
}

fn decode_config_write<'a>(reader: &mut WireReader<'a>) -> Result<Command<'a>, CommandDecodeError> {
    let chunk_cap = wire::CONFIG_CHUNK_SIZE as usize;
    let payload = reader.remaining();
    if payload.is_empty() {
        return Err(CommandDecodeError::InvalidPayload);
    }
    if payload.len() <= chunk_cap {
        return Ok(Command::ConfigWrite(ConfigWritePayload::Single {
            data: payload,
        }));
    }
    if payload.len() != chunk_cap + CONFIG_WRITE_FIRST_HEADER_LEN {
        return Err(CommandDecodeError::InvalidPayload);
    }
    let total_len = reader.u16_le()?;
    if usize::from(total_len) <= chunk_cap {
        return Err(CommandDecodeError::InvalidPayload);
    }
    let data = reader.remaining();
    Ok(Command::ConfigWrite(ConfigWritePayload::FirstChunk {
        total_len,
        data,
    }))
}

fn decode_direct_start<'a>(reader: &mut WireReader<'a>) -> Result<Command<'a>, CommandDecodeError> {
    let payload = reader.remaining();
    if payload.is_empty() {
        return Ok(Command::DirectWriteStart(DirectStart::Bare));
    }
    if payload.len() > DIRECT_MAX_DATA_PAYLOAD {
        return Err(CommandDecodeError::InvalidPayload);
    }
    let uncompressed_size = reader.u32_le()?;
    if uncompressed_size == 0 {
        return Err(CommandDecodeError::InvalidConfig);
    }
    Ok(Command::DirectWriteStart(DirectStart::Compressed {
        uncompressed_size,
        initial_zlib: reader.remaining(),
    }))
}

fn decode_partial_start<'a>(
    reader: &mut WireReader<'a>,
) -> Result<Command<'a>, CommandDecodeError> {
    if reader.remaining().len() > DIRECT_MAX_DATA_PAYLOAD {
        return Err(CommandDecodeError::InvalidPayload);
    }
    let flags = reader.u8()?;
    let old_etag = reader.u32_be()?;
    let new_etag = reader.u32_be()?;
    let x = reader.u16_be()?;
    let y = reader.u16_be()?;
    let w = reader.u16_be()?;
    let h = reader.u16_be()?;
    if !partial_flags_valid(flags) {
        return Err(CommandDecodeError::InvalidPartialStart(PartialNack::Flags));
    }
    if old_etag == 0 || new_etag == 0 {
        return Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::EtagMismatch,
        ));
    }
    if w == 0
        || h == 0
        || u32::from(x) + u32::from(w) > u32::from(u16::MAX)
        || u32::from(y) + u32::from(h) > u32::from(u16::MAX)
    {
        return Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectOob,
        ));
    }
    if !x.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT) || !w.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT) {
        return Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectAlign,
        ));
    }
    Ok(Command::PartialWriteStart {
        config: PartialStartConfig {
            flags,
            old_etag,
            new_etag,
            x,
            y,
            w,
            h,
            is_1bpp: true,
        },
        initial_stream: reader.remaining(),
    })
}

fn decode_drive_start<'a>(reader: &mut WireReader<'a>) -> Result<Command<'a>, CommandDecodeError> {
    if reader.remaining().len() > DIRECT_MAX_DATA_PAYLOAD {
        return Err(CommandDecodeError::InvalidPayload);
    }
    let mode = reader.u8()?;
    let bad_args = CommandDecodeError::InvalidDriveStart {
        mode,
        code: wire::OD_ERR_DRIVE_BAD_ARGS as u8,
    };
    let refresh_raw = reader.u8().map_err(|_| bad_args)?;
    let refresh = parse_direct_refresh_mode(refresh_raw).map_err(|_| bad_args)?;
    let flags = reader.u8().map_err(|_| bad_args)?;
    let reserved = reader.u16_le().map_err(|_| bad_args)?;
    if (flags & (wire::DRIVE_WRITE_FLAG_RESERVED as u8)) != 0 {
        return Err(bad_args);
    }
    let old_etag = if (flags & (wire::DRIVE_WRITE_FLAG_ETAG as u8)) != 0 {
        Some(reader.u32_be().map_err(|_| bad_args)?)
    } else {
        None
    };
    let rect = if (flags & (wire::DRIVE_WRITE_FLAG_RECT as u8)) != 0 {
        let x = reader.u16_le().map_err(|_| bad_args)?;
        let y = reader.u16_le().map_err(|_| bad_args)?;
        let w = reader.u16_le().map_err(|_| bad_args)?;
        let h = reader.u16_le().map_err(|_| bad_args)?;
        Some(PartialRect { x, y, w, h })
    } else {
        None
    };
    let uncompressed_size = if (flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0 {
        let sz = reader.u32_le().map_err(|_| bad_args)?;
        if sz == 0 {
            return Err(bad_args);
        }
        Some(sz)
    } else {
        None
    };
    Ok(Command::DriveWriteStart {
        config: DriveStartConfig {
            mode,
            refresh,
            flags,
            reserved,
            old_etag,
            rect,
            uncompressed_size,
        },
        initial_data: reader.remaining(),
    })
}

fn decode_direct_end(reader: &mut WireReader<'_>) -> Result<Command<'static>, CommandDecodeError> {
    match reader.remaining() {
        [] => Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Full,
            new_etag: None,
            bare: true,
        })),
        [_] => {
            let refresh = parse_direct_refresh_mode(reader.u8()?)?;
            Ok(Command::DirectWriteEnd(DirectEnd {
                refresh,
                new_etag: None,
                bare: false,
            }))
        }
        [_, _, _, _, _] => {
            let refresh = parse_direct_refresh_mode(reader.u8()?)?;
            let new_etag = reader.u32_be()?;
            Ok(Command::DirectWriteEnd(DirectEnd {
                refresh,
                new_etag: Some(new_etag),
                bare: false,
            }))
        }
        _ => Err(CommandDecodeError::InvalidPayload),
    }
}

fn decode_pipe_start(reader: &mut WireReader<'_>) -> Result<Command<'static>, CommandDecodeError> {
    let version = reader.u8()?;
    if version != wire::PIPE_VERSION as u8 {
        return Err(CommandDecodeError::InvalidConfig);
    }
    let flags = reader.u8()?;
    let allowed_flags = (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8;
    if flags & !allowed_flags != 0 {
        return Err(CommandDecodeError::InvalidConfig);
    }
    let req_window = reader.u8()?;
    let req_ack_every = reader.u8()?;
    let client_max_frame = reader.u16_le()?;
    let total_size = reader.u32_le()?;
    if total_size == 0
        || !(PIPE_MIN_WINDOW..=wire::PIPE_ACK_MASK_BITS as u8).contains(&req_window)
        || !(PIPE_MIN_WINDOW..=wire::PIPE_ACK_MASK_BITS as u8).contains(&req_ack_every)
        || client_max_frame <= wire::PIPE_FRAME_OVERHEAD as u16
        || client_max_frame > crate::pipe::PIPE_MAX_FRAME_IP
    {
        return Err(CommandDecodeError::InvalidConfig);
    }
    let is_partial = (flags & wire::PIPE_FLAG_PARTIAL as u8) != 0;
    let partial = if is_partial {
        let p = PipePartial {
            old_etag: reader.u32_le()?,
            x: reader.u16_le()?,
            y: reader.u16_le()?,
            w: reader.u16_le()?,
            h: reader.u16_le()?,
        };
        p.validate_for_panel_reason(u16::MAX, u16::MAX, total_size)
            .map_err(CommandDecodeError::InvalidPipePartial)?;
        Some(p)
    } else {
        None
    };
    require_empty(reader)?;
    Ok(Command::PipeWriteStart(PipeStartConfig {
        flags,
        req_window,
        req_ack_every,
        client_max_frame,
        total_size,
        partial,
    }))
}

fn decode_pipe_end(reader: &mut WireReader<'_>) -> Result<Command<'static>, CommandDecodeError> {
    let refresh = parse_pipe_refresh_mode(reader.u8()?)?;
    let new_etag = match reader.remaining() {
        [] => None,
        [_, _, _, _] => Some(reader.u32_be()?),
        _ => return Err(CommandDecodeError::InvalidPayload),
    };
    Ok(Command::PipeWriteEnd { refresh, new_etag })
}

fn parse_direct_refresh_mode(value: u8) -> Result<DirectRefreshMode, CommandDecodeError> {
    if value == DirectRefreshMode::Full as u8 {
        Ok(DirectRefreshMode::Full)
    } else if value == DirectRefreshMode::Fast as u8 {
        Ok(DirectRefreshMode::Fast)
    } else if value == DirectRefreshMode::Partial as u8 {
        Ok(DirectRefreshMode::Partial)
    } else {
        Err(CommandDecodeError::InvalidRefreshMode)
    }
}

fn parse_pipe_refresh_mode(value: u8) -> Result<PipeRefreshMode, CommandDecodeError> {
    if value == PipeRefreshMode::Full as u8 {
        Ok(PipeRefreshMode::Full)
    } else if value == PipeRefreshMode::Fast as u8 {
        Ok(PipeRefreshMode::Fast)
    } else if value == PipeRefreshMode::Partial as u8 {
        Ok(PipeRefreshMode::Partial)
    } else {
        Err(CommandDecodeError::InvalidRefreshMode)
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::{Command, CommandDecodeError, CommandDecoder, DirectEnd};
    use crate::direct::{
        DirectError, DirectRefreshMode, DirectTransfer, PartialNack, PartialStartConfig,
    };
    use crate::drive_modes::PartialRect;
    use crate::generated::wire_constants as wire;
    use crate::pipe::{PipeRefreshMode, PipeStartConfig, PipeTransfer};

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_pipe_start_command_decode_round_trip() {
        let compressed: bool = kani::any();
        let req_window: u8 = kani::any();
        let req_ack_every: u8 = kani::any();
        let client_max_frame: u16 = kani::any();
        let total_size: u32 = kani::any();
        kani::assume((1..=wire::PIPE_ACK_MASK_BITS as u8).contains(&req_window));
        kani::assume((1..=wire::PIPE_ACK_MASK_BITS as u8).contains(&req_ack_every));
        kani::assume(
            client_max_frame > wire::PIPE_FRAME_OVERHEAD as u16
                && client_max_frame <= crate::pipe::PIPE_MAX_FRAME_IP,
        );
        kani::assume(total_size > 0);

        let cfg = PipeStartConfig {
            flags: if compressed {
                wire::PIPE_FLAG_COMPRESSED as u8
            } else {
                0
            },
            req_window,
            req_ack_every,
            client_max_frame,
            total_size,
            partial: None,
        };
        let mut transfer = PipeTransfer::new();
        let mut buf = [0u8; 16];
        let written = transfer.start(cfg, &mut buf).unwrap();
        assert_eq!(written, 12);
        assert_eq!(buf[0], 0x00);
        assert_eq!(buf[1], 0x80);
        assert_eq!(buf[2], 0x01);
        assert_eq!(buf[3], if compressed { 0x01 } else { 0x00 });
        assert_eq!(buf[4], req_window);
        assert_eq!(buf[5], req_ack_every);
        assert_eq!(u16::from_le_bytes([buf[6], buf[7]]), client_max_frame);
        assert_eq!(
            u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            total_size
        );
        assert_eq!(
            CommandDecoder::decode_pipe(&buf[..written]),
            Ok(Command::PipeWriteStart(cfg))
        );
        kani::cover!(compressed);
        kani::cover!(!compressed);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_pipe_start_command_decode_truncated() {
        let compressed: bool = kani::any();
        let cfg = PipeStartConfig {
            flags: if compressed {
                wire::PIPE_FLAG_COMPRESSED as u8
            } else {
                0
            },
            req_window: 4,
            req_ack_every: 2,
            client_max_frame: 244,
            total_size: 4096,
            partial: None,
        };
        let mut transfer = PipeTransfer::new();
        let mut buf = [0u8; 16];
        let written = transfer.start(cfg, &mut buf).unwrap();
        assert_eq!(written, 12);
        // Truncated by 1 byte must fail cleanly.
        assert_eq!(
            CommandDecoder::decode_pipe(&buf[..written - 1]),
            Err(CommandDecodeError::Truncated)
        );
        kani::cover!(compressed);
        kani::cover!(!compressed);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_pipe_start_command_decode_trailing() {
        let compressed: bool = kani::any();
        let cfg = PipeStartConfig {
            flags: if compressed {
                wire::PIPE_FLAG_COMPRESSED as u8
            } else {
                0
            },
            req_window: 4,
            req_ack_every: 2,
            client_max_frame: 244,
            total_size: 4096,
            partial: None,
        };
        let mut transfer = PipeTransfer::new();
        let mut buf = [0u8; 16];
        let written = transfer.start(cfg, &mut buf).unwrap();
        assert_eq!(written, 12);
        // Trailing byte must fail cleanly.
        assert_eq!(
            CommandDecoder::decode_pipe(&buf[..written + 1]),
            Err(CommandDecodeError::TrailingBytes)
        );
        kani::cover!(compressed);
        kani::cover!(!compressed);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_pipe_end_command_decode_round_trip() {
        // Pipe END round-trip with symbolic refresh and optional ETag.
        let mode_raw: u8 = kani::any();
        let has_etag: bool = kani::any();
        let etag: u32 = kani::any();
        let mut end_buf = [0u8; 8];
        end_buf[0] = 0x00;
        end_buf[1] = wire::CMD_PIPE_WRITE_END as u8;
        end_buf[2] = mode_raw;
        let end_len = if has_etag {
            end_buf[3..7].copy_from_slice(&etag.to_be_bytes());
            7
        } else {
            3
        };
        match CommandDecoder::decode_pipe(&end_buf[..end_len]) {
            Ok(Command::PipeWriteEnd { refresh, new_etag }) => {
                assert!(mode_raw <= 2);
                assert_eq!(refresh as u8, mode_raw);
                assert_eq!(new_etag, if has_etag { Some(etag) } else { None });
                kani::cover!(refresh == PipeRefreshMode::Full && !has_etag);
                kani::cover!(refresh == PipeRefreshMode::Partial && has_etag);
            }
            Err(CommandDecodeError::InvalidRefreshMode) => {
                assert!(mode_raw > 2);
                kani::cover!(true);
            }
            other => panic!("unexpected decode result: {other:?}"),
        }
    }

    #[kani::proof]
    #[kani::unwind(26)]
    fn proof_partial_start_flags_and_round_trip() {
        let flags: u8 = kani::any();
        let old_etag: u32 = kani::any();
        let new_etag: u32 = kani::any();
        let x: u16 = kani::any();
        let y: u16 = kani::any();
        let w: u16 = kani::any();
        let h: u16 = kani::any();
        kani::assume(old_etag != 0 && new_etag != 0);
        kani::assume(w != 0 && h != 0);
        kani::assume(x % 8 == 0 && w % 8 == 0);
        kani::assume(u32::from(x) + u32::from(w) <= u32::from(u16::MAX));
        kani::assume(u32::from(y) + u32::from(h) <= u32::from(u16::MAX));

        let cfg = PartialStartConfig {
            flags,
            old_etag,
            new_etag,
            x,
            y,
            w,
            h,
            is_1bpp: true,
        };
        let mut dt = DirectTransfer::new();
        let mut out = [0xA5u8; 24];

        let mut wire_frame = [0u8; 19];
        wire_frame[0] = 0x00;
        wire_frame[1] = 0x76;
        wire_frame[2] = flags;
        wire_frame[3..7].copy_from_slice(&old_etag.to_be_bytes());
        wire_frame[7..11].copy_from_slice(&new_etag.to_be_bytes());
        wire_frame[11..13].copy_from_slice(&x.to_be_bytes());
        wire_frame[13..15].copy_from_slice(&y.to_be_bytes());
        wire_frame[15..17].copy_from_slice(&w.to_be_bytes());
        wire_frame[17..19].copy_from_slice(&h.to_be_bytes());

        if flags <= 0x01 {
            let written = dt.start_partial(cfg, &[], &mut out).unwrap();
            assert_eq!(written, 19);
            assert_eq!(&out[..19], &wire_frame);
            assert_eq!(
                CommandDecoder::decode_direct(&wire_frame),
                Ok(Command::PartialWriteStart {
                    config: cfg,
                    initial_stream: &[],
                })
            );
            kani::cover!(flags == 0x00);
            kani::cover!(flags == 0x01);
        } else {
            assert_eq!(
                dt.start_partial(cfg, &[], &mut out),
                Err(DirectError::InvalidPartial)
            );
            assert_eq!(out, [0xA5u8; 24]);
            assert_eq!(
                CommandDecoder::decode_direct(&wire_frame),
                Err(CommandDecodeError::InvalidPartialStart(PartialNack::Flags))
            );
            kani::cover!(flags == 0x02);
            kani::cover!((flags & 0x01) != 0 && flags > 0x01);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_direct_end_command_decode() {
        let payload_len: usize = kani::any();
        let mode_raw: u8 = kani::any();
        let etag: u32 = kani::any();
        kani::assume(payload_len <= 6);

        let mut frame = [0u8; 8];
        frame[0] = 0x00;
        frame[1] = 0x72;
        frame[2] = mode_raw;
        frame[3..7].copy_from_slice(&etag.to_be_bytes());

        let res = CommandDecoder::decode_direct(&frame[..2 + payload_len]);
        match payload_len {
            0 => {
                assert_eq!(
                    res,
                    Ok(Command::DirectWriteEnd(DirectEnd {
                        refresh: DirectRefreshMode::Full,
                        new_etag: None,
                        bare: true,
                    }))
                );
                kani::cover!(true);
            }
            1 | 5 => {
                if mode_raw <= 2 {
                    let expected_mode = match mode_raw {
                        0 => DirectRefreshMode::Full,
                        1 => DirectRefreshMode::Fast,
                        _ => DirectRefreshMode::Partial,
                    };
                    assert_eq!(
                        res,
                        Ok(Command::DirectWriteEnd(DirectEnd {
                            refresh: expected_mode,
                            new_etag: if payload_len == 5 { Some(etag) } else { None },
                            bare: false,
                        }))
                    );
                    kani::cover!(payload_len == 1);
                    kani::cover!(payload_len == 5);
                } else {
                    assert_eq!(res, Err(CommandDecodeError::InvalidRefreshMode));
                    kani::cover!(true);
                }
            }
            _ => {
                assert_eq!(res, Err(CommandDecodeError::InvalidPayload));
                kani::cover!(true);
            }
        }
    }

    #[kani::proof]
    fn proof_drive_write_start_decode_roundtrips_and_rejects_reserved_flags() {
        let mode: u8 = kani::any();
        let refresh_raw: u8 = kani::any();
        let flags: u8 = kani::any();
        let rsv: u16 = kani::any();
        let etag: u32 = kani::any();
        let rx: u16 = kani::any();
        let ry: u16 = kani::any();
        let rw: u16 = kani::any();
        let rh: u16 = kani::any();
        let sz: u32 = kani::any();

        let mut frame = [0u8; 23];
        frame[0] = 0x00;
        frame[1] = 0x85;
        frame[2] = mode;
        frame[3] = refresh_raw;
        frame[4] = flags;
        frame[5..7].copy_from_slice(&rsv.to_le_bytes());

        let has_etag = (flags & 0x08) != 0;
        let has_rect = (flags & 0x10) != 0;
        let has_comp = (flags & 0x01) != 0;

        let mut len = 7usize;
        if has_etag {
            frame[len..len + 4].copy_from_slice(&etag.to_be_bytes());
            len += 4;
        }
        if has_rect {
            frame[len..len + 2].copy_from_slice(&rx.to_le_bytes());
            frame[len + 2..len + 4].copy_from_slice(&ry.to_le_bytes());
            frame[len + 4..len + 6].copy_from_slice(&rw.to_le_bytes());
            frame[len + 6..len + 8].copy_from_slice(&rh.to_le_bytes());
            len += 8;
        }
        if has_comp {
            frame[len..len + 4].copy_from_slice(&sz.to_le_bytes());
            len += 4;
        }

        let res = CommandDecoder::decode_direct(&frame[..len]);
        if refresh_raw > 2 || (flags & 0xE0) != 0 || (has_comp && sz == 0) {
            assert!(res == Err(CommandDecodeError::InvalidDriveStart { mode, code: 0x01 }));
        } else if let Ok(Command::DriveWriteStart { config, .. }) = res {
            assert!(config.mode == mode);
            assert!(config.flags == flags);
            assert!(config.reserved == rsv);
            assert!(config.old_etag == if has_etag { Some(etag) } else { None });
            assert!(
                config.rect
                    == if has_rect {
                        Some(PartialRect {
                            x: rx,
                            y: ry,
                            w: rw,
                            h: rh,
                        })
                    } else {
                        None
                    }
            );
            assert!(config.uncompressed_size == if has_comp { Some(sz) } else { None });
            kani::cover!(has_etag && has_rect && has_comp);
            kani::cover!(has_rect && !has_etag && !has_comp);
        } else {
            panic!("valid drive start must decode");
        }
    }
}
