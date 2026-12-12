//! Extended virtual OpenDisplay tag receiver for compressed Pipe and partial updates.

use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::virtual_tag::{VirtualTagError, VirtualTagProfile};
use crate::virtual_tag_rx::RxReply;
use crate::wire::{WireReader, WireWriter};

const CMD_PIPE_START: u16 = wire::CMD_PIPE_WRITE_START as u16;
const CMD_PIPE_DATA: u16 = wire::CMD_PIPE_WRITE_DATA as u16;
const CMD_PIPE_END: u16 = wire::CMD_PIPE_WRITE_END as u16;
const CMD_REFRESH_SUCCESS: u16 = wire::CMD_LED_ACTIVATE as u16; // 0x0073

const ERR_BAD_HEADER: u8 = wire::OD_ERR_PIPE_START_BAD_HEADER as u8;
const ERR_UNKNOWN_FLAG: u8 = wire::OD_ERR_PIPE_START_UNKNOWN_FLAG as u8;
const ERR_SIZE_MISMATCH: u8 = wire::OD_ERR_PIPE_START_SIZE_MISMATCH as u8;
const ERR_ETAG_MISMATCH: u8 = wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8;
const ERR_PARTIAL_UNSUPPORTED: u8 = wire::OD_ERR_PIPE_START_PARTIAL_UNSUPPORTED as u8;
const ERR_RECT_INVALID: u8 = wire::OD_ERR_PIPE_START_RECT_INVALID as u8;

const FLAG_COMPRESSED: u8 = wire::PIPE_FLAG_COMPRESSED as u8;
const FLAG_PARTIAL: u8 = wire::PIPE_FLAG_PARTIAL as u8;
const PIPE_VER: u8 = wire::PIPE_VERSION as u8;
const PIPE_MAX_FRAME: u16 = wire::PIPE_MAX_FRAME as u16;
const MAX_WINDOW: u8 = wire::PIPE_ACK_MASK_BITS as u8;

const RESP_FLAG_SELECTIVE_REPEAT: u8 = 0x01;
const RESP_FLAG_PARTIAL_ACCEPTED: u8 = 0x02;
const STATUS_ACK: u8 = 0x00;
const STATUS_NACK: u8 = 0xff;
const ADLER_MOD: u32 = 65521;
const ZLIB_CM_DEFLATE: u8 = 8;

/// Errors from the bounded pure-Rust zlib/DEFLATE inflate path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateError {
    InvalidHeader,
    UnsupportedBlock,
    MalformedBlock,
    OutputOverflow,
    LengthMismatch,
    AdlerMismatch,
}

/// Independent bounded pure-Rust zlib stored-block inflate with header, length, and Adler-32 checks.
pub fn inflate_zlib_stored(
    input: &[u8],
    out: &mut [u8],
    expected_len: usize,
) -> Result<usize, InflateError> {
    if input.len() < 6 {
        return Err(InflateError::InvalidHeader);
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0f) != ZLIB_CM_DEFLATE
        || (cmf >> 4) > 7
        || (flg & 0x20) != 0
        || !((u16::from(cmf) * 256 + u16::from(flg)).is_multiple_of(31))
    {
        return Err(InflateError::InvalidHeader);
    }

    let mut pos = 2usize;
    let mut out_pos = 0usize;
    let body_end = input.len() - 4;
    let mut bfinal = false;

    while !bfinal {
        if pos >= body_end {
            return Err(InflateError::MalformedBlock);
        }
        let header = input[pos];
        pos += 1;
        bfinal = (header & 0x01) != 0;
        let btype = (header >> 1) & 0x03;
        if btype != 0 {
            return Err(InflateError::UnsupportedBlock);
        }
        if pos + 4 > body_end {
            return Err(InflateError::MalformedBlock);
        }
        let len = u16::from_le_bytes([input[pos], input[pos + 1]]);
        let nlen = u16::from_le_bytes([input[pos + 2], input[pos + 3]]);
        pos += 4;
        if len != !nlen {
            return Err(InflateError::MalformedBlock);
        }
        let len_usize = usize::from(len);
        if pos.checked_add(len_usize).is_none_or(|e| e > body_end) {
            return Err(InflateError::MalformedBlock);
        }
        let next_out = out_pos
            .checked_add(len_usize)
            .ok_or(InflateError::OutputOverflow)?;
        if next_out > out.len() || next_out > expected_len {
            return Err(InflateError::OutputOverflow);
        }
        out[out_pos..next_out].copy_from_slice(&input[pos..pos + len_usize]);
        pos += len_usize;
        out_pos = next_out;
    }

    if pos != body_end || out_pos != expected_len {
        return Err(InflateError::LengthMismatch);
    }

    let expected_adler = u32::from_be_bytes([
        input[body_end],
        input[body_end + 1],
        input[body_end + 2],
        input[body_end + 3],
    ]);
    let actual_adler = adler32(&out[..out_pos]);
    if actual_adler != expected_adler {
        return Err(InflateError::AdlerMismatch);
    }
    Ok(out_pos)
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % ADLER_MOD;
        s2 = (s2 + s1) % ADLER_MOD;
    }
    (s2 << 16) | s1
}

/// Extended virtual tag receiver supporting compressed Pipe and partial updates.
#[derive(Debug)]
pub struct PipeVirtualTag<'a> {
    profile: VirtualTagProfile,
    exact_frame_bytes: usize,
    encoded_staging: &'a mut [u8],
    inflated_staging: &'a mut [u8],
    committed: &'a mut [u8],
    committed_etag: Option<u32>,
    in_upload: bool,
    is_compressed: bool,
    partial_rect: Option<PartialRect>,
    expected_total_size: usize,
    encoded_len: usize,
    highest_seen: u8,
    has_seen_any: bool,
    ack_mask: u32,
}

impl<'a> PipeVirtualTag<'a> {
    pub fn new(
        profile: VirtualTagProfile,
        encoded_staging: &'a mut [u8],
        inflated_staging: &'a mut [u8],
        committed: &'a mut [u8],
    ) -> Result<Self, VirtualTagError> {
        let exact_frame_bytes = profile.validate()?;
        if !profile.supports_pipe
            || encoded_staging.len() < profile.budget.max_encoded_input
            || inflated_staging.len() < exact_frame_bytes
            || committed.len() < exact_frame_bytes
        {
            return Err(VirtualTagError::ExceedsBudget);
        }
        Ok(Self {
            profile,
            exact_frame_bytes,
            encoded_staging,
            inflated_staging,
            committed,
            committed_etag: None,
            in_upload: false,
            is_compressed: false,
            partial_rect: None,
            expected_total_size: 0,
            encoded_len: 0,
            highest_seen: 0,
            has_seen_any: false,
            ack_mask: 0,
        })
    }

    pub const fn committed_snapshot(&self) -> &[u8] {
        self.committed.split_at(self.exact_frame_bytes).0
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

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
            CMD_PIPE_START => self.handle_start(payload, out),
            CMD_PIPE_DATA => self.handle_data(payload, out),
            CMD_PIPE_END => self.handle_end(payload, out, refresh_out),
            other => write_nack2(out, other as u8),
        }
    }

    fn handle_start(&mut self, payload: &[u8], out: &mut [u8]) -> Result<RxReply, VirtualTagError> {
        let mut r = WireReader::new(payload);
        let Ok(ver) = r.u8() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        let Ok(flags) = r.u8() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        let Ok(req_window) = r.u8() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        let Ok(req_ack_every) = r.u8() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        let Ok(client_max_frame) = r.u16_le() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        let Ok(total_size) = r.u32_le() else {
            return write_start_nack(out, ERR_BAD_HEADER);
        };
        if ver != PIPE_VER {
            return write_start_nack(out, ERR_BAD_HEADER);
        }
        if (flags & !(FLAG_COMPRESSED | FLAG_PARTIAL)) != 0 {
            return write_start_nack(out, ERR_UNKNOWN_FLAG);
        }

        let is_partial = (flags & FLAG_PARTIAL) != 0;
        let rect = if is_partial {
            if !self.profile.supports_partial {
                return write_start_nack(out, ERR_PARTIAL_UNSUPPORTED);
            }
            let Ok(old_etag) = r.u32_le() else {
                return write_start_nack(out, ERR_BAD_HEADER);
            };
            let Ok(x) = r.u16_le() else {
                return write_start_nack(out, ERR_BAD_HEADER);
            };
            let Ok(y) = r.u16_le() else {
                return write_start_nack(out, ERR_BAD_HEADER);
            };
            let Ok(w) = r.u16_le() else {
                return write_start_nack(out, ERR_BAD_HEADER);
            };
            let Ok(h) = r.u16_le() else {
                return write_start_nack(out, ERR_BAD_HEADER);
            };
            if old_etag == 0 || Some(old_etag) != self.committed_etag {
                return write_start_nack(out, ERR_ETAG_MISMATCH);
            }
            let rect = PartialRect { x, y, w, h };
            if rect
                .validate(self.profile.layout.width, self.profile.layout.height, false)
                .is_err()
            {
                return write_start_nack(out, ERR_RECT_INVALID);
            }
            Some(rect)
        } else {
            None
        };

        if !r.remaining().is_empty() {
            return write_start_nack(out, ERR_BAD_HEADER);
        }
        if usize::try_from(total_size).map_or(true, |s| {
            s == 0
                || s > self.profile.budget.max_inflated_bytes
                || (!is_partial && s != self.exact_frame_bytes)
        }) {
            return write_start_nack(out, ERR_SIZE_MISMATCH);
        }

        let eff_window = req_window.clamp(1, MAX_WINDOW);
        let eff_ack = req_ack_every.clamp(1, eff_window);
        let eff_frame = client_max_frame.min(PIPE_MAX_FRAME);
        let resp_flags = RESP_FLAG_SELECTIVE_REPEAT
            | if is_partial {
                RESP_FLAG_PARTIAL_ACCEPTED
            } else {
                0
            };

        self.in_upload = true;
        self.is_compressed = (flags & FLAG_COMPRESSED) != 0;
        self.partial_rect = rect;
        self.expected_total_size = total_size as usize;
        self.encoded_len = 0;
        self.highest_seen = 0;
        self.has_seen_any = false;
        self.ack_mask = 0;

        let slot = out.get_mut(..8).ok_or(VirtualTagError::ExceedsBudget)?;
        let mut w = WireWriter::new(slot);
        w.u8(STATUS_ACK)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(CMD_PIPE_START as u8)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(PIPE_VER).map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(eff_window)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(eff_ack).map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u16_le(eff_frame)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(resp_flags)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        Ok(RxReply::Single { len: 8 })
    }

    fn handle_data(&mut self, payload: &[u8], out: &mut [u8]) -> Result<RxReply, VirtualTagError> {
        if !self.in_upload || payload.is_empty() {
            return write_nack2(out, CMD_PIPE_DATA as u8);
        }
        let seq = payload[0];
        let data = &payload[1..];
        let Some(next_len) = self.encoded_len.checked_add(data.len()) else {
            self.in_upload = false;
            return write_nack2(out, CMD_PIPE_DATA as u8);
        };
        if next_len > self.profile.budget.max_encoded_input {
            self.in_upload = false;
            return write_nack2(out, CMD_PIPE_DATA as u8);
        }
        self.encoded_staging[self.encoded_len..next_len].copy_from_slice(data);
        self.encoded_len = next_len;

        if !self.has_seen_any {
            self.highest_seen = seq;
            self.has_seen_any = true;
            self.ack_mask = 0;
        } else {
            let diff = seq.wrapping_sub(self.highest_seen);
            if diff > 0 && diff < 32 {
                self.ack_mask = (self.ack_mask << diff) | (1 << (diff - 1));
                self.highest_seen = seq;
            }
        }

        let slot = out.get_mut(..7).ok_or(VirtualTagError::ExceedsBudget)?;
        let mut w = WireWriter::new(slot);
        w.u8(STATUS_ACK)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(CMD_PIPE_DATA as u8)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u8(self.highest_seen)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        w.u32_le(self.ack_mask)
            .map_err(|_| VirtualTagError::ExceedsBudget)?;
        Ok(RxReply::Single { len: 7 })
    }

    fn handle_end(
        &mut self,
        payload: &[u8],
        out: &mut [u8],
        refresh_out: &mut [u8],
    ) -> Result<RxReply, VirtualTagError> {
        if !self.in_upload || payload.is_empty() {
            self.in_upload = false;
            return write_nack2(out, CMD_PIPE_END as u8);
        }
        let new_etag = if payload.len() >= 5 {
            Some(u32::from_be_bytes([
                payload[1], payload[2], payload[3], payload[4],
            ]))
        } else {
            None
        };

        let decoded_len = if self.is_compressed {
            match inflate_zlib_stored(
                &self.encoded_staging[..self.encoded_len],
                self.inflated_staging,
                self.expected_total_size,
            ) {
                Ok(n) => n,
                Err(_) => {
                    self.in_upload = false;
                    return write_nack2(out, CMD_PIPE_END as u8);
                }
            }
        } else {
            if self.encoded_len != self.expected_total_size {
                self.in_upload = false;
                return write_nack2(out, CMD_PIPE_END as u8);
            }
            self.inflated_staging[..self.encoded_len]
                .copy_from_slice(&self.encoded_staging[..self.encoded_len]);
            self.encoded_len
        };

        if let Some(rect) = self.partial_rect {
            // Preserve pixels outside the committed rectangle (1bpp byte-aligned row slice).
            let stride = usize::from(self.profile.layout.width) / 8;
            let row_bytes = usize::from(rect.w) / 8;
            let x_byte = usize::from(rect.x) / 8;
            let mut src_off = 0usize;
            for row in 0..usize::from(rect.h) {
                let dst_off = (usize::from(rect.y) + row) * stride + x_byte;
                if src_off + row_bytes <= decoded_len
                    && dst_off + row_bytes <= self.exact_frame_bytes
                {
                    self.committed[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&self.inflated_staging[src_off..src_off + row_bytes]);
                }
                src_off += row_bytes;
            }
        } else {
            self.committed[..self.exact_frame_bytes]
                .copy_from_slice(&self.inflated_staging[..self.exact_frame_bytes]);
        }

        if let Some(etag) = new_etag.filter(|&e| e != 0) {
            self.committed_etag = Some(etag);
        }
        self.in_upload = false;

        let slot = out.get_mut(..2).ok_or(VirtualTagError::ExceedsBudget)?;
        slot[0] = STATUS_ACK;
        slot[1] = CMD_PIPE_END as u8;
        let rslot = refresh_out
            .get_mut(..2)
            .ok_or(VirtualTagError::ExceedsBudget)?;
        rslot[0] = STATUS_ACK;
        rslot[1] = CMD_REFRESH_SUCCESS as u8;
        Ok(RxReply::EndWithRefresh {
            end_len: 2,
            refresh_len: 2,
        })
    }
}

fn write_start_nack(out: &mut [u8], err_code: u8) -> Result<RxReply, VirtualTagError> {
    let slot = out.get_mut(..4).ok_or(VirtualTagError::ExceedsBudget)?;
    slot[0] = STATUS_NACK;
    slot[1] = CMD_PIPE_START as u8;
    slot[2] = err_code;
    slot[3] = 0x00;
    Ok(RxReply::Single { len: 4 })
}

fn write_nack2(out: &mut [u8], opcode_lo: u8) -> Result<RxReply, VirtualTagError> {
    let slot = out.get_mut(..2).ok_or(VirtualTagError::ExceedsBudget)?;
    slot[0] = STATUS_NACK;
    slot[1] = opcode_lo;
    Ok(RxReply::Single { len: 2 })
}
