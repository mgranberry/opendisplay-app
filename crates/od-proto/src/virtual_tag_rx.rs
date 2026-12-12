//! Baseline virtual OpenDisplay tag receiver (mode 0, config read, and simulated refresh).

use crate::generated::wire_constants as wire;
use crate::virtual_tag::{StagedCommittedFrame, VirtualTagError, VirtualTagProfile};
use crate::wire::{WireReader, WireWriter};

const CMD_CONFIG_READ: u16 = wire::CMD_CONFIG_READ as u16;
const CMD_DIRECT_START: u16 = wire::CMD_DIRECT_WRITE_START as u16;
const CMD_DIRECT_DATA: u16 = wire::CMD_DIRECT_WRITE_DATA as u16;
const CMD_DIRECT_END: u16 = wire::CMD_DIRECT_WRITE_END as u16;
const CMD_REFRESH_SUCCESS: u16 = wire::CMD_LED_ACTIVATE as u16; // 0x0073

const STATUS_ACK: u8 = 0x00;
const STATUS_NACK: u8 = 0xff;
const MAX_CONFIG_READ_DATA: usize = (wire::MAX_RESPONSE_DATA_SIZE as usize) - 6;

/// Outcome of handling one incoming command on `BaselineVirtualTag`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxReply {
    Single { len: usize },
    EndWithRefresh { end_len: usize, refresh_len: usize },
}

/// Baseline mode-0 virtual tag receiver with independent staging and committed snapshots.
#[derive(Debug)]
pub struct BaselineVirtualTag<'a> {
    profile: VirtualTagProfile,
    exact_frame_bytes: usize,
    config_bytes: &'a [u8],
    staging: &'a mut [u8],
    committed: &'a mut [u8],
    staged_len: usize,
    committed_len: usize,
    in_upload: bool,
    state: StagedCommittedFrame,
}

impl<'a> BaselineVirtualTag<'a> {
    /// Creates a baseline receiver after validating `profile` and buffer sizes.
    pub fn new(
        profile: VirtualTagProfile,
        config_bytes: &'a [u8],
        staging: &'a mut [u8],
        committed: &'a mut [u8],
    ) -> Result<Self, VirtualTagError> {
        let exact_frame_bytes = profile.validate()?;
        if staging.len() < exact_frame_bytes
            || committed.len() < exact_frame_bytes
            || config_bytes.len() > profile.budget.max_config_bytes
        {
            return Err(VirtualTagError::ExceedsBudget);
        }
        let mut state = StagedCommittedFrame::new();
        state.set_committed_config_len(config_bytes.len(), &profile.budget)?;
        Ok(Self {
            profile,
            exact_frame_bytes,
            config_bytes,
            staging,
            committed,
            staged_len: 0,
            committed_len: 0,
            in_upload: false,
            state,
        })
    }

    pub const fn committed_snapshot(&self) -> &[u8] {
        self.committed.split_at(self.committed_len).0
    }

    pub const fn profile(&self) -> &VirtualTagProfile {
        &self.profile
    }

    /// Processes one command frame and writes the response into `out` (and `refresh_out` on END).
    pub fn handle_command(
        &mut self,
        cmd: &[u8],
        out: &mut [u8],
        refresh_out: &mut [u8],
    ) -> Result<RxReply, VirtualTagError> {
        let mut r = WireReader::new(cmd);
        let opcode = r.u16_be().map_err(|_| VirtualTagError::InvalidProfile)?;
        let payload = r.remaining();

        match opcode {
            CMD_CONFIG_READ => {
                let total = self.config_bytes.len();
                let data_len = total.min(MAX_CONFIG_READ_DATA);
                let needed = 6usize
                    .checked_add(data_len)
                    .ok_or(VirtualTagError::ExceedsBudget)?;
                let slot = out
                    .get_mut(..needed)
                    .ok_or(VirtualTagError::ExceedsBudget)?;
                let mut w = WireWriter::new(slot);
                w.u8(STATUS_ACK)
                    .map_err(|_| VirtualTagError::ExceedsBudget)?;
                w.u8(CMD_CONFIG_READ as u8)
                    .map_err(|_| VirtualTagError::ExceedsBudget)?;
                w.u16_le(0).map_err(|_| VirtualTagError::ExceedsBudget)?;
                w.u16_le(total as u16)
                    .map_err(|_| VirtualTagError::ExceedsBudget)?;
                w.write(&self.config_bytes[..data_len])
                    .map_err(|_| VirtualTagError::ExceedsBudget)?;
                Ok(RxReply::Single { len: needed })
            }
            CMD_DIRECT_START => {
                if !payload.is_empty() {
                    return write_status(out, STATUS_NACK, CMD_DIRECT_START as u8);
                }
                self.staged_len = 0;
                self.in_upload = true;
                let _ = self
                    .state
                    .begin_upload(self.exact_frame_bytes, &self.profile.budget);
                write_status(out, STATUS_ACK, CMD_DIRECT_START as u8)
            }
            CMD_DIRECT_DATA => {
                if !self.in_upload {
                    return write_status(out, STATUS_NACK, CMD_DIRECT_DATA as u8);
                }
                let Some(next_len) = self.staged_len.checked_add(payload.len()) else {
                    self.abort_upload();
                    return write_status(out, STATUS_NACK, CMD_DIRECT_DATA as u8);
                };
                if next_len > self.exact_frame_bytes {
                    self.abort_upload();
                    return write_status(out, STATUS_NACK, CMD_DIRECT_DATA as u8);
                }
                self.staging[self.staged_len..next_len].copy_from_slice(payload);
                self.staged_len = next_len;
                write_status(out, STATUS_ACK, CMD_DIRECT_DATA as u8)
            }
            CMD_DIRECT_END => {
                if !self.in_upload || self.staged_len != self.exact_frame_bytes {
                    self.abort_upload();
                    return write_status(out, STATUS_NACK, CMD_DIRECT_END as u8);
                }
                self.committed[..self.exact_frame_bytes]
                    .copy_from_slice(&self.staging[..self.exact_frame_bytes]);
                self.committed_len = self.exact_frame_bytes;
                self.in_upload = false;
                self.staged_len = 0;
                let _ = self.state.commit(None);

                let RxReply::Single { len: end_len } =
                    write_status(out, STATUS_ACK, CMD_DIRECT_END as u8)?
                else {
                    unreachable!();
                };
                let RxReply::Single { len: refresh_len } =
                    write_status(refresh_out, STATUS_ACK, CMD_REFRESH_SUCCESS as u8)?
                else {
                    unreachable!();
                };
                Ok(RxReply::EndWithRefresh {
                    end_len,
                    refresh_len,
                })
            }
            other => write_status(out, STATUS_NACK, other as u8),
        }
    }

    fn abort_upload(&mut self) {
        self.in_upload = false;
        self.staged_len = 0;
        self.state.abort();
    }
}

fn write_status(out: &mut [u8], status: u8, opcode_lo: u8) -> Result<RxReply, VirtualTagError> {
    let slot = out.get_mut(..2).ok_or(VirtualTagError::ExceedsBudget)?;
    slot[0] = status;
    slot[1] = opcode_lo;
    Ok(RxReply::Single { len: 2 })
}
