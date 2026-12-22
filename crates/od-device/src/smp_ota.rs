//! Shared MCUmgr SMP OTA receiver state machine (`OD-138`).
//!
//! Reuses [`OtaSink`] (and its board-level `OtaSlotGuard` / `OtaSlotLease`,
//! flash batching, readback verification, and optional hardware SHA-256
//! [`OtaHasher`]) while explicitly separating:
//! 1. **Upload completion** (`IMG_MGMT_ID_UPLOAD` -> [`OtaSink::finish_staged`])
//! 2. **Trial selection** (`IMG_MGMT_ID_STATE` write `confirm: false` -> [`OtaSink::mark_staged_pending`])
//! 3. **Reboot** (`OS_MGMT_ID_RESET` -> [`OtaAction::RebootAfterReply`])
//! 4. **Confirmation** (`IMG_MGMT_ID_STATE` write `confirm: true` -> [`OtaSink::confirm_running_image`])
//! 5. **Forced rollback** (`OS_MGMT_ID_RESET` without confirmation while booted in trial)

use od_ota::sha256::{Sha256, SHA256_LEN};
use od_ota::smp::{
    decode_smp_request, encode_error_response, encode_ok_response, encode_state_response,
    encode_upload_response, SmpCommand, SmpErrorCode, SmpHeader, SmpImageSlotInfo, SmpOp,
    SmpWireError,
};
use od_ota::wire::OtaErrorCode;

use crate::ota::{OtaAction, OtaBootState, OtaConfirmOutcome, OtaSink};

/// Lifecycle phase of [`SmpOtaReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmpUploadPhase {
    /// No upload in progress and no staged image tracked in this session.
    Idle,
    /// Actively receiving firmware chunks into the inactive slot (holds `OtaSlotLease`).
    Uploading,
    /// Upload completed and SHA-256 verified in the inactive slot, NOT yet marked pending.
    Staged,
    /// Staged image explicitly selected for trial boot (`IMG_MGMT_ID_STATE` `confirm: false`).
    PendingTrial,
}

/// Stateful, allocation-free MCUmgr SMP OTA receiver.
pub struct SmpOtaReceiver {
    phase: SmpUploadPhase,
    total_len: u32,
    written_len: u32,
    expected_sha: [u8; SHA256_LEN],
    expected_sha_len: u8,
    staged_sha: [u8; SHA256_LEN],
    sha256: Sha256,
    fw_version: &'static str,
}

impl Default for SmpOtaReceiver {
    fn default() -> Self {
        Self::new(env!("CARGO_PKG_VERSION"))
    }
}

impl SmpOtaReceiver {
    pub fn new(fw_version: &'static str) -> Self {
        Self {
            phase: SmpUploadPhase::Idle,
            total_len: 0,
            written_len: 0,
            expected_sha: [0u8; SHA256_LEN],
            expected_sha_len: 0,
            staged_sha: [0u8; SHA256_LEN],
            sha256: Sha256::new(),
            fw_version,
        }
    }

    /// Returns `true` while an SMP upload actively holds the [`OtaSink`] slot lease.
    pub const fn is_active(&self) -> bool {
        matches!(self.phase, SmpUploadPhase::Uploading)
    }

    pub const fn phase(&self) -> SmpUploadPhase {
        self.phase
    }

    pub const fn written_len(&self) -> u32 {
        self.written_len
    }

    /// Returns the computed SHA-256 digest of a staged/pending image, if present.
    pub const fn staged_sha(&self) -> Option<[u8; SHA256_LEN]> {
        match self.phase {
            SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial => Some(self.staged_sha),
            SmpUploadPhase::Idle | SmpUploadPhase::Uploading => None,
        }
    }

    /// Abort any active SMP upload (e.g. on BLE disconnect), releasing the slot
    /// lease while preserving an already-completed `Staged` or `PendingTrial` image.
    pub async fn abort_if_active<S: OtaSink>(&mut self, sink: &mut S) {
        if self.phase == SmpUploadPhase::Uploading {
            self.phase = SmpUploadPhase::Idle;
            self.total_len = 0;
            self.written_len = 0;
            self.expected_sha_len = 0;
            sink.abort().await;
        }
    }

    /// Process one complete MCUmgr SMP request frame (`8-byte header + CBOR payload`).
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_frame<S: OtaSink>(
        &mut self,
        frame: &[u8],
        sink: &mut S,
        stage: &mut [u8],
        allow_write: bool,
        authorized: bool,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        let (hdr, cmd) = match decode_smp_request(frame) {
            Ok(v) => v,
            Err(err) => {
                // If we can decode a request header, return a structured SMP error response.
                if let Ok(req_hdr) = SmpHeader::decode(frame) {
                    if matches!(req_hdr.op, SmpOp::Read | SmpOp::Write) {
                        let rc = match err {
                            SmpWireError::PayloadTooLarge => SmpErrorCode::MsgSize,
                            _ => SmpErrorCode::Inval,
                        };
                        return Self::err_reply(&req_hdr, rc, reply_buf);
                    }
                }
                return OtaAction::None;
            }
        };

        match cmd {
            SmpCommand::ImageStateRead => self.handle_state_read(&hdr, sink, reply_buf).await,
            SmpCommand::ImageStateWrite(req) => {
                if !authorized || !allow_write {
                    return Self::err_reply(&hdr, SmpErrorCode::AccessDenied, reply_buf);
                }
                self.handle_state_write(&hdr, req.confirm, req.hash, sink, reply_buf)
                    .await
            }
            SmpCommand::ImageUpload(req) => {
                if !authorized || !allow_write {
                    return Self::err_reply(&hdr, SmpErrorCode::AccessDenied, reply_buf);
                }
                self.handle_upload(&hdr, &req, sink, stage, reply_buf).await
            }
            SmpCommand::ImageErase(req) => {
                if !authorized || !allow_write {
                    return Self::err_reply(&hdr, SmpErrorCode::AccessDenied, reply_buf);
                }
                self.handle_erase(&hdr, req.slot, sink, reply_buf).await
            }
            SmpCommand::OsReset(req) => {
                if !authorized {
                    return Self::err_reply(&hdr, SmpErrorCode::AccessDenied, reply_buf);
                }
                if self.phase == SmpUploadPhase::Uploading && !req.force {
                    return Self::err_reply(&hdr, SmpErrorCode::Busy, reply_buf);
                }
                self.abort_if_active(sink).await;
                match encode_ok_response(&hdr, reply_buf) {
                    Ok(n) => OtaAction::RebootAfterReply(n),
                    Err(_) => OtaAction::None,
                }
            }
            SmpCommand::Unsupported { .. } => {
                Self::err_reply(&hdr, SmpErrorCode::NotSup, reply_buf)
            }
        }
    }

    async fn handle_state_read<S: OtaSink>(
        &self,
        hdr: &SmpHeader,
        sink: &mut S,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        let boot_state = sink.image_boot_state().await.unwrap_or(OtaBootState {
            active_confirmed: true,
            active_pending_verify: false,
            inactive_pending: false,
        });
        let slot0 = SmpImageSlotInfo {
            slot: 0,
            version: self.fw_version,
            hash: sink.running_image_hash(),
            bootable: true,
            pending: false,
            confirmed: boot_state.active_confirmed,
            active: true,
            permanent: boot_state.active_confirmed,
        };
        let has_slot1 = matches!(
            self.phase,
            SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial
        ) || boot_state.inactive_pending;

        let res = if has_slot1 {
            let slot1 = SmpImageSlotInfo {
                slot: 1,
                version: "staged",
                hash: self.staged_sha,
                bootable: true,
                pending: self.phase == SmpUploadPhase::PendingTrial || boot_state.inactive_pending,
                confirmed: false,
                active: false,
                permanent: false,
            };
            encode_state_response(hdr, &[slot0, slot1], reply_buf)
        } else {
            encode_state_response(hdr, &[slot0], reply_buf)
        };

        match res {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => Self::err_reply(hdr, SmpErrorCode::NoMem, reply_buf),
        }
    }

    async fn handle_state_write<S: OtaSink>(
        &mut self,
        hdr: &SmpHeader,
        confirm: bool,
        hash: Option<&[u8]>,
        sink: &mut S,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        if self.phase == SmpUploadPhase::Uploading {
            return Self::err_reply(hdr, SmpErrorCode::Busy, reply_buf);
        }

        let running_hash = sink.running_image_hash();

        if confirm {
            // Confirming the currently running image (slot 0) cancels rollback.
            let targets_running = match hash {
                None => true,
                Some([]) => true,
                Some(h) => h == running_hash.as_slice(),
            };
            if targets_running {
                match sink.confirm_running_image().await {
                    Ok(OtaConfirmOutcome::Confirmed | OtaConfirmOutcome::AlreadyValid) => {
                        return self.handle_state_read(hdr, sink, reply_buf).await;
                    }
                    Ok(OtaConfirmOutcome::FactoryOnly) => {
                        return Self::err_reply(hdr, SmpErrorCode::NotSup, reply_buf);
                    }
                    Ok(OtaConfirmOutcome::Failed) => {
                        return Self::err_reply(hdr, SmpErrorCode::Unknown, reply_buf);
                    }
                    Err(code) => return Self::err_reply(hdr, map_ota_error(code), reply_buf),
                }
            }
            // Reject direct permanent-confirm of an unbooted secondary image so
            // trial-then-confirm rollback safety cannot be bypassed.
            if matches!(
                self.phase,
                SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial
            ) && hash == Some(self.staged_sha.as_slice())
            {
                return Self::err_reply(hdr, SmpErrorCode::BadState, reply_buf);
            }
            return Self::err_reply(hdr, SmpErrorCode::NoEnt, reply_buf);
        }

        // `confirm == false`: select staged secondary image for trial boot (`test`).
        let Some(req_hash) = hash else {
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        };
        if !matches!(
            self.phase,
            SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial
        ) || req_hash != self.staged_sha.as_slice()
        {
            return Self::err_reply(hdr, SmpErrorCode::NoEnt, reply_buf);
        }
        if self.phase == SmpUploadPhase::Staged {
            if let Err(code) = sink.mark_staged_pending().await {
                return Self::err_reply(hdr, map_ota_error(code), reply_buf);
            }
            self.phase = SmpUploadPhase::PendingTrial;
        }
        self.handle_state_read(hdr, sink, reply_buf).await
    }

    async fn handle_erase<S: OtaSink>(
        &mut self,
        hdr: &SmpHeader,
        slot: u32,
        sink: &mut S,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        if slot != 1 {
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        }
        if self.phase == SmpUploadPhase::Uploading {
            self.abort_if_active(sink).await;
            return Self::ok_reply(hdr, reply_buf);
        }
        if matches!(
            self.phase,
            SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial
        ) {
            if let Err(code) = sink.erase_staged().await {
                return Self::err_reply(hdr, map_ota_error(code), reply_buf);
            }
            self.phase = SmpUploadPhase::Idle;
            self.total_len = 0;
            self.written_len = 0;
            self.expected_sha_len = 0;
            self.staged_sha = [0u8; SHA256_LEN];
        }
        Self::ok_reply(hdr, reply_buf)
    }

    async fn handle_upload<S: OtaSink>(
        &mut self,
        hdr: &SmpHeader,
        req: &od_ota::smp::SmpUploadRequest<'_>,
        sink: &mut S,
        stage: &mut [u8],
        reply_buf: &mut [u8],
    ) -> OtaAction {
        if req.image != 0 {
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        }

        if req.off == 0 {
            // Offset recovery / resume: if an upload is already active for the
            // same image length & SHA prefix, return the current written offset
            // so the client resumes instead of restarting from 0.
            if self.phase == SmpUploadPhase::Uploading
                && self.written_len > 0
                && req.len == Some(self.total_len)
                && self.expected_sha_len > 0
                && req.sha == Some(&self.expected_sha[..usize::from(self.expected_sha_len)])
            {
                return Self::upload_reply(
                    hdr,
                    self.written_len,
                    req.match_requested.then_some(true),
                    reply_buf,
                );
            }

            // Starting a fresh upload aborts any previous in-progress upload.
            if self.phase == SmpUploadPhase::Uploading {
                self.abort_if_active(sink).await;
            }
            if sink.target().is_none() || sink.slot_size() == 0 {
                return Self::err_reply(hdr, SmpErrorCode::NotSup, reply_buf);
            }
            let Some(total_len) = req.len else {
                return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
            };
            if total_len == 0 {
                return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
            }
            if total_len > sink.slot_size() {
                return Self::err_reply(hdr, SmpErrorCode::NoMem, reply_buf);
            }
            if let Err(code) = sink.begin(total_len).await {
                return Self::err_reply(hdr, map_ota_error(code), reply_buf);
            }

            self.phase = SmpUploadPhase::Uploading;
            self.total_len = total_len;
            self.written_len = 0;
            self.expected_sha = [0u8; SHA256_LEN];
            self.expected_sha_len = 0;
            if let Some(sha) = req.sha {
                let n = sha.len().min(SHA256_LEN);
                self.expected_sha[..n].copy_from_slice(&sha[..n]);
                self.expected_sha_len = n as u8;
            }
            if let Some(hasher) = sink.ota_hasher() {
                hasher.reset();
            } else {
                self.sha256 = Sha256::new();
            }
        } else if self.phase != SmpUploadPhase::Uploading {
            // Idempotent duplicate of final chunk after completion.
            if matches!(
                self.phase,
                SmpUploadPhase::Staged | SmpUploadPhase::PendingTrial
            ) && req.off == self.total_len
            {
                return Self::upload_reply(
                    hdr,
                    self.total_len,
                    req.match_requested.then_some(true),
                    reply_buf,
                );
            }
            return Self::err_reply(hdr, SmpErrorCode::BadState, reply_buf);
        } else if req.off != self.written_len {
            // Standard MCUmgr offset recovery: report the expected offset without
            // aborting so the client seeks and retransmits from `written_len`.
            return Self::upload_reply(hdr, self.written_len, None, reply_buf);
        }

        // Append chunk bytes to hasher and flash sink.
        let Ok(chunk_len) = u32::try_from(req.data.len()) else {
            self.abort_if_active(sink).await;
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        };
        let Some(next_len) = self.written_len.checked_add(chunk_len) else {
            self.abort_if_active(sink).await;
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        };
        if next_len > self.total_len {
            self.abort_if_active(sink).await;
            return Self::err_reply(hdr, SmpErrorCode::Inval, reply_buf);
        }
        if !req.data.is_empty() {
            if let Some(hasher) = sink.ota_hasher() {
                hasher.update(req.data);
            } else {
                self.sha256.update(req.data);
            }
            if let Err(code) = sink.write_chunk(self.written_len, req.data, stage).await {
                self.abort_if_active(sink).await;
                return Self::err_reply(hdr, map_ota_error(code), reply_buf);
            }
            self.written_len = next_len;
        }

        // Complete upload: verify SHA-256 and flush staged flash WITHOUT marking pending!
        if self.written_len == self.total_len {
            let digest = if let Some(hasher) = sink.ota_hasher() {
                hasher.finalize()
            } else {
                self.sha256.clone().finalize()
            };
            if self.expected_sha_len > 0 {
                let n = usize::from(self.expected_sha_len);
                if digest[..n] != self.expected_sha[..n] {
                    self.abort_if_active(sink).await;
                    return Self::err_reply(hdr, SmpErrorCode::Corrupt, reply_buf);
                }
            }
            if let Err(code) = sink.finish_staged(stage).await {
                self.abort_if_active(sink).await;
                return Self::err_reply(hdr, map_ota_error(code), reply_buf);
            }
            self.staged_sha = digest;
            self.phase = SmpUploadPhase::Staged;
        }

        Self::upload_reply(
            hdr,
            self.written_len,
            req.match_requested.then_some(true),
            reply_buf,
        )
    }

    fn err_reply(hdr: &SmpHeader, rc: SmpErrorCode, reply_buf: &mut [u8]) -> OtaAction {
        match encode_error_response(hdr, rc, reply_buf) {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => OtaAction::None,
        }
    }

    fn ok_reply(hdr: &SmpHeader, reply_buf: &mut [u8]) -> OtaAction {
        match encode_ok_response(hdr, reply_buf) {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => OtaAction::None,
        }
    }

    fn upload_reply(
        hdr: &SmpHeader,
        off: u32,
        match_ok: Option<bool>,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        match encode_upload_response(hdr, off, match_ok, reply_buf) {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => OtaAction::None,
        }
    }
}

/// Map internal [`OtaErrorCode`] to standard MCUmgr [`SmpErrorCode`].
pub const fn map_ota_error(code: OtaErrorCode) -> SmpErrorCode {
    match code {
        OtaErrorCode::Unsupported => SmpErrorCode::NotSup,
        OtaErrorCode::LowBattery => SmpErrorCode::AccessDenied,
        OtaErrorCode::ImageTooLarge => SmpErrorCode::NoMem,
        OtaErrorCode::TargetMismatch => SmpErrorCode::Inval,
        OtaErrorCode::Busy => SmpErrorCode::Busy,
        OtaErrorCode::FlashError => SmpErrorCode::Unknown,
        OtaErrorCode::BadState => SmpErrorCode::BadState,
        OtaErrorCode::DecompressError => SmpErrorCode::Corrupt,
        OtaErrorCode::HashMismatch => SmpErrorCode::Corrupt,
        OtaErrorCode::LengthMismatch => SmpErrorCode::Inval,
    }
}

/// Single-source-of-truth SMP frame dispatcher enforcing shared-scratch
/// exclusion against active display uploads, config writes, and private OTA.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_smp_frame<O: OtaSink>(
    frame: &[u8],
    upload_active: bool,
    smp_rx: &mut SmpOtaReceiver,
    ota_sink: &mut O,
    config_writer: &crate::storage::ConfigWriteReassembler,
    private_ota_active: bool,
    session_scratch: &mut [u8],
    allow_write: bool,
    authorized: bool,
    reply_buf: &mut [u8],
) -> OtaAction {
    // Reject mutating SMP commands when shared scratch or the OTA slot is owned
    // by a display upload, config write, or Rodie private OTA session.
    if let Ok((hdr, cmd)) = decode_smp_request(frame) {
        let needs_scratch_or_slot = matches!(
            cmd,
            SmpCommand::ImageUpload(_) | SmpCommand::ImageStateWrite(_) | SmpCommand::ImageErase(_)
        );
        if needs_scratch_or_slot
            && (upload_active || config_writer.is_active() || private_ota_active)
        {
            return SmpOtaReceiver::err_reply(&hdr, SmpErrorCode::Busy, reply_buf);
        }
    }
    smp_rx
        .handle_frame(
            frame,
            ota_sink,
            session_scratch,
            allow_write,
            authorized,
            reply_buf,
        )
        .await
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use od_ota::smp::{
        encode_erase_request, encode_reset_request, encode_state_read_request,
        encode_state_write_request, encode_upload_request, SmpUploadRequest, SMP_VERSION_2,
    };
    use od_ota::wire::OtaTarget;

    use crate::ota::{OtaSlotGuard, OtaSlotLease};

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("sync test future returned Pending"),
        }
    }

    fn sha256(data: &[u8]) -> [u8; SHA256_LEN] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize()
    }

    struct MockSmpSink<'a> {
        guard: &'a OtaSlotGuard,
        tag: u8,
        lease: Option<OtaSlotLease<'a>>,
        buf: [u8; 512],
        len: usize,
        boot_state: OtaBootState,
        staged_flushed: bool,
        marked_pending: bool,
        confirm_calls: u32,
        erase_calls: u32,
    }

    impl<'a> MockSmpSink<'a> {
        fn new(guard: &'a OtaSlotGuard, tag: u8) -> Self {
            Self {
                guard,
                tag,
                lease: None,
                buf: [0u8; 512],
                len: 0,
                boot_state: OtaBootState {
                    active_confirmed: true,
                    active_pending_verify: false,
                    inactive_pending: false,
                },
                staged_flushed: false,
                marked_pending: false,
                confirm_calls: 0,
                erase_calls: 0,
            }
        }
    }

    impl OtaSink for MockSmpSink<'_> {
        fn target(&self) -> Option<OtaTarget> {
            Some(OtaTarget::Nrf52840)
        }

        fn slot_size(&self) -> u32 {
            self.buf.len() as u32
        }

        async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
            if total_len == 0 || total_len as usize > self.buf.len() {
                return Err(OtaErrorCode::ImageTooLarge);
            }
            let lease = self
                .guard
                .try_acquire_lease(self.tag)
                .ok_or(OtaErrorCode::Busy)?;
            if !self.boot_state.active_confirmed {
                return Err(OtaErrorCode::BadState);
            }
            self.lease = Some(lease);
            self.len = 0;
            self.staged_flushed = false;
            self.marked_pending = false;
            Ok(())
        }

        async fn write_chunk(
            &mut self,
            offset: u32,
            data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            if self.lease.is_none() || offset as usize != self.len {
                return Err(OtaErrorCode::BadState);
            }
            let end = self.len + data.len();
            if end > self.buf.len() {
                return Err(OtaErrorCode::LengthMismatch);
            }
            self.buf[self.len..end].copy_from_slice(data);
            self.len = end;
            Ok(())
        }

        async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            self.finish_staged(stage).await?;
            self.mark_staged_pending().await
        }

        async fn abort(&mut self) {
            self.len = 0;
            self.lease = None;
        }

        async fn finish_staged(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            if self.lease.is_none() {
                return Err(OtaErrorCode::BadState);
            }
            self.staged_flushed = true;
            self.lease = None;
            Ok(())
        }

        async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
            if !self.staged_flushed {
                return Err(OtaErrorCode::BadState);
            }
            self.marked_pending = true;
            self.boot_state.inactive_pending = true;
            Ok(())
        }

        async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
            self.confirm_calls += 1;
            if self.boot_state.active_pending_verify {
                self.boot_state.active_pending_verify = false;
                self.boot_state.active_confirmed = true;
                Ok(OtaConfirmOutcome::Confirmed)
            } else {
                Ok(OtaConfirmOutcome::AlreadyValid)
            }
        }

        async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
            Ok(self.boot_state)
        }

        async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
            self.erase_calls += 1;
            self.staged_flushed = false;
            self.marked_pending = false;
            self.boot_state.inactive_pending = false;
            self.len = 0;
            Ok(())
        }
    }

    #[test]
    fn smp_upload_separates_completion_from_trial_selection_and_confirm() {
        let guard = OtaSlotGuard::new();
        let mut sink = MockSmpSink::new(&guard, 1);
        let mut rx = SmpOtaReceiver::new("0.1.0");
        let mut stage = [0u8; 256];
        let mut req_buf = [0u8; 256];
        let mut rsp_buf = [0u8; 300];

        let image: [u8; 48] = core::array::from_fn(|i| (i as u8).wrapping_mul(7));
        let digest = sha256(&image);

        // Chunk 1 (off = 0, 24 bytes)
        let n = encode_upload_request(
            SMP_VERSION_2,
            1,
            &SmpUploadRequest {
                image: 0,
                off: 0,
                data: &image[..24],
                len: Some(image.len() as u32),
                sha: Some(&digest),
                upgrade: false,
                match_requested: true,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(rn) if rn > 8));
        assert_eq!(rx.phase(), SmpUploadPhase::Uploading);
        assert_eq!(rx.written_len(), 24);

        // Interrupted transfer / offset recovery: wrong offset returns current off without aborting!
        let n = encode_upload_request(
            SMP_VERSION_2,
            2,
            &SmpUploadRequest {
                image: 0,
                off: 40,
                data: &image[40..],
                len: None,
                sha: None,
                upgrade: false,
                match_requested: false,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(rn) if rn > 8));
        assert_eq!(rx.phase(), SmpUploadPhase::Uploading);
        assert_eq!(rx.written_len(), 24);

        // Resume probe (off = 0 with matching sha & len) returns written_len = 24 without restarting!
        let n = encode_upload_request(
            SMP_VERSION_2,
            3,
            &SmpUploadRequest {
                image: 0,
                off: 0,
                data: &image[..24],
                len: Some(image.len() as u32),
                sha: Some(&digest),
                upgrade: false,
                match_requested: true,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert_eq!(rx.written_len(), 24);

        // Chunk 2 (off = 24, remaining 24 bytes) -> completes upload into Staged (NOT pending yet!)
        let n = encode_upload_request(
            SMP_VERSION_2,
            4,
            &SmpUploadRequest {
                image: 0,
                off: 24,
                data: &image[24..],
                len: None,
                sha: None,
                upgrade: false,
                match_requested: false,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert_eq!(rx.phase(), SmpUploadPhase::Staged);
        assert!(sink.staged_flushed);
        assert!(
            !sink.marked_pending,
            "upload completion MUST NOT mark trial pending"
        );
        assert_eq!(&sink.buf[..48], &image);

        // Explicit trial selection (`IMG_MGMT_ID_STATE` write confirm=false, hash=digest)
        let n = encode_state_write_request(SMP_VERSION_2, 5, false, Some(&digest), &mut req_buf)
            .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert_eq!(rx.phase(), SmpUploadPhase::PendingTrial);
        assert!(sink.marked_pending);

        // Reset triggers RebootAfterReply
        let n = encode_reset_request(SMP_VERSION_2, 6, false, &mut req_buf).unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::RebootAfterReply(rn) if rn > 8));

        // Simulate boot into unconfirmed trial image
        sink.boot_state = OtaBootState {
            active_confirmed: false,
            active_pending_verify: true,
            inactive_pending: false,
        };
        let mut rx_after_boot = SmpOtaReceiver::new("0.2.0");

        // Confirm running image (`confirm=true`, no hash)
        let n = encode_state_write_request(SMP_VERSION_2, 7, true, None, &mut req_buf).unwrap();
        let act = block_on(rx_after_boot.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert_eq!(sink.confirm_calls, 1);
        assert!(sink.boot_state.active_confirmed);
        assert!(!sink.boot_state.active_pending_verify);
    }

    #[test]
    fn forced_rollback_reset_without_confirm_never_confirms() {
        let guard = OtaSlotGuard::new();
        let mut sink = MockSmpSink::new(&guard, 1);
        sink.boot_state = OtaBootState {
            active_confirmed: false,
            active_pending_verify: true,
            inactive_pending: false,
        };
        let mut rx = SmpOtaReceiver::new("0.2.0-trial");
        let mut stage = [0u8; 256];
        let mut req_buf = [0u8; 64];
        let mut rsp_buf = [0u8; 300];

        // Read state shows unconfirmed trial; reset without confirm reboots into rollback.
        let n = encode_state_read_request(SMP_VERSION_2, 1, &mut req_buf).unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert_eq!(sink.confirm_calls, 0);

        let n = encode_reset_request(SMP_VERSION_2, 2, false, &mut req_buf).unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::RebootAfterReply(_)));
        assert_eq!(sink.confirm_calls, 0);
        assert!(sink.boot_state.active_pending_verify);
    }

    #[test]
    fn invalid_sha_and_erase_rejected_and_cleaned_up() {
        let guard = OtaSlotGuard::new();
        let mut sink = MockSmpSink::new(&guard, 1);
        let mut rx = SmpOtaReceiver::new("0.1.0");
        let mut stage = [0u8; 256];
        let mut req_buf = [0u8; 256];
        let mut rsp_buf = [0u8; 300];

        let image = b"corrupted payload";
        let wrong_sha = [0xFFu8; 32];
        let n = encode_upload_request(
            SMP_VERSION_2,
            1,
            &SmpUploadRequest {
                image: 0,
                off: 0,
                data: image,
                len: Some(image.len() as u32),
                sha: Some(&wrong_sha),
                upgrade: false,
                match_requested: false,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        let OtaAction::Reply(rn) = act else {
            panic!("expected error reply");
        };
        // CBOR {"rc": 9 (Corrupt)} ends with byte 0x09.
        assert_eq!(rsp_buf[rn - 1], SmpErrorCode::Corrupt as u8);
        assert_eq!(rx.phase(), SmpUploadPhase::Idle);
        assert!(!sink.staged_flushed);
        assert!(sink.lease.is_none());

        // Erase slot 1 when idle is idempotent OK; erase slot 0 is Inval.
        let n = encode_erase_request(SMP_VERSION_2, 2, 0, &mut req_buf).unwrap();
        let OtaAction::Reply(rn) = block_on(rx.handle_frame(
            &req_buf[..n],
            &mut sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        )) else {
            panic!("expected Inval reply");
        };
        assert_eq!(rsp_buf[rn - 1], SmpErrorCode::Inval as u8);
    }

    #[cfg(feature = "ota-rodie")]
    #[test]
    fn smp_and_private_ota_share_slot_lease_mutually_exclusively() {
        use crate::ota::OtaReceiver;
        use od_ota::wire::{encode_abort, encode_start, OtaStartRequest};
        use od_proto::direct_receiver::NoInflater;

        let guard = OtaSlotGuard::new();
        let mut priv_sink = MockSmpSink::new(&guard, 1);
        let mut smp_sink = MockSmpSink::new(&guard, 2);
        let mut priv_rx = OtaReceiver::default();
        let mut smp_rx = SmpOtaReceiver::new("0.1.0");
        let mut inflater = NoInflater;
        let mut stage = [0u8; 256];
        let mut req_buf = [0u8; 256];
        let mut rsp_buf = [0u8; 300];

        // 1. Private OTA acquires slot lease.
        let start = OtaStartRequest {
            total_len: 32,
            sha256: [0x11; 32],
            flags: 0,
            target: OtaTarget::Nrf52840,
        };
        let n = encode_start(&start, &mut req_buf).unwrap();
        let act = block_on(priv_rx.handle_frame(
            &req_buf[..n],
            &mut priv_sink,
            &mut inflater,
            &mut stage,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(12)));
        assert!(priv_rx.is_active());

        // 2. Competing SMP upload gets MGMT_ERR_EBUSY (10).
        let n = encode_upload_request(
            SMP_VERSION_2,
            1,
            &SmpUploadRequest {
                image: 0,
                off: 0,
                data: b"abcd",
                len: Some(32),
                sha: None,
                upgrade: false,
                match_requested: false,
            },
            &mut req_buf,
        )
        .unwrap();
        let OtaAction::Reply(rn) = block_on(smp_rx.handle_frame(
            &req_buf[..n],
            &mut smp_sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        )) else {
            panic!("expected Busy reply");
        };
        assert_eq!(rsp_buf[rn - 1], SmpErrorCode::Busy as u8);
        assert!(!smp_rx.is_active());

        // 3. Abort private OTA -> SMP acquires slot lease.
        let n = encode_abort(&mut req_buf).unwrap();
        let _ = block_on(priv_rx.handle_frame(
            &req_buf[..n],
            &mut priv_sink,
            &mut inflater,
            &mut stage,
            true,
            &mut rsp_buf,
        ));
        assert!(!priv_rx.is_active());

        let n = encode_upload_request(
            SMP_VERSION_2,
            2,
            &SmpUploadRequest {
                image: 0,
                off: 0,
                data: b"abcd",
                len: Some(32),
                sha: None,
                upgrade: false,
                match_requested: false,
            },
            &mut req_buf,
        )
        .unwrap();
        let act = block_on(smp_rx.handle_frame(
            &req_buf[..n],
            &mut smp_sink,
            &mut stage,
            true,
            true,
            &mut rsp_buf,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));
        assert!(smp_rx.is_active());

        // 4. Competing private OTA gets OtaErrorCode::Busy (5).
        let n = encode_start(&start, &mut req_buf).unwrap();
        let OtaAction::Reply(3) = block_on(priv_rx.handle_frame(
            &req_buf[..n],
            &mut priv_sink,
            &mut inflater,
            &mut stage,
            true,
            &mut rsp_buf,
        )) else {
            panic!("expected private OTA Busy error");
        };
        assert_eq!(rsp_buf[2], OtaErrorCode::Busy as u8);
    }
}
