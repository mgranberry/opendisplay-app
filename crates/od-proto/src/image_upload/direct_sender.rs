//! Borrow-free, clockless `no_std` Direct (`0x0070`..`0x0072` & `0x0076`) sender
//! composing directly with [`DirectTransfer`] (`OD-114`).

use core::num::NonZeroU32;

use crate::direct::{
    validate_drive_acceptance, DirectError, DirectEvent, DirectRefreshMode, DirectSecurity,
    DirectTransfer, DriveDelivery, DriveEncoding, DriveRegion, DriveRequest, PartialNack,
    PartialStartConfig, WaveformSource, PARTIAL_FLAG_COMPRESSED,
};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::pipe_sender::{PullChunk, TxId};
use crate::upload_policy::{UpdateKind, UploadEncoding};

use super::source::UploadSource;
use super::{
    ImageUploadContext, ImageUploadError, PhaseTimerEffect, PlannedOperation, UploadProgress,
    UploadProgressUnits, UploadSourceError, UploadWait, DIRECT_BARE_START_WIRE_LEN,
    DIRECT_COMPRESSED_START_WIRE_LEN, DIRECT_END_ETAG_WIRE_LEN, DIRECT_END_WIRE_LEN,
    DIRECT_OPCODE_WIRE_LEN, DIRECT_PARTIAL_START_WIRE_LEN,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectTxKind {
    Start,
    Data,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectLifecycle {
    NeedStart,
    WaitStartAck,
    NeedRawRestart,
    StreamingData { awaiting_data_ack: bool },
    WaitEndAck,
    WaitRefresh,
    DrainingComplete { etag: Option<u32> },
}

pub(super) enum DirectPollResult {
    Transmit {
        tx_id: TxId,
        len: usize,
        progress: Option<UploadProgress>,
    },
    Wait(UploadWait),
    Complete {
        etag: Option<u32>,
    },
}

pub(super) enum DirectNotifyResult {
    Progress {
        phase: PhaseTimerEffect,
        progress: UploadProgress,
    },
    Completed {
        etag: Option<u32>,
    },
}

#[derive(Debug)]
pub(super) struct DirectSender {
    transfer: DirectTransfer,
    lifecycle: DirectLifecycle,
    encoding: UploadEncoding,
    refresh_mode: DirectRefreshMode,
    drive_mode: Option<u8>,
    drive_expected_passes: u8,
    drive_mode_supports_rect: bool,
    partial_rect: Option<PartialRect>,
    old_etag: Option<u32>,
    proposed_etag: Option<u32>,
    uncompressed_size: u32,
    max_payload: usize,
    max_data_chunk: usize,
    pending_tx: Option<(TxId, DirectTxKind)>,
    next_tx_id: u32,
    bytes_sent: u32,
    bytes_acked: u32,
    last_chunk_len: u32,
    input_eof: bool,
    compression_downgraded: bool,
}

impl DirectSender {
    pub(super) fn new(op: PlannedOperation, ctx: &ImageUploadContext) -> Self {
        let refresh_mode = match op.plan.refresh_mode {
            UpdateKind::Full => DirectRefreshMode::Full,
            UpdateKind::Fast => DirectRefreshMode::Fast,
            UpdateKind::Partial => DirectRefreshMode::Partial,
        };
        let security: DirectSecurity = ctx.security;
        let max_data_chunk = ctx
            .max_payload
            .saturating_sub(DIRECT_OPCODE_WIRE_LEN)
            .min(security.max_data_payload())
            .max(1);
        let proposed_etag = if op.plan.can_commit_etag {
            op.proposed_etag
        } else {
            None
        };
        Self {
            transfer: DirectTransfer::new(),
            lifecycle: DirectLifecycle::NeedStart,
            encoding: op.plan.encoding,
            refresh_mode,
            drive_mode: op.drive_mode,
            drive_expected_passes: ctx.drive_expected_passes.max(1),
            drive_mode_supports_rect: ctx.drive_mode_supports_rect,
            partial_rect: op.plan.partial_rect,
            old_etag: op.plan.old_etag,
            proposed_etag,
            uncompressed_size: op.uncompressed_size,
            max_payload: ctx.max_payload,
            max_data_chunk,
            pending_tx: None,
            next_tx_id: 1,
            bytes_sent: 0,
            bytes_acked: 0,
            last_chunk_len: 0,
            input_eof: false,
            compression_downgraded: false,
        }
    }

    pub(super) const fn in_flight_writes(&self) -> usize {
        if self.pending_tx.is_some() {
            1
        } else {
            0
        }
    }

    pub(super) const fn encoding(&self) -> UploadEncoding {
        self.encoding
    }

    pub(super) const fn is_partial(&self) -> bool {
        self.partial_rect.is_some() && self.drive_mode.is_none()
    }

    pub(super) const fn compression_downgraded(&self) -> bool {
        self.compression_downgraded
    }

    pub(super) fn matches_pending_tx(&self, id: TxId) -> bool {
        self.pending_tx.map(|(active, _)| active) == Some(id)
    }

    pub(super) const fn is_control_gate_active(&self) -> bool {
        matches!(
            self.pending_tx,
            Some((_, DirectTxKind::Start | DirectTxKind::End))
        ) || matches!(self.lifecycle, DirectLifecycle::NeedRawRestart)
    }

    pub(super) const fn is_awaiting_refresh(&self) -> bool {
        matches!(self.lifecycle, DirectLifecycle::WaitRefresh)
    }

    pub(super) const fn is_draining_complete(&self) -> bool {
        matches!(self.lifecycle, DirectLifecycle::DrainingComplete { .. })
    }

    pub(super) const fn is_outcome_uncertain(&self) -> bool {
        matches!(
            self.lifecycle,
            DirectLifecycle::WaitEndAck
                | DirectLifecycle::WaitRefresh
                | DirectLifecycle::DrainingComplete { .. }
        )
    }

    fn peek_next_tx_id<E>(&self) -> Result<TxId, ImageUploadError<E>> {
        if self.next_tx_id == 0 || self.next_tx_id == u32::MAX {
            return Err(ImageUploadError::TxIdExhausted);
        }
        NonZeroU32::new(self.next_tx_id)
            .map(TxId::from_nonzero)
            .ok_or(ImageUploadError::TxIdExhausted)
    }

    fn reserve_tx_id(&mut self, tx_id: TxId, kind: DirectTxKind) {
        self.pending_tx = Some((tx_id, kind));
        self.next_tx_id = tx_id.raw().saturating_add(1);
    }

    fn progress_snapshot<S: UploadSource>(&self, source: &S) -> UploadProgress {
        let total = source.declared_len(self.encoding).or({
            if self.encoding == UploadEncoding::Uncompressed {
                Some(self.uncompressed_size)
            } else if self.input_eof {
                Some(self.bytes_sent)
            } else {
                None
            }
        });
        UploadProgress {
            sent: self.bytes_sent,
            acknowledged: self.bytes_acked,
            total,
            units: UploadProgressUnits::Bytes,
            retries: 0,
            awaiting_refresh: matches!(
                self.lifecycle,
                DirectLifecycle::WaitRefresh | DirectLifecycle::DrainingComplete { .. }
            ),
            compression_downgraded: self.compression_downgraded,
        }
    }

    fn encode_start_frame<E>(&mut self, out: &mut [u8]) -> Result<usize, ImageUploadError<E>> {
        if let Some(mode) = self.drive_mode {
            return self.encode_drive_start_frame(mode, out);
        }
        self.encode_direct_or_partial_start(out)
    }

    fn encode_drive_start_frame<E>(
        &mut self,
        mode: u8,
        out: &mut [u8],
    ) -> Result<usize, ImageUploadError<E>> {
        let prior_claim = self.old_etag.and_then(NonZeroU32::new);
        let region = match (self.drive_mode_supports_rect, self.partial_rect) {
            (true, Some(rect)) => {
                let Some(prior_claim) = prior_claim else {
                    return Err(ImageUploadError::Direct(DirectError::InvalidDriveArgs));
                };
                DriveRegion::Rectangle { prior_claim, rect }
            }
            _ => DriveRegion::Full { prior_claim },
        };
        let encoding = match (self.encoding, NonZeroU32::new(self.uncompressed_size)) {
            (UploadEncoding::Compressed, Some(uncompressed_size)) => {
                DriveEncoding::Zlib { uncompressed_size }
            }
            (UploadEncoding::Compressed, None) => {
                return Err(ImageUploadError::Direct(DirectError::InvalidSize));
            }
            (UploadEncoding::Uncompressed, _) => DriveEncoding::Raw,
        };
        let req = DriveRequest {
            mode,
            refresh: self.refresh_mode,
            region,
            encoding,
            delivery: DriveDelivery::Direct,
            waveform: WaveformSource::Configured,
        };
        let cfg = req
            .to_config()
            .map_err(|_| ImageUploadError::Direct(DirectError::InvalidDriveArgs))?;
        let required = DIRECT_OPCODE_WIRE_LEN.saturating_add(cfg.header_len());
        if required > self.max_payload {
            return Err(ImageUploadError::Direct(DirectError::StartTooLarge));
        }
        if out.len() < required {
            return Err(ImageUploadError::OutputTooSmall);
        }
        self.transfer
            .start_drive(cfg, &[], out)
            .map_err(ImageUploadError::Direct)
    }

    fn encode_direct_or_partial_start<E>(
        &mut self,
        out: &mut [u8],
    ) -> Result<usize, ImageUploadError<E>> {
        let required = if self.partial_rect.is_some() {
            DIRECT_PARTIAL_START_WIRE_LEN
        } else if self.encoding == UploadEncoding::Compressed {
            DIRECT_COMPRESSED_START_WIRE_LEN
        } else {
            DIRECT_BARE_START_WIRE_LEN
        };
        if required > self.max_payload {
            return Err(ImageUploadError::Direct(DirectError::StartTooLarge));
        }
        if out.len() < required {
            return Err(ImageUploadError::OutputTooSmall);
        }
        if let Some(rect) = self.partial_rect {
            let flags = if self.encoding == UploadEncoding::Compressed {
                PARTIAL_FLAG_COMPRESSED
            } else {
                0
            };
            return self
                .transfer
                .start_partial(
                    PartialStartConfig {
                        flags,
                        old_etag: self.old_etag.unwrap_or(0),
                        new_etag: self.proposed_etag.unwrap_or(0),
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                        is_1bpp: true,
                    },
                    &[],
                    out,
                )
                .map_err(ImageUploadError::Direct);
        }
        let expected_size =
            (self.encoding == UploadEncoding::Compressed).then_some(self.uncompressed_size);
        self.transfer
            .start_direct(expected_size, &[], out)
            .map_err(ImageUploadError::Direct)
    }

    pub(super) fn poll_transmit<S: UploadSource>(
        &mut self,
        source: &mut S,
        out: &mut [u8],
    ) -> Result<DirectPollResult, ImageUploadError<S::Error>> {
        if let DirectLifecycle::DrainingComplete { etag } = self.lifecycle {
            if self.pending_tx.is_none() {
                return Ok(DirectPollResult::Complete { etag });
            }
            return Ok(DirectPollResult::Wait(UploadWait::AwaitingWriteDrain));
        }
        if self.pending_tx.is_some() {
            return Ok(DirectPollResult::Wait(UploadWait::WriteCreditsFull));
        }

        match self.lifecycle {
            DirectLifecycle::NeedStart | DirectLifecycle::NeedRawRestart => {
                self.poll_start_frame(out)
            }
            DirectLifecycle::WaitStartAck => {
                Ok(DirectPollResult::Wait(UploadWait::AwaitingStartAck))
            }
            DirectLifecycle::StreamingData {
                awaiting_data_ack: true,
            } => Ok(DirectPollResult::Wait(UploadWait::AwaitingDataAck)),
            DirectLifecycle::StreamingData {
                awaiting_data_ack: false,
            } => {
                if !self.input_eof {
                    if let Some(result) = self.poll_data_chunk(source, out)? {
                        return Ok(result);
                    }
                }
                self.poll_end_frame(out)
            }
            DirectLifecycle::WaitEndAck => Ok(DirectPollResult::Wait(UploadWait::AwaitingEndAck)),
            DirectLifecycle::WaitRefresh => Ok(DirectPollResult::Wait(UploadWait::AwaitingRefresh)),
            DirectLifecycle::DrainingComplete { .. } => {
                Ok(DirectPollResult::Wait(UploadWait::AwaitingWriteDrain))
            }
        }
    }

    fn poll_start_frame<E>(
        &mut self,
        out: &mut [u8],
    ) -> Result<DirectPollResult, ImageUploadError<E>> {
        let tx_id = self.peek_next_tx_id()?;
        if self.lifecycle == DirectLifecycle::NeedRawRestart {
            self.transfer = DirectTransfer::new();
        }
        let len = self.encode_start_frame(out)?;
        self.reserve_tx_id(tx_id, DirectTxKind::Start);
        self.lifecycle = DirectLifecycle::WaitStartAck;
        Ok(DirectPollResult::Transmit {
            tx_id,
            len,
            progress: None,
        })
    }

    fn poll_data_chunk<S: UploadSource>(
        &mut self,
        source: &mut S,
        out: &mut [u8],
    ) -> Result<Option<DirectPollResult>, ImageUploadError<S::Error>> {
        if out.len() <= DIRECT_OPCODE_WIRE_LEN {
            return Err(ImageUploadError::OutputTooSmall);
        }
        let tx_id = self.peek_next_tx_id()?;
        let avail_payload = out
            .len()
            .saturating_sub(DIRECT_OPCODE_WIRE_LEN)
            .min(self.max_data_chunk);
        if let Some(total_declared) = source.declared_len(self.encoding) {
            let rem = total_declared.saturating_sub(self.bytes_sent) as usize;
            let expected_chunk = rem.min(self.max_data_chunk);
            if rem > 0 && out.len() < DIRECT_OPCODE_WIRE_LEN + expected_chunk {
                return Err(ImageUploadError::OutputTooSmall);
            }
        }
        let pulled = source
            .pull_direct_chunk(avail_payload, &mut out[DIRECT_OPCODE_WIRE_LEN..])
            .map_err(ImageUploadError::Source)?;
        let PullChunk::Chunk { len, final_chunk } = pulled else {
            return match pulled {
                PullChunk::Pending => Ok(Some(DirectPollResult::Wait(UploadWait::AwaitingInput))),
                PullChunk::Eof => {
                    self.input_eof = true;
                    Ok(None)
                }
                PullChunk::Chunk { .. } => unreachable!(),
            };
        };
        if len == 0 || len > self.max_data_chunk {
            return Err(ImageUploadError::InvalidSourceChunk);
        }
        let Ok(len_u32) = u32::try_from(len) else {
            return Err(ImageUploadError::InvalidSourceChunk);
        };
        let Some(new_sent) = self.bytes_sent.checked_add(len_u32) else {
            return Err(ImageUploadError::RawSizeMismatch {
                expected: self.uncompressed_size,
                actual: u32::MAX,
            });
        };
        if self.encoding == UploadEncoding::Uncompressed && new_sent > self.uncompressed_size {
            return Err(ImageUploadError::RawSizeMismatch {
                expected: self.uncompressed_size,
                actual: new_sent,
            });
        }
        let cmd_bytes = (wire::CMD_DIRECT_WRITE_DATA as u16).to_be_bytes();
        out[0] = cmd_bytes[0];
        out[1] = cmd_bytes[1];
        self.bytes_sent = new_sent;
        self.last_chunk_len = len_u32;
        if final_chunk {
            self.input_eof = true;
        }
        self.lifecycle = DirectLifecycle::StreamingData {
            awaiting_data_ack: true,
        };
        self.reserve_tx_id(tx_id, DirectTxKind::Data);
        Ok(Some(DirectPollResult::Transmit {
            tx_id,
            len: DIRECT_OPCODE_WIRE_LEN + len,
            progress: Some(self.progress_snapshot(source)),
        }))
    }

    fn poll_end_frame<E>(
        &mut self,
        out: &mut [u8],
    ) -> Result<DirectPollResult, ImageUploadError<E>> {
        if self.encoding == UploadEncoding::Uncompressed
            && self.bytes_sent != self.uncompressed_size
        {
            return Err(ImageUploadError::RawSizeMismatch {
                expected: self.uncompressed_size,
                actual: self.bytes_sent,
            });
        }
        if self.bytes_sent == 0 {
            return Err(ImageUploadError::RawSizeMismatch {
                expected: self.uncompressed_size,
                actual: 0,
            });
        }
        let needed_end = if self.proposed_etag.is_some() {
            DIRECT_END_ETAG_WIRE_LEN
        } else {
            DIRECT_END_WIRE_LEN
        };
        if needed_end > self.max_payload {
            return Err(ImageUploadError::Direct(DirectError::DataTooLarge));
        }
        if out.len() < needed_end {
            return Err(ImageUploadError::OutputTooSmall);
        }
        let tx_id = self.peek_next_tx_id()?;
        let len = self
            .transfer
            .encode_end(self.refresh_mode, self.proposed_etag, out)
            .map_err(ImageUploadError::Direct)?;
        self.lifecycle = DirectLifecycle::WaitEndAck;
        self.reserve_tx_id(tx_id, DirectTxKind::End);
        Ok(DirectPollResult::Transmit {
            tx_id,
            len,
            progress: None,
        })
    }

    pub(super) fn on_write_completed(&mut self, tx_id: TxId) -> (bool, Option<Option<u32>>) {
        if !self.matches_pending_tx(tx_id) {
            return (false, None);
        }
        self.pending_tx = None;
        if let DirectLifecycle::DrainingComplete { etag } = self.lifecycle {
            return (true, Some(etag));
        }
        (true, None)
    }

    pub(super) fn on_notification<S: UploadSource>(
        &mut self,
        frame: &[u8],
        source: &mut S,
        control_epoch: &mut crate::obligations::TransferGen,
    ) -> Result<DirectNotifyResult, ImageUploadError<S::Error>> {
        let handle_res = self.transfer.handle_frame(frame);
        let is_partial_compressed_refusal = self.partial_rect.is_some()
            && self.encoding == UploadEncoding::Compressed
            && !self.compression_downgraded
            && matches!(self.lifecycle, DirectLifecycle::WaitStartAck)
            && handle_res == Err(DirectError::PartialRejected(PartialNack::Flags));

        if is_partial_compressed_refusal || handle_res == Ok(DirectEvent::CompressionRefused) {
            return self.handle_compression_refusal(source, control_epoch);
        }

        let ev = handle_res.map_err(ImageUploadError::Direct)?;
        match ev {
            DirectEvent::Started => {
                if self.drive_mode.is_some() {
                    return Err(ImageUploadError::Direct(DirectError::UnexpectedResponse));
                }
                self.lifecycle = DirectLifecycle::StreamingData {
                    awaiting_data_ack: false,
                };
                Ok(DirectNotifyResult::Progress {
                    phase: PhaseTimerEffect::RenewInactivity,
                    progress: self.progress_snapshot(source),
                })
            }
            DirectEvent::DriveStartAccepted(ack) => {
                let Some(planned_mode) = self.drive_mode else {
                    return Err(ImageUploadError::Direct(DirectError::UnexpectedResponse));
                };
                let _accepted =
                    validate_drive_acceptance(planned_mode, self.drive_expected_passes, ack)
                        .map_err(|mismatch| {
                            ImageUploadError::Direct(DirectError::DriveAcceptanceMismatch(mismatch))
                        })?;
                self.lifecycle = DirectLifecycle::StreamingData {
                    awaiting_data_ack: false,
                };
                Ok(DirectNotifyResult::Progress {
                    phase: PhaseTimerEffect::RenewInactivity,
                    progress: self.progress_snapshot(source),
                })
            }
            DirectEvent::DataAcked => {
                let DirectLifecycle::StreamingData {
                    awaiting_data_ack: true,
                } = self.lifecycle
                else {
                    return Err(ImageUploadError::Direct(DirectError::WrongPhase));
                };
                self.bytes_acked = self.bytes_acked.saturating_add(self.last_chunk_len);
                self.last_chunk_len = 0;
                self.lifecycle = DirectLifecycle::StreamingData {
                    awaiting_data_ack: false,
                };
                Ok(DirectNotifyResult::Progress {
                    phase: PhaseTimerEffect::RenewInactivity,
                    progress: self.progress_snapshot(source),
                })
            }
            DirectEvent::EndAcked => {
                self.lifecycle = DirectLifecycle::WaitRefresh;
                Ok(DirectNotifyResult::Progress {
                    phase: PhaseTimerEffect::EnterRefresh,
                    progress: self.progress_snapshot(source),
                })
            }
            DirectEvent::Complete { new_etag } => {
                self.lifecycle = DirectLifecycle::DrainingComplete { etag: new_etag };
                if self.pending_tx.is_none() {
                    Ok(DirectNotifyResult::Completed { etag: new_etag })
                } else {
                    Ok(DirectNotifyResult::Progress {
                        phase: PhaseTimerEffect::Unchanged,
                        progress: self.progress_snapshot(source),
                    })
                }
            }
            DirectEvent::CompressionRefused => unreachable!("handled above"),
        }
    }

    fn handle_compression_refusal<S: UploadSource>(
        &mut self,
        source: &mut S,
        control_epoch: &mut crate::obligations::TransferGen,
    ) -> Result<DirectNotifyResult, ImageUploadError<S::Error>> {
        if self.compression_downgraded || self.encoding != UploadEncoding::Compressed {
            return Err(ImageUploadError::Direct(DirectError::StartRejected));
        }
        match source.restart_raw_fallback() {
            Ok(()) => {}
            Err(
                UploadSourceError::RawFallbackUnsupported
                | UploadSourceError::EncodingUnavailable(UploadEncoding::Uncompressed),
            ) => {
                return Err(ImageUploadError::CompressionRefusedNoRawFallback);
            }
            Err(other) => return Err(ImageUploadError::Source(other)),
        }
        self.encoding = UploadEncoding::Uncompressed;
        self.compression_downgraded = true;
        self.bytes_sent = 0;
        self.bytes_acked = 0;
        self.last_chunk_len = 0;
        self.input_eof = false;
        self.lifecycle = DirectLifecycle::NeedRawRestart;
        *control_epoch =
            crate::obligations::TransferGen::new(control_epoch.get().saturating_add(1));
        Ok(DirectNotifyResult::Progress {
            phase: PhaseTimerEffect::RenewInactivity,
            progress: self.progress_snapshot(source),
        })
    }

    #[cfg(kani)]
    pub(super) fn kani_at_compressed_wait_start(ctx: &ImageUploadContext) -> Self {
        let mut transfer = DirectTransfer::new();
        let mut scratch = [0u8; DIRECT_COMPRESSED_START_WIRE_LEN];
        let _ = transfer.start_direct(Some(4), &[], &mut scratch);
        Self {
            transfer,
            lifecycle: DirectLifecycle::WaitStartAck,
            encoding: UploadEncoding::Compressed,
            refresh_mode: DirectRefreshMode::Full,
            drive_mode: None,
            drive_expected_passes: 1,
            drive_mode_supports_rect: true,
            partial_rect: None,
            old_etag: None,
            proposed_etag: None,
            uncompressed_size: 4,
            max_payload: ctx.max_payload,
            max_data_chunk: 14,
            pending_tx: None,
            next_tx_id: 2,
            bytes_sent: 0,
            bytes_acked: 0,
            last_chunk_len: 0,
            input_eof: false,
            compression_downgraded: false,
        }
    }

    #[cfg(kani)]
    pub(super) fn kani_at_downgraded_streaming(ctx: &ImageUploadContext) -> Self {
        let mut transfer = DirectTransfer::new();
        let mut scratch = [0u8; DIRECT_BARE_START_WIRE_LEN];
        let _ = transfer.start_direct(None, &[], &mut scratch);
        let _ = transfer.handle_frame(&[0x00, 0x70]);
        Self {
            transfer,
            lifecycle: DirectLifecycle::StreamingData {
                awaiting_data_ack: false,
            },
            encoding: UploadEncoding::Uncompressed,
            refresh_mode: DirectRefreshMode::Full,
            drive_mode: None,
            drive_expected_passes: 1,
            drive_mode_supports_rect: true,
            partial_rect: None,
            old_etag: None,
            proposed_etag: None,
            uncompressed_size: 4,
            max_payload: ctx.max_payload,
            max_data_chunk: 14,
            pending_tx: None,
            next_tx_id: 3,
            bytes_sent: 0,
            bytes_acked: 0,
            last_chunk_len: 0,
            input_eof: false,
            compression_downgraded: true,
        }
    }

    #[cfg(kani)]
    pub(super) fn kani_at_draining_complete(
        pending_end_tx: Option<TxId>,
        etag: Option<u32>,
    ) -> Self {
        Self {
            transfer: DirectTransfer::new(),
            lifecycle: DirectLifecycle::DrainingComplete { etag },
            encoding: UploadEncoding::Uncompressed,
            refresh_mode: DirectRefreshMode::Fast,
            drive_mode: None,
            drive_expected_passes: 1,
            drive_mode_supports_rect: true,
            partial_rect: None,
            old_etag: None,
            proposed_etag: etag,
            uncompressed_size: 4,
            max_payload: 16,
            max_data_chunk: 14,
            pending_tx: pending_end_tx.map(|id| (id, DirectTxKind::End)),
            next_tx_id: 4,
            bytes_sent: 4,
            bytes_acked: 4,
            last_chunk_len: 0,
            input_eof: true,
            compression_downgraded: false,
        }
    }
}
