//! Transport-neutral OpenDisplay device control protocol helpers shared across
//! BLE (`od-device-ble`) and IP/Thread/Wi-Fi (`od-device-net`).
//!
//! Covers `CMD_READ_IDENT` (`0x0046`), `CMD_FIRMWARE_VERSION` (`0x0043`),
//! `CMD_CONFIG_READ` (`0x0040`), `CMD_CONFIG_WRITE`/`CMD_CONFIG_CHUNK`
//! (`0x0041`/`0x0042`), `CMD_READ_MSD` (`0x0045`), `CMD_POWER_OFF` (`0x000E`),
//! and `CMD_REBOOT` (`0x000F`).

use od_proto::config_read::{FIRST_DATA_LEN, NEXT_DATA_LEN};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::{DeviceIdentity, DisplayIdentity, FirmwareTarget, IdentityTail};
use od_proto::response::{ConfigReadChunk, EncodeError, ResponseEncoder};

use crate::storage::{ConfigWriteReassembler, ConfigWriteStep};
use crate::DisplayConfiguration;

pub const FW_VERSION_MAJOR: u8 = 3;
pub const FW_VERSION_MINOR: u8 = 0;
pub const FW_VERSION_SHA: &[u8] = b"rodie-0.1.0";

pub const MAX_PROBE_REPLY_LEN: usize = 128;
pub const MAX_CONFIG_CHUNK_FRAME_LEN: usize = 6 + NEXT_DATA_LEN;

/// Static device identity metadata used to encode `CMD_READ_IDENT` (`0x0046`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceIdentConfig {
    pub display: DisplayConfiguration,
    pub target: FirmwareTarget,
    pub panel_ic_type: u16,
    pub board: Option<&'static str>,
}

/// Encode `CMD_READ_IDENT` (`0x0046`) reply for the configured device.
pub fn encode_ident_reply(
    config: &DeviceIdentConfig,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let displays = [DisplayIdentity {
        panel_ic_type: config.panel_ic_type,
        pixel_width: config.display.width,
        pixel_height: config.display.height,
        color_scheme: config.display.color_scheme,
    }];
    let ident = DeviceIdentity::new(
        wire::OD_PROTOCOL_VERSION_MINOR as u8,
        config.target,
        &displays,
        Some(IdentityTail {
            flags: wire::OD_IDENT_FLAG_CONFIG_DRIVEN as u8,
            max_config: 4096,
            max_seq_steps: 255,
            escapes: (wire::OD_IDENT_ESC_WINDOW | wire::OD_IDENT_ESC_FILL) as u8,
            board: config.board,
            extra: &[],
        }),
    )
    .map_err(|_| EncodeError::InvalidParameter)?;
    ResponseEncoder::encode_read_ident(&ident, out)
}

/// Encode `CMD_READ_MSD` (`0x0045`) reply (`[0x00, 0x45, msd[14]]`).
pub fn encode_msd_reply(msd: &[u8; 14], out: &mut [u8]) -> Result<usize, EncodeError> {
    let slot = out.get_mut(..16).ok_or(EncodeError::BufferTooShort)?;
    slot[0] = wire::RESP_ACK as u8;
    slot[1] = wire::CMD_READ_MSD as u8;
    slot[2..16].copy_from_slice(msd);
    Ok(16)
}

/// Encode `CMD_FIRMWARE_VERSION` (`0x0043`) reply.
pub fn encode_fw_version_reply(out: &mut [u8]) -> Result<usize, EncodeError> {
    let needed = 5 + FW_VERSION_SHA.len();
    let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
    slot[0] = wire::RESP_ACK as u8;
    slot[1] = wire::CMD_FIRMWARE_VERSION as u8;
    slot[2] = FW_VERSION_MAJOR;
    slot[3] = FW_VERSION_MINOR;
    slot[4] = FW_VERSION_SHA.len() as u8;
    slot[5..needed].copy_from_slice(FW_VERSION_SHA);
    Ok(needed)
}

/// Number of `CMD_CONFIG_READ` (`0x0040`) chunks required for `blob_len`.
pub const fn config_read_chunk_count(blob_len: usize) -> u16 {
    if blob_len <= FIRST_DATA_LEN {
        return 1;
    }
    1 + (blob_len - FIRST_DATA_LEN).div_ceil(NEXT_DATA_LEN) as u16
}

/// Encode one `CMD_CONFIG_READ` (`0x0040`) chunk from `blob`.
pub fn encode_config_chunk(
    blob: &[u8],
    chunk_index: u16,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    if chunk_index == 0 {
        let total = u16::try_from(blob.len()).map_err(|_| EncodeError::InvalidParameter)?;
        let end = blob.len().min(FIRST_DATA_LEN);
        return ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 0,
                total_len: Some(total),
                data: &blob[..end],
            },
            out,
        );
    }
    let start = FIRST_DATA_LEN + usize::from(chunk_index - 1) * NEXT_DATA_LEN;
    if start >= blob.len() {
        return Err(EncodeError::InvalidParameter);
    }
    let end = (start + NEXT_DATA_LEN).min(blob.len());
    ResponseEncoder::encode_config_read_chunk(
        ConfigReadChunk {
            chunk_index,
            total_len: None,
            data: &blob[start..end],
        },
        out,
    )
}

/// Result of committing a new Flex configuration blob to persistent storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlCommitError {
    Busy,
    Failed,
}

/// Transport-neutral platform control hook shared by BLE, Thread, and Wi-Fi.
#[allow(async_fn_in_trait)]
pub trait DeviceControl {
    fn ident(&self) -> DeviceIdentConfig;
    fn current_config(&self) -> &[u8];
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError>;
    fn allow_write(&self) -> bool {
        true
    }
    fn clear_reboot_flag(&mut self) {}
    fn msd_payload(&self) -> Option<[u8; 14]> {
        None
    }
    fn temperature_c(&self) -> i8 {
        0x7f
    }
    fn power_off(&mut self) -> bool {
        false
    }
    fn reboot(&mut self) -> !;
}

/// Outcome of dispatching one control command frame via [`dispatch_control_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlDispatchOutcome {
    /// Not a control opcode; caller should dispatch to OTA/display handlers.
    Unhandled,
    /// Control command handled; keep the session open.
    Handled,
    /// Control command accepted `CMD_POWER_OFF`; caller should close the session.
    Close,
    /// Control command accepted `CMD_REBOOT` or committed config; caller should reboot.
    Reboot,
}

/// Single-source-of-truth dispatcher for transport-neutral control opcodes:
/// `CMD_READ_IDENT`, `CMD_FIRMWARE_VERSION`, `CMD_CONFIG_READ`, `CMD_CONFIG_WRITE`,
/// `CMD_CONFIG_CHUNK`, `CMD_READ_MSD`, `CMD_POWER_OFF`, and `CMD_REBOOT`.
pub async fn dispatch_control_frame<C, E, SendFn>(
    frame: &[u8],
    busy_for_config_write: bool,
    control: &mut C,
    config_writer: &mut ConfigWriteReassembler,
    config_scratch: &mut [u8],
    mut send_reply: SendFn,
) -> Result<ControlDispatchOutcome, E>
where
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
{
    if frame.len() < 2 || frame[0] != 0x00 {
        return Ok(ControlDispatchOutcome::Unhandled);
    }
    let cmd_lo = u32::from(frame[1]);

    if frame.len() == 2 && cmd_lo == wire::CMD_READ_IDENT {
        let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
        let send = match encode_ident_reply(&control.ident(), &mut reply_buf) {
            Ok(n) => &reply_buf[..n],
            Err(_) => &[wire::RESP_NACK as u8, frame[1]],
        };
        send_reply(send).await?;
        return Ok(ControlDispatchOutcome::Handled);
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_FIRMWARE_VERSION {
        let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
        let send = match encode_fw_version_reply(&mut reply_buf) {
            Ok(n) => &reply_buf[..n],
            Err(_) => &[wire::RESP_NACK as u8, frame[1]],
        };
        send_reply(send).await?;
        return Ok(ControlDispatchOutcome::Handled);
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_READ_MSD {
        let mut reply_buf = [0u8; 16];
        let send = match control.msd_payload() {
            Some(msd) => match encode_msd_reply(&msd, &mut reply_buf) {
                Ok(n) => &reply_buf[..n],
                Err(_) => &[wire::RESP_NACK as u8, frame[1]],
            },
            None => &[wire::RESP_NACK as u8, frame[1]],
        };
        send_reply(send).await?;
        return Ok(ControlDispatchOutcome::Handled);
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_CONFIG_READ {
        let blob = control.current_config();
        let chunks = config_read_chunk_count(blob.len());
        for idx in 0..chunks {
            let mut cbuf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
            let send = match encode_config_chunk(blob, idx, &mut cbuf) {
                Ok(n) => &cbuf[..n],
                Err(_) => &[wire::RESP_NACK as u8, frame[1]],
            };
            send_reply(send).await?;
        }
        control.clear_reboot_flag();
        return Ok(ControlDispatchOutcome::Handled);
    }
    if cmd_lo == wire::CMD_CONFIG_WRITE || cmd_lo == wire::CMD_CONFIG_CHUNK {
        let mut nack_buf = [wire::RESP_NACK as u8, frame[1], 0];
        let mut reboot = false;
        let send: &[u8] = if busy_for_config_write {
            nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_BUSY as u8;
            &nack_buf
        } else {
            match config_writer.push(frame, config_scratch) {
                ConfigWriteStep::PendingAck => &[wire::RESP_ACK as u8, frame[1]],
                ConfigWriteStep::Complete(blob) => {
                    if !control.allow_write() {
                        nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_FAILED as u8;
                        &nack_buf
                    } else {
                        match control.commit_config(blob).await {
                            Ok(()) => {
                                reboot = true;
                                &[wire::RESP_ACK as u8, frame[1]]
                            }
                            Err(ControlCommitError::Busy) => {
                                nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_BUSY as u8;
                                &nack_buf
                            }
                            Err(ControlCommitError::Failed) => {
                                nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_FAILED as u8;
                                &nack_buf
                            }
                        }
                    }
                }
                ConfigWriteStep::Nack(code) => {
                    nack_buf[2] = code;
                    &nack_buf
                }
            }
        };
        send_reply(send).await?;
        return Ok(if reboot {
            ControlDispatchOutcome::Reboot
        } else {
            ControlDispatchOutcome::Handled
        });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_POWER_OFF {
        let accepted = control.power_off();
        let reply = if accepted {
            [wire::RESP_ACK as u8, frame[1]]
        } else {
            [wire::RESP_NACK as u8, frame[1]]
        };
        send_reply(&reply).await?;
        return Ok(if accepted {
            ControlDispatchOutcome::Close
        } else {
            ControlDispatchOutcome::Handled
        });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_REBOOT {
        let ack = [wire::RESP_ACK as u8, frame[1]];
        send_reply(&ack).await?;
        return Ok(ControlDispatchOutcome::Reboot);
    }

    Ok(ControlDispatchOutcome::Unhandled)
}
