//! Unified Compressed BLE OTA receiver (`0x00A0`–`0x00A3`).
//!
//! Platform crates implement [`OtaSink`] (writing decompressed firmware bytes to
//! the inactive flash slot and marking it pending on `finish()`). [`OtaReceiver`]
//! owns the FIPS 180-4 SHA-256 verifier and modulo-256 SACK state machine with
//! zero heap allocation, borrowing the caller's shared [`DirectInflater`] and
//! flash staging scratch buffer while active.

use od_ota::sha256::{OtaHasher, SHA256_LEN};
#[cfg(feature = "ota-rodie")]
use od_ota::wire::{
    decode_command, encode_abort_ok, encode_data_ack, encode_error_reply, encode_finish_ok,
    encode_ready_reply, OtaCommand, OtaDataAck, OtaReadyReply, CMD_OTA_DATA, CMD_OTA_FINISH,
    CMD_OTA_START, OTA_FLAG_ZLIB, OTA_WIRE_VERSION,
};
use od_ota::wire::{OtaErrorCode, OtaTarget};
#[cfg(feature = "ota-rodie")]
use od_proto::direct_receiver::DirectInflater;

/// Default sliding-window size advertised in `OtaReadyReply`.
#[cfg(feature = "ota-rodie")]
pub const OTA_DEFAULT_WINDOW: u8 = 8;
/// Default SACK cadence (frames per ACK) advertised in `OtaReadyReply`.
#[cfg(feature = "ota-rodie")]
pub const OTA_DEFAULT_ACK_EVERY: u8 = 4;
/// Default maximum `CMD_OTA_DATA` payload bytes per BLE write.
#[cfg(feature = "ota-rodie")]
pub const OTA_DEFAULT_MAX_FRAME: u16 = 240;
/// Stack-allocated decompression chunk buffer size.
#[cfg(feature = "ota-rodie")]
const INFLATE_CHUNK_LEN: usize = 256;

/// Bootloader slot state reported by a board [`OtaSink`] for MCUmgr SMP
/// (`IMG_MGMT_ID_STATE`) and trial/confirm/rollback coordination (`OD-138`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OtaBootState {
    /// Active (slot 0) image is confirmed (rollback cancelled).
    pub active_confirmed: bool,
    /// Active (slot 0) image is an unconfirmed trial boot (`PendingVerify` / `Revert`).
    pub active_pending_verify: bool,
    /// Inactive (slot 1) is currently marked pending for trial boot on next reset.
    pub inactive_pending: bool,
}

/// Outcome of attempting to confirm a newly booted OTA image (canceling rollback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaConfirmOutcome {
    /// Image was pending verification and has now been marked valid/confirmed.
    Confirmed,
    /// Image was already confirmed (no flash write required).
    AlreadyValid,
    /// Device has no OTA rollback metadata (factory-only partition table).
    FactoryOnly,
    /// Reading or writing OTA rollback metadata failed.
    Failed,
}

impl OtaConfirmOutcome {
    /// Returns `true` when no further confirmation retry is needed.
    pub const fn is_settled(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

/// Classification of a successfully parsed and checksum-verified partition table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaPartitionLayout {
    /// Valid table with a factory app, no OTA data partition, and no OTA app slots.
    FactoryOnly,
    /// Valid dual-slot (or multi-slot) OTA layout with one OTA data partition and
    /// distinct contiguous OTA slot IDs starting at `0` (`ota_0`, `ota_1`, ...).
    DualSlot,
    /// Incomplete, sparse, duplicate, or data-only partition layout.
    Malformed,
}

/// Accumulator for validating a checksum-verified partition table's OTA layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OtaPartitionSummary {
    has_factory_app: bool,
    ota_data_count: u8,
    ota_slot_mask: u16,
    malformed_slot: bool,
}

impl OtaPartitionSummary {
    pub const fn new() -> Self {
        Self {
            has_factory_app: false,
            ota_data_count: 0,
            ota_slot_mask: 0,
            malformed_slot: false,
        }
    }

    pub const fn record_factory_app(&mut self) {
        self.has_factory_app = true;
    }

    pub const fn record_ota_data(&mut self) {
        self.ota_data_count = self.ota_data_count.saturating_add(1);
    }

    /// Record an OTA app slot index (`0..16` for `ota_0..=ota_15`).
    /// Out-of-range or duplicate slot indices mark the layout malformed.
    pub const fn record_ota_slot(&mut self, slot: u8) {
        if slot >= 16 {
            self.malformed_slot = true;
            return;
        }
        let bit = 1u16 << slot;
        if (self.ota_slot_mask & bit) != 0 {
            self.malformed_slot = true;
        } else {
            self.ota_slot_mask |= bit;
        }
    }

    /// Classify the accumulated partition entries.
    pub const fn classify(self) -> OtaPartitionLayout {
        if self.malformed_slot {
            return OtaPartitionLayout::Malformed;
        }
        if self.ota_data_count == 0 && self.ota_slot_mask == 0 {
            return if self.has_factory_app {
                OtaPartitionLayout::FactoryOnly
            } else {
                OtaPartitionLayout::Malformed
            };
        }
        let mask = self.ota_slot_mask as u32;
        let is_contiguous_from_zero = mask != 0 && (mask & (mask + 1)) == 0;
        if self.ota_data_count == 1
            && self.ota_slot_mask.count_ones() >= 2
            && is_contiguous_from_zero
        {
            OtaPartitionLayout::DualSlot
        } else {
            OtaPartitionLayout::Malformed
        }
    }
}

/// Confirm OTA rollback state across a partitioned flash layout with bounded retries.
///
/// Only a validly parsed [`OtaPartitionLayout::FactoryOnly`] table settles as
/// [`OtaConfirmOutcome::FactoryOnly`]; table parse/checksum errors (`Err`) and
/// [`OtaPartitionLayout::Malformed`] layouts fail and remain retryable.
pub fn confirm_partitioned_ota_with_retries(
    max_attempts: u8,
    mut inspect_table: impl FnMut() -> Result<OtaPartitionLayout, ()>,
    mut confirm_dual_slot: impl FnMut() -> OtaConfirmOutcome,
) -> OtaConfirmOutcome {
    confirm_ota_with_retries(max_attempts, || match inspect_table() {
        Ok(OtaPartitionLayout::FactoryOnly) => OtaConfirmOutcome::FactoryOnly,
        Ok(OtaPartitionLayout::DualSlot) => confirm_dual_slot(),
        Ok(OtaPartitionLayout::Malformed) | Err(()) => OtaConfirmOutcome::Failed,
    })
}

/// Default bounded retry count for transient flash errors during OTA boot confirmation.
pub const OTA_CONFIRM_MAX_ATTEMPTS: u8 = 3;

/// Retry a synchronous OTA boot-confirmation attempt up to `max_attempts` times,
/// stopping as soon as the outcome is settled ([`OtaConfirmOutcome::is_settled`]).
pub fn confirm_ota_with_retries(
    max_attempts: u8,
    mut attempt: impl FnMut() -> OtaConfirmOutcome,
) -> OtaConfirmOutcome {
    let mut last = OtaConfirmOutcome::Failed;
    for _ in 0..max_attempts.max(1) {
        last = attempt();
        if last.is_settled() {
            return last;
        }
    }
    last
}

/// Retry an async OTA boot-confirmation attempt up to `max_attempts` times,
/// stopping as soon as the outcome is settled ([`OtaConfirmOutcome::is_settled`]).
pub async fn confirm_ota_async_with_retries(
    max_attempts: u8,
    mut attempt: impl core::ops::AsyncFnMut() -> OtaConfirmOutcome,
) -> OtaConfirmOutcome {
    let mut last = OtaConfirmOutcome::Failed;
    for _ in 0..max_attempts.max(1) {
        last = attempt().await;
        if last.is_settled() {
            return last;
        }
    }
    last
}

/// Platform flash-slot sink for Unified BLE OTA.
#[allow(async_fn_in_trait)]
pub trait OtaSink {
    /// Hardware target accepted by this device (`None` if OTA is unsupported).
    fn target(&self) -> Option<OtaTarget>;

    /// Maximum firmware image size (bytes) accepted by the inactive slot.
    fn slot_size(&self) -> u32;

    /// Prepare the inactive slot for a new firmware image of `total_len` bytes.
    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode>;

    /// Write a contiguous decompressed chunk at `offset` in the inactive slot.
    ///
    /// `stage` is a caller-owned session scratch buffer preserved across calls
    /// from [`begin`](Self::begin) through [`finish`](Self::finish) / [`abort`](Self::abort).
    async fn write_chunk(
        &mut self,
        offset: u32,
        data: &[u8],
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode>;

    /// Finalize, flush any staged bytes in `stage`, and mark the inactive slot pending.
    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode>;

    /// Abort an in-progress OTA session (best-effort cleanup).
    async fn abort(&mut self) {}

    /// Streaming SHA-256 engine for OTA image verification (`OD-184`, `OD-193`).
    ///
    /// Board OTA sinks provide their platform SHA-256 engine (`EspHwSha256` on ESP32\*,
    /// `od_crypto_rust::sha256::Sha256` on nRF52840 / host tests) so `od-device`
    /// never embeds a duplicate or fallback software `Sha256` struct.
    fn ota_hasher(&mut self) -> &mut dyn OtaHasher;

    /// Flush any staged bytes in `stage` to the inactive flash slot and verify
    /// readback **without** marking the inactive slot pending for trial boot (`OD-138`).
    ///
    /// Used by MCUmgr SMP upload completion so trial selection (`test`) remains
    /// a separate explicit operation via [`mark_staged_pending`](Self::mark_staged_pending).
    async fn finish_staged(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    /// Mark a previously staged inactive slot pending for trial boot on the next reset (`OD-138`).
    async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    /// Confirm the currently running trial image (cancelling automatic rollback) (`OD-138`).
    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    /// Query the board bootloader's active/trial/pending slot state (`OD-138`).
    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    /// Clear or abort a staged secondary image (`IMG_MGMT_ID_ERASE`, `OD-138`).
    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    /// Deterministic 32-byte identity hash for the currently running image (slot 0).
    ///
    /// Board OTA sinks override this using [`build_identity_hash_with_header_using`]
    /// with a build-unique identity (`OD_BUILD_IDENTITY`) and/or running flash image
    /// header bytes so post-reboot hash verification detects every firmware update (`OD-138`).
    fn running_image_hash(&self) -> [u8; SHA256_LEN] {
        [0u8; SHA256_LEN]
    }
}

/// Computes a deterministic 32-byte slot-0 identity hash from target + build identity
/// + optional running flash image header bytes over any [`OtaHasher`] (`OD-138`, `OD-193`).
pub fn build_identity_hash_with_header_using(
    hasher: &mut dyn OtaHasher,
    target: Option<OtaTarget>,
    build_identity: &[u8],
    header: &[u8],
) -> [u8; SHA256_LEN] {
    hasher.reset();
    hasher.update(b"rodie-active:");
    let target_byte = target.map_or(0u8, |t| t as u8);
    hasher.update(&[target_byte]);
    hasher.update(b":");
    hasher.update(build_identity);
    if !header.is_empty() {
        hasher.update(b":");
        hasher.update(header);
    }
    hasher.finalize()
}

/// Default no-op OTA sink for targets that have not wired flash-slot updates yet.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopOtaSink;

impl OtaHasher for NoopOtaSink {
    fn reset(&mut self) {}
    fn update(&mut self, _data: &[u8]) {}
    fn finalize(&mut self) -> [u8; SHA256_LEN] {
        [0u8; SHA256_LEN]
    }
}

impl OtaSink for NoopOtaSink {
    fn target(&self) -> Option<OtaTarget> {
        None
    }

    fn slot_size(&self) -> u32 {
        0
    }

    fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
        self
    }

    async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    async fn write_chunk(
        &mut self,
        _offset: u32,
        _data: &[u8],
        _stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }

    async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        Err(OtaErrorCode::Unsupported)
    }
}

/// Action returned by [`OtaReceiver::handle_frame`] for the BLE transport loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaAction {
    /// No notification needed for this frame (pipelined `OTA_DATA` frame).
    None,
    /// Send `reply_buf[..len]` as a GATT notification.
    Reply(usize),
    /// Send `reply_buf[..len]`, wait briefly for BLE TX drain, then reboot.
    RebootAfterReply(usize),
}

/// Stateful, allocation-free Unified Compressed BLE OTA receiver.
#[cfg(feature = "ota-rodie")]
pub struct OtaReceiver {
    active: bool,
    compressed: bool,
    total_len: u32,
    written_len: u32,
    expected_sha256: [u8; SHA256_LEN],
    next_seq: u8,
    ack_every: u8,
    unacked: u8,
    max_frame: u16,
}

#[cfg(feature = "ota-rodie")]
impl Default for OtaReceiver {
    fn default() -> Self {
        Self::new(OTA_DEFAULT_MAX_FRAME)
    }
}

#[cfg(feature = "ota-rodie")]
impl OtaReceiver {
    pub fn new(max_frame: u16) -> Self {
        Self {
            active: false,
            compressed: false,
            total_len: 0,
            written_len: 0,
            expected_sha256: [0u8; SHA256_LEN],
            next_seq: 0,
            ack_every: OTA_DEFAULT_ACK_EVERY,
            unacked: 0,
            max_frame,
        }
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Abort any in-progress OTA session (e.g. on BLE disconnect).
    pub async fn abort_if_active<S: OtaSink>(&mut self, sink: &mut S) {
        if self.active {
            self.active = false;
            sink.abort().await;
        }
    }

    /// Process one OTA GATT command frame (`0x00A0`–`0x00A3`).
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_frame<S: OtaSink, I: DirectInflater>(
        &mut self,
        frame: &[u8],
        sink: &mut S,
        inflater: &mut I,
        stage: &mut [u8],
        allow_write: bool,
        reply_buf: &mut [u8],
    ) -> OtaAction {
        let op_lo = frame.get(1).copied().unwrap_or(0);
        let cmd = match decode_command(frame) {
            Ok(c) => c,
            Err(_) => {
                return Self::err_reply(op_lo, OtaErrorCode::BadState, reply_buf);
            }
        };

        match cmd {
            OtaCommand::Start(req) => {
                if self.active {
                    self.active = false;
                    inflater.reset();
                    sink.abort().await;
                }
                if !allow_write {
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::LowBattery,
                        reply_buf,
                    );
                }
                let Some(sink_target) = sink.target() else {
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::Unsupported,
                        reply_buf,
                    );
                };
                if sink.slot_size() == 0 {
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::Unsupported,
                        reply_buf,
                    );
                }
                if req.target != sink_target {
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::TargetMismatch,
                        reply_buf,
                    );
                }
                if req.total_len == 0 || req.total_len > sink.slot_size() {
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::ImageTooLarge,
                        reply_buf,
                    );
                }
                if let Err(code) = sink.begin(req.total_len).await {
                    return Self::err_reply(CMD_OTA_START as u8, code, reply_buf);
                }
                let compressed = (req.flags & OTA_FLAG_ZLIB) != 0;
                if compressed && inflater.begin(req.total_len).is_err() {
                    sink.abort().await;
                    return Self::err_reply(
                        CMD_OTA_START as u8,
                        OtaErrorCode::DecompressError,
                        reply_buf,
                    );
                }

                self.active = true;
                self.compressed = compressed;
                self.total_len = req.total_len;
                self.written_len = 0;
                self.expected_sha256 = req.sha256;
                sink.ota_hasher().reset();
                self.next_seq = 0;
                self.unacked = 0;

                let ready = OtaReadyReply {
                    version: OTA_WIRE_VERSION,
                    max_window: OTA_DEFAULT_WINDOW,
                    max_ack_every: self.ack_every,
                    max_frame: self.max_frame,
                    slot_size: sink.slot_size(),
                    flags: OTA_FLAG_ZLIB,
                };
                match encode_ready_reply(&ready, reply_buf) {
                    Ok(n) => OtaAction::Reply(n),
                    Err(_) => OtaAction::None,
                }
            }

            OtaCommand::Data { seq, payload } => {
                if !self.active {
                    return Self::err_reply(CMD_OTA_DATA as u8, OtaErrorCode::BadState, reply_buf);
                }
                if seq != self.next_seq {
                    // Out-of-order or duplicate frame: emit an immediate SACK for the
                    // last contiguous frame so the host retransmits from `next_seq`.
                    let ack = OtaDataAck {
                        highest_seq: self.next_seq.wrapping_sub(1),
                        ack_mask: 0,
                    };
                    self.unacked = 0;
                    return match encode_data_ack(&ack, reply_buf) {
                        Ok(n) => OtaAction::Reply(n),
                        Err(_) => OtaAction::None,
                    };
                }

                let write_res = if self.compressed {
                    self.push_compressed(payload, sink, inflater, stage).await
                } else {
                    self.write_decompressed(payload, sink, stage).await
                };
                if let Err(code) = write_res {
                    self.active = false;
                    inflater.reset();
                    sink.abort().await;
                    return Self::err_reply(CMD_OTA_DATA as u8, code, reply_buf);
                }

                self.next_seq = self.next_seq.wrapping_add(1);
                self.unacked = self.unacked.saturating_add(1);
                if self.unacked >= self.ack_every {
                    self.unacked = 0;
                    let ack = OtaDataAck {
                        highest_seq: seq,
                        ack_mask: 0,
                    };
                    match encode_data_ack(&ack, reply_buf) {
                        Ok(n) => OtaAction::Reply(n),
                        Err(_) => OtaAction::None,
                    }
                } else {
                    OtaAction::None
                }
            }

            OtaCommand::Finish => {
                if !self.active {
                    return Self::err_reply(
                        CMD_OTA_FINISH as u8,
                        OtaErrorCode::BadState,
                        reply_buf,
                    );
                }
                if self.compressed {
                    if let Err(code) = self.flush_compressed(sink, inflater, stage).await {
                        self.active = false;
                        inflater.reset();
                        sink.abort().await;
                        return Self::err_reply(CMD_OTA_FINISH as u8, code, reply_buf);
                    }
                }
                if self.written_len != self.total_len {
                    self.active = false;
                    inflater.reset();
                    sink.abort().await;
                    return Self::err_reply(
                        CMD_OTA_FINISH as u8,
                        OtaErrorCode::LengthMismatch,
                        reply_buf,
                    );
                }
                let digest = sink.ota_hasher().finalize();
                if digest != self.expected_sha256 {
                    self.active = false;
                    inflater.reset();
                    sink.abort().await;
                    return Self::err_reply(
                        CMD_OTA_FINISH as u8,
                        OtaErrorCode::HashMismatch,
                        reply_buf,
                    );
                }
                self.active = false;
                inflater.reset();
                if let Err(code) = sink.finish(stage).await {
                    sink.abort().await;
                    return Self::err_reply(CMD_OTA_FINISH as u8, code, reply_buf);
                }
                match encode_finish_ok(reply_buf) {
                    Ok(n) => OtaAction::RebootAfterReply(n),
                    Err(_) => OtaAction::None,
                }
            }

            OtaCommand::Abort => {
                self.active = false;
                inflater.reset();
                sink.abort().await;
                match encode_abort_ok(reply_buf) {
                    Ok(n) => OtaAction::Reply(n),
                    Err(_) => OtaAction::None,
                }
            }
        }
    }

    async fn write_decompressed<S: OtaSink>(
        &mut self,
        data: &[u8],
        sink: &mut S,
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        if data.is_empty() {
            return Ok(());
        }
        let chunk_len = u32::try_from(data.len()).map_err(|_| OtaErrorCode::LengthMismatch)?;
        let next_len = self
            .written_len
            .checked_add(chunk_len)
            .ok_or(OtaErrorCode::LengthMismatch)?;
        if next_len > self.total_len {
            return Err(OtaErrorCode::LengthMismatch);
        }
        sink.ota_hasher().update(data);
        sink.write_chunk(self.written_len, data, stage).await?;
        self.written_len = next_len;
        Ok(())
    }

    async fn push_compressed<S: OtaSink, I: DirectInflater>(
        &mut self,
        mut input: &[u8],
        sink: &mut S,
        inflater: &mut I,
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        let mut out = [0u8; INFLATE_CHUNK_LEN];
        while !input.is_empty() {
            let res = inflater
                .push_chunk(input, &mut out)
                .map_err(|_| OtaErrorCode::DecompressError)?;
            if res.produced > 0 {
                self.write_decompressed(&out[..res.produced], sink, stage)
                    .await?;
            }
            if res.consumed == 0 && res.produced == 0 {
                return Err(OtaErrorCode::DecompressError);
            }
            input = &input[res.consumed..];
        }
        Ok(())
    }

    async fn flush_compressed<S: OtaSink, I: DirectInflater>(
        &mut self,
        sink: &mut S,
        inflater: &mut I,
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        let mut out = [0u8; INFLATE_CHUNK_LEN];
        loop {
            let produced = inflater
                .finish_chunk(&mut out)
                .map_err(|_| OtaErrorCode::DecompressError)?;
            if produced == 0 {
                break;
            }
            self.write_decompressed(&out[..produced], sink, stage)
                .await?;
        }
        Ok(())
    }

    fn err_reply(op_lo: u8, code: OtaErrorCode, reply_buf: &mut [u8]) -> OtaAction {
        match encode_error_reply(op_lo, code, reply_buf) {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => OtaAction::None,
        }
    }
}

#[cfg(all(target_has_atomic = "32", not(all(test, loom))))]
use core::sync::atomic::{
    AtomicU32 as OtaAtomicU32, AtomicU8 as OtaAtomicU8, Ordering as OtaOrdering,
};
#[cfg(all(target_has_atomic = "32", all(test, loom)))]
use loom::sync::atomic::{
    AtomicU32 as OtaAtomicU32, AtomicU8 as OtaAtomicU8, Ordering as OtaOrdering,
};

/// Single-source-of-truth DFU slot reservation guard shared across concurrent
/// transports (e.g., BLE + Thread) that target the same physical staging slot (`T5`).
///
/// Acquires ownership atomically with a monotonic generation counter before any
/// flash erase begins, fences async erase completions by `(generation, offset)`,
/// holds ownership through `finish()` → reboot, and releases only after `abort()`
/// has drained any in-flight erase work.
#[cfg(target_has_atomic = "32")]
pub struct OtaSlotGuard {
    owner: OtaAtomicU8,
    generation: OtaAtomicU32,
}

#[cfg(target_has_atomic = "32")]
impl OtaSlotGuard {
    #[cfg(not(all(test, loom)))]
    pub const fn new() -> Self {
        Self {
            owner: OtaAtomicU8::new(0),
            generation: OtaAtomicU32::new(0),
        }
    }

    #[cfg(all(test, loom))]
    pub fn new() -> Self {
        Self {
            owner: OtaAtomicU8::new(0),
            generation: OtaAtomicU32::new(0),
        }
    }

    #[cfg(any(all(test, not(loom)), kani))]
    const fn with_generation(generation: u32) -> Self {
        Self {
            owner: OtaAtomicU8::new(0),
            generation: OtaAtomicU32::new(generation),
        }
    }

    /// Reserve the DFU slot for `tag` (`1..=255`). Returns `Some(generation)` on
    /// success, or `None` (`OtaErrorCode::Busy`) if any transport currently owns it.
    pub fn try_acquire(&self, tag: u8) -> Option<u32> {
        if tag == 0 {
            return None;
        }
        self.owner
            .compare_exchange(0, tag, OtaOrdering::AcqRel, OtaOrdering::Acquire)
            .ok()?;
        let gen = self
            .generation
            .fetch_add(1, OtaOrdering::AcqRel)
            .wrapping_add(1);
        Some(gen)
    }

    /// Reserve the DFU slot for `tag` (`1..=255`) and return an RAII
    /// [`OtaSlotLease`] that automatically releases the slot on [`Drop`].
    pub fn try_acquire_lease(&self, tag: u8) -> Option<OtaSlotLease<'_>> {
        let generation = self.try_acquire(tag)?;
        Some(OtaSlotLease {
            guard: self,
            tag,
            generation,
        })
    }

    /// Release the DFU slot iff `(tag, gen)` is still the active owner.
    pub fn release(&self, tag: u8, gen: u32) -> bool {
        if tag == 0 {
            return false;
        }
        if self.owner.load(OtaOrdering::Acquire) != tag
            || self.generation.load(OtaOrdering::Acquire) != gen
        {
            return false;
        }
        self.owner
            .compare_exchange(tag, 0, OtaOrdering::AcqRel, OtaOrdering::Acquire)
            .is_ok()
    }

    /// Returns `true` iff `(tag, gen)` currently owns the slot.
    pub fn is_owned_by(&self, tag: u8, gen: u32) -> bool {
        tag != 0
            && self.owner.load(OtaOrdering::Acquire) == tag
            && self.generation.load(OtaOrdering::Acquire) == gen
    }
}

/// Single-core cooperative DFU slot reservation guard backed by [`core::cell::Cell`].
///
/// Unconditionally available on all targets so host tests and Kani proofs verify
/// the exact state machine used on targets without 32-bit atomic CAS (such as
/// `riscv32imc` / ESP32-C3). Intentionally `!Sync` so `&'static LocalOtaSlotGuard`
/// is `!Send`, statically confining access to a single cooperative executor
/// without `unsafe impl Sync`.
pub struct LocalOtaSlotGuard {
    owner: core::cell::Cell<u8>,
    generation: core::cell::Cell<u32>,
}

impl LocalOtaSlotGuard {
    pub const fn new() -> Self {
        Self {
            owner: core::cell::Cell::new(0),
            generation: core::cell::Cell::new(0),
        }
    }

    #[cfg(any(test, kani))]
    const fn with_generation(generation: u32) -> Self {
        Self {
            owner: core::cell::Cell::new(0),
            generation: core::cell::Cell::new(generation),
        }
    }

    /// Reserve the DFU slot for `tag` (`1..=255`). Returns `Some(generation)` on
    /// success, or `None` if `tag == 0` or another transport currently owns it.
    pub fn try_acquire(&self, tag: u8) -> Option<u32> {
        if tag == 0 || self.owner.get() != 0 {
            return None;
        }
        self.owner.set(tag);
        let gen = self.generation.get().wrapping_add(1);
        self.generation.set(gen);
        Some(gen)
    }

    /// Reserve the DFU slot for `tag` (`1..=255`) and return an RAII
    /// [`LocalOtaSlotLease`] that automatically releases the slot on [`Drop`].
    pub fn try_acquire_lease(&self, tag: u8) -> Option<LocalOtaSlotLease<'_>> {
        let generation = self.try_acquire(tag)?;
        Some(LocalOtaSlotLease {
            guard: self,
            tag,
            generation,
        })
    }

    /// Release the DFU slot iff `(tag, gen)` is still the active owner.
    pub fn release(&self, tag: u8, gen: u32) -> bool {
        if tag == 0 || self.owner.get() != tag || self.generation.get() != gen {
            return false;
        }
        self.owner.set(0);
        true
    }

    /// Returns `true` iff `(tag, gen)` currently owns the slot.
    pub fn is_owned_by(&self, tag: u8, gen: u32) -> bool {
        tag != 0 && self.owner.get() == tag && self.generation.get() == gen
    }
}

impl Default for LocalOtaSlotGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII lease proving exclusive ownership of a [`LocalOtaSlotGuard`] generation (`T5`).
///
/// # Compile-time boundary
///
/// Callers outside `od_device::ota` cannot forge a [`LocalOtaSlotLease`] directly:
///
/// ```compile_fail
/// use od_device::ota::{LocalOtaSlotGuard, LocalOtaSlotLease};
///
/// let guard = LocalOtaSlotGuard::new();
/// let _forged = LocalOtaSlotLease {
///     guard: &guard,
///     tag: 1,
///     generation: 1,
/// };
/// ```
///
/// Compiling twin (acquiring a real [`LocalOtaSlotLease`] through [`LocalOtaSlotGuard::try_acquire_lease`]):
///
/// ```
/// use od_device::ota::LocalOtaSlotGuard;
///
/// let guard = LocalOtaSlotGuard::new();
/// let lease = guard.try_acquire_lease(1).expect("first acquire succeeds");
/// assert_eq!(lease.generation(), 1);
/// assert!(guard.try_acquire_lease(2).is_none());
/// lease.release();
/// let next = guard.try_acquire_lease(2).expect("rival acquires after release");
/// assert_eq!(next.generation(), 2);
/// ```
#[must_use = "dropping a LocalOtaSlotLease immediately releases DFU slot ownership"]
pub struct LocalOtaSlotLease<'a> {
    guard: &'a LocalOtaSlotGuard,
    tag: u8,
    generation: u32,
}

impl LocalOtaSlotLease<'_> {
    /// Monotonic generation token associated with this DFU reservation.
    pub const fn generation(&self) -> u32 {
        self.generation
    }

    /// Build a generation-fenced erase request for `offset` using this lease.
    pub const fn erase_request(&self, offset: u32) -> OtaEraseRequest {
        OtaEraseRequest {
            generation: self.generation,
            offset,
        }
    }

    /// Match an erase worker response against this lease's generation and
    /// `expected_offset`, returning `None` for stale completions.
    pub fn match_erase_response(
        &self,
        resp: OtaEraseResponse,
        expected_offset: u32,
    ) -> Option<Result<(), OtaErrorCode>> {
        resp.matches(self.generation, expected_offset)
    }

    /// Explicitly release DFU slot ownership (equivalent to `drop(self)`).
    pub fn release(self) {}
}

impl Drop for LocalOtaSlotLease<'_> {
    fn drop(&mut self) {
        let _ = self.guard.release(self.tag, self.generation);
    }
}

#[cfg(not(target_has_atomic = "32"))]
pub struct OtaSlotGuard {
    inner: LocalOtaSlotGuard,
}

#[cfg(not(target_has_atomic = "32"))]
impl OtaSlotGuard {
    pub const fn new() -> Self {
        Self {
            inner: LocalOtaSlotGuard::new(),
        }
    }

    /// Reserve the DFU slot for `tag` (`1..=255`) on single-core cooperative
    /// targets without 32-bit atomic CAS (e.g. `riscv32imc`).
    pub fn try_acquire(&self, tag: u8) -> Option<u32> {
        self.inner.try_acquire(tag)
    }

    /// Reserve the DFU slot for `tag` (`1..=255`) and return an RAII
    /// [`OtaSlotLease`] that automatically releases the slot on [`Drop`].
    pub fn try_acquire_lease(&self, tag: u8) -> Option<OtaSlotLease<'_>> {
        let generation = self.try_acquire(tag)?;
        Some(OtaSlotLease {
            guard: self,
            tag,
            generation,
        })
    }

    /// Release the DFU slot iff `(tag, gen)` is still the active owner.
    pub fn release(&self, tag: u8, gen: u32) -> bool {
        self.inner.release(tag, gen)
    }

    /// Returns `true` iff `(tag, gen)` currently owns the slot.
    pub fn is_owned_by(&self, tag: u8, gen: u32) -> bool {
        self.inner.is_owned_by(tag, gen)
    }
}

impl Default for OtaSlotGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII lease proving exclusive ownership of an [`OtaSlotGuard`] generation (`T5`).
///
/// Dropping the lease releases the DFU slot automatically so early `?` returns
/// or cancelled async futures during `begin()` cannot strand OTA ownership.
/// Callers with an in-flight background erase must drain that erase *before*
/// dropping the lease (e.g., in `abort()`).
///
/// # Compile-time boundary
///
/// Callers outside `od_device::ota` cannot forge an [`OtaSlotLease`] directly:
///
/// ```compile_fail
/// use od_device::ota::{OtaSlotGuard, OtaSlotLease};
///
/// let guard = OtaSlotGuard::new();
/// let _forged = OtaSlotLease {
///     guard: &guard,
///     tag: 1,
///     generation: 1,
/// };
/// ```
///
/// Compiling twin (acquiring a real [`OtaSlotLease`] through [`OtaSlotGuard::try_acquire_lease`]):
///
/// ```
/// use od_device::ota::OtaSlotGuard;
///
/// let guard = OtaSlotGuard::new();
/// let lease = guard.try_acquire_lease(1).expect("first acquire succeeds");
/// assert_eq!(lease.generation(), 1);
/// assert_eq!(lease.erase_request(4096).offset, 4096);
/// assert!(guard.try_acquire_lease(2).is_none());
/// lease.release();
/// let next = guard.try_acquire_lease(2).expect("rival acquires after release");
/// assert_eq!(next.generation(), 2);
/// ```
#[must_use = "dropping an OtaSlotLease immediately releases DFU slot ownership"]
pub struct OtaSlotLease<'a> {
    guard: &'a OtaSlotGuard,
    tag: u8,
    generation: u32,
}

impl OtaSlotLease<'_> {
    /// Monotonic generation token associated with this DFU reservation.
    pub const fn generation(&self) -> u32 {
        self.generation
    }

    /// Build a generation-fenced erase request for `offset` using this lease.
    pub const fn erase_request(&self, offset: u32) -> OtaEraseRequest {
        OtaEraseRequest {
            generation: self.generation,
            offset,
        }
    }

    /// Match an erase worker response against this lease's generation and
    /// `expected_offset`, returning `None` for stale completions.
    pub fn match_erase_response(
        &self,
        resp: OtaEraseResponse,
        expected_offset: u32,
    ) -> Option<Result<(), OtaErrorCode>> {
        resp.matches(self.generation, expected_offset)
    }

    /// Explicitly release DFU slot ownership (equivalent to `drop(self)`).
    pub fn release(self) {}
}

impl Drop for OtaSlotLease<'_> {
    fn drop(&mut self) {
        let _ = self.guard.release(self.tag, self.generation);
    }
}

/// Generation- and page-fenced erase request sent to a background DFU erase worker (`T5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaEraseRequest {
    pub generation: u32,
    pub offset: u32,
}

/// Generation- and page-fenced erase completion returned by a background DFU erase worker (`T5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaEraseResponse {
    pub generation: u32,
    pub offset: u32,
    pub result: Result<(), OtaErrorCode>,
}

impl OtaEraseResponse {
    /// Returns `Some(result)` iff `(generation, offset)` matches the active
    /// erase request owned by the waiting `OtaSink` (`T5`).
    pub const fn matches(
        self,
        expected_generation: u32,
        expected_offset: u32,
    ) -> Option<Result<(), OtaErrorCode>> {
        if self.generation == expected_generation && self.offset == expected_offset {
            Some(self.result)
        } else {
            None
        }
    }
}

/// Single-source-of-truth OTA frame dispatcher shared across BLE (`od-device-ble`)
/// and IP/Thread/Wi-Fi (`od-device-net`).
///
/// Returns `None` when `frame` is not an OTA opcode (`0x00A0..=0x00A3`).
/// Otherwise acquires `device.inflater_mut()` (or encodes `OtaErrorCode::Busy`
/// if an image upload currently owns it), resets `config_writer`, and delegates
/// to [`OtaReceiver::handle_frame`].
#[cfg(feature = "ota-rodie")]
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_ota_frame<const CAPACITY: usize, O: OtaSink>(
    frame: &[u8],
    device: &mut crate::SharedDevice<CAPACITY>,
    ota_rx: &mut OtaReceiver,
    ota_sink: &mut O,
    config_writer: &mut crate::storage::ConfigWriteReassembler,
    session_scratch: &mut [u8],
    allow_write: bool,
    ota_reply: &mut [u8],
) -> Option<OtaAction> {
    if !od_ota::wire::is_ota_command_frame(frame) {
        return None;
    }
    let Some(inflater) = device.inflater_mut() else {
        return Some(OtaReceiver::err_reply(
            frame[1],
            OtaErrorCode::Busy,
            ota_reply,
        ));
    };
    config_writer.reset();
    Some(
        ota_rx
            .handle_frame(
                frame,
                ota_sink,
                inflater,
                session_scratch,
                allow_write,
                ota_reply,
            )
            .await,
    )
}

#[cfg(all(test, not(loom), feature = "ota-rodie"))]
mod tests {
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use od_crypto_rust::sha256::Sha256;
    fn sha256(data: &[u8]) -> [u8; SHA256_LEN] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize()
    }
    use od_ota::wire::{
        decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaReply,
        OtaStartRequest,
    };

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("sync test future returned Pending"),
        }
    }

    struct MemOtaSink {
        target: OtaTarget,
        buf: [u8; 1024],
        len: usize,
        finished: bool,
        aborted: bool,
        hasher: Sha256,
    }

    impl MemOtaSink {
        fn new(target: OtaTarget) -> Self {
            Self {
                target,
                buf: [0u8; 1024],
                len: 0,
                finished: false,
                aborted: false,
                hasher: Sha256::new(),
            }
        }
    }

    impl OtaSink for MemOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            Some(self.target)
        }

        fn slot_size(&self) -> u32 {
            self.buf.len() as u32
        }

        fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
            &mut self.hasher
        }

        async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
            self.len = total_len as usize;
            self.buf[..self.len].fill(0xFF);
            self.finished = false;
            self.aborted = false;
            Ok(())
        }

        async fn write_chunk(
            &mut self,
            offset: u32,
            data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            let start = offset as usize;
            let end = start + data.len();
            self.buf[start..end].copy_from_slice(data);
            Ok(())
        }

        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            self.finished = true;
            Ok(())
        }

        async fn abort(&mut self) {
            self.aborted = true;
        }
    }

    #[test]
    fn raw_ota_succeeds_and_verifies_sha256() {
        let image = [0x5Au8; 300];
        let mut sink = MemOtaSink::new(OtaTarget::Nrf52840);
        let mut rx = OtaReceiver::default();
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
        let mut cmd = [0u8; 128];
        let mut reply = [0u8; 64];
        let mut stage = [0u8; 256];

        let req = OtaStartRequest {
            total_len: image.len() as u32,
            sha256: sha256(&image),
            flags: 0,
            target: OtaTarget::Nrf52840,
        };
        let n = encode_start(&req, &mut cmd).unwrap();
        let act = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let OtaAction::Reply(rlen) = act else {
            panic!("expected Ready reply, got {act:?}");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));

        for (seq, chunk) in image.chunks(60).enumerate() {
            let n = encode_data(seq as u8, chunk, &mut cmd).unwrap();
            let act = block_on(rx.handle_frame(
                &cmd[..n],
                &mut sink,
                &mut inflater,
                &mut stage,
                true,
                &mut reply,
            ));
            if seq == 3 {
                let OtaAction::Reply(rlen) = act else {
                    panic!("expected SACK on 4th frame");
                };
                assert_eq!(
                    decode_reply(&reply[..rlen]).unwrap(),
                    OtaReply::DataAck(OtaDataAck {
                        highest_seq: 3,
                        ack_mask: 0
                    })
                );
            } else {
                assert_eq!(act, OtaAction::None);
            }
        }

        let n = encode_finish(&mut cmd).unwrap();
        let act = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let OtaAction::RebootAfterReply(rlen) = act else {
            panic!("expected RebootAfterReply, got {act:?}");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::FinishOk);
        assert!(sink.finished);
        assert_eq!(&sink.buf[..image.len()], &image);
    }

    #[test]
    fn rejects_low_battery_target_mismatch_and_hash_mismatch() {
        let image = [0xA5u8; 64];
        let mut sink = MemOtaSink::new(OtaTarget::Esp32C3);
        let mut rx = OtaReceiver::default();
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
        let mut cmd = [0u8; 128];
        let mut reply = [0u8; 64];
        let mut stage = [0u8; 256];

        // Low battery
        let req = OtaStartRequest {
            total_len: image.len() as u32,
            sha256: sha256(&image),
            flags: 0,
            target: OtaTarget::Esp32C3,
        };
        let n = encode_start(&req, &mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            false,
            &mut reply,
        )) else {
            panic!("expected error reply");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_START as u8,
                code: OtaErrorCode::LowBattery
            }
        );

        // Target mismatch
        let bad_target = OtaStartRequest {
            target: OtaTarget::Nrf52840,
            ..req
        };
        let n = encode_start(&bad_target, &mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected error reply");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_START as u8,
                code: OtaErrorCode::TargetMismatch
            }
        );

        // Hash mismatch
        let mut bad_hash = sha256(&image);
        bad_hash[0] ^= 0xFF;
        let bad_req = OtaStartRequest {
            sha256: bad_hash,
            ..req
        };
        let n = encode_start(&bad_req, &mut cmd).unwrap();
        let _ = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let n = encode_data(0, &image, &mut cmd).unwrap();
        let _ = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let n = encode_finish(&mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected error reply");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_FINISH as u8,
                code: OtaErrorCode::HashMismatch
            }
        );
        assert!(sink.aborted);
        assert!(!sink.finished);

        // Abort command
        let n = encode_abort(&mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected abort reply");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::AbortOk);
    }

    #[test]
    fn custom_ota_hasher_routes_verification_and_rejects_mismatch() {
        struct CountingHasher {
            inner: Sha256,
            resets: usize,
            bytes_hashed: usize,
            finalizes: usize,
        }
        impl OtaHasher for CountingHasher {
            fn reset(&mut self) {
                self.resets += 1;
                self.inner.reset();
            }
            fn update(&mut self, data: &[u8]) {
                self.bytes_hashed += data.len();
                self.inner.update(data);
            }
            fn finalize(&mut self) -> [u8; SHA256_LEN] {
                self.finalizes += 1;
                OtaHasher::finalize(&mut self.inner)
            }
        }
        struct HasherSink {
            inner: MemOtaSink,
            hasher: CountingHasher,
        }
        impl OtaSink for HasherSink {
            fn target(&self) -> Option<OtaTarget> {
                self.inner.target()
            }
            fn slot_size(&self) -> u32 {
                self.inner.slot_size()
            }
            async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
                self.inner.begin(total_len).await
            }
            async fn write_chunk(
                &mut self,
                offset: u32,
                data: &[u8],
                stage: &mut [u8],
            ) -> Result<(), OtaErrorCode> {
                self.inner.write_chunk(offset, data, stage).await
            }
            async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
                self.inner.finish(stage).await
            }
            async fn abort(&mut self) {
                self.inner.abort().await;
            }
            fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
                &mut self.hasher
            }
        }

        let image = b"hardware-sha256-ota-verification-payload";
        let mut sink = HasherSink {
            inner: MemOtaSink::new(OtaTarget::Esp32C3),
            hasher: CountingHasher {
                inner: Sha256::new(),
                resets: 0,
                bytes_hashed: 0,
                finalizes: 0,
            },
        };
        let mut rx = OtaReceiver::default();
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
        let mut stage = [0u8; 64];
        let mut cmd = [0u8; 256];
        let mut reply = [0u8; 64];

        // Positive path: valid digest succeeds and invokes custom OtaHasher.
        let req = OtaStartRequest {
            total_len: image.len() as u32,
            sha256: sha256(image),
            flags: 0,
            target: OtaTarget::Esp32C3,
        };
        let n = encode_start(&req, &mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected ready reply");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));
        let n = encode_data(0, image, &mut cmd).unwrap();
        let _ = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let n = encode_finish(&mut cmd).unwrap();
        let OtaAction::RebootAfterReply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected reboot after valid finish");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::FinishOk);
        assert_eq!(sink.hasher.resets, 1);
        assert_eq!(sink.hasher.bytes_hashed, image.len());
        assert_eq!(sink.hasher.finalizes, 1);

        // Negative path: mismatched digest is rejected as HashMismatch.
        let mut bad_hash = sha256(image);
        bad_hash[0] ^= 0x01;
        let bad_req = OtaStartRequest {
            sha256: bad_hash,
            ..req
        };
        let n = encode_start(&bad_req, &mut cmd).unwrap();
        let _ = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let n = encode_data(0, image, &mut cmd).unwrap();
        let _ = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));
        let n = encode_finish(&mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(rx.handle_frame(
            &cmd[..n],
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        )) else {
            panic!("expected error reply");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_FINISH as u8,
                code: OtaErrorCode::HashMismatch,
            }
        );
        assert_eq!(sink.hasher.resets, 2);
        assert_eq!(sink.hasher.finalizes, 2);
    }

    #[test]
    fn confirm_ota_retries_transient_failures_and_distinguishes_outcomes() {
        // Immediate settled outcomes do not retry.
        for settled in [
            OtaConfirmOutcome::Confirmed,
            OtaConfirmOutcome::AlreadyValid,
            OtaConfirmOutcome::FactoryOnly,
        ] {
            let mut calls = 0u8;
            let out = confirm_ota_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, || {
                calls += 1;
                settled
            });
            assert_eq!(out, settled);
            assert!(out.is_settled());
            assert_eq!(calls, 1);
        }

        // Transient metadata read/write failures succeed on retry within the bound.
        let mut calls = 0u8;
        let out = confirm_ota_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, || {
            calls += 1;
            if calls < 3 {
                OtaConfirmOutcome::Failed
            } else {
                OtaConfirmOutcome::Confirmed
            }
        });
        assert_eq!(out, OtaConfirmOutcome::Confirmed);
        assert_eq!(calls, 3);

        // Persistent metadata read/write failures exhaust the bound and report Failed.
        let mut calls = 0u8;
        let out = confirm_ota_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, || {
            calls += 1;
            OtaConfirmOutcome::Failed
        });
        assert_eq!(out, OtaConfirmOutcome::Failed);
        assert!(!out.is_settled());
        assert_eq!(calls, OTA_CONFIRM_MAX_ATTEMPTS);

        // Async retry helper mirrors sync behavior.
        let mut async_calls = 0u8;
        let out = block_on(confirm_ota_async_with_retries(
            OTA_CONFIRM_MAX_ATTEMPTS,
            async || {
                async_calls += 1;
                if async_calls == 1 {
                    OtaConfirmOutcome::Failed
                } else {
                    OtaConfirmOutcome::AlreadyValid
                }
            },
        ));
        assert_eq!(out, OtaConfirmOutcome::AlreadyValid);
        assert_eq!(async_calls, 2);
    }

    #[test]
    fn partitioned_ota_confirmation_distinguishes_factory_only_from_corrupt_or_malformed_tables() {
        fn build_summary(factory: bool, ota_data: u8, slots: &[u8]) -> OtaPartitionSummary {
            let mut s = OtaPartitionSummary::new();
            if factory {
                s.record_factory_app();
            }
            for _ in 0..ota_data {
                s.record_ota_data();
            }
            for &slot in slots {
                s.record_ota_slot(slot);
            }
            s
        }

        // 1. Valid factory-only table settles immediately without calling confirm_dual_slot.
        let mut inspect_calls = 0u8;
        let mut confirm_calls = 0u8;
        let out = confirm_partitioned_ota_with_retries(
            OTA_CONFIRM_MAX_ATTEMPTS,
            || {
                inspect_calls += 1;
                Ok(build_summary(true, 0, &[]).classify())
            },
            || {
                confirm_calls += 1;
                OtaConfirmOutcome::Confirmed
            },
        );
        assert_eq!(out, OtaConfirmOutcome::FactoryOnly);
        assert!(out.is_settled());
        assert_eq!(inspect_calls, 1);
        assert_eq!(confirm_calls, 0);

        // 2. Transient invalid checksum (Err) followed by valid pending dual-slot table
        //    retries and confirms the image.
        let mut inspect_calls = 0u8;
        let mut confirm_calls = 0u8;
        let out = confirm_partitioned_ota_with_retries(
            OTA_CONFIRM_MAX_ATTEMPTS,
            || {
                inspect_calls += 1;
                if inspect_calls == 1 {
                    Err(())
                } else {
                    Ok(build_summary(false, 1, &[0, 1]).classify())
                }
            },
            || {
                confirm_calls += 1;
                OtaConfirmOutcome::Confirmed
            },
        );
        assert_eq!(out, OtaConfirmOutcome::Confirmed);
        assert!(out.is_settled());
        assert_eq!(inspect_calls, 2);
        assert_eq!(confirm_calls, 1);

        // Also accept contiguous multi-slot layouts up to all 16 slots (ota_0..=ota_15).
        assert_eq!(
            build_summary(false, 1, &[0, 1, 2]).classify(),
            OtaPartitionLayout::DualSlot
        );
        assert_eq!(
            build_summary(
                false,
                1,
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
            )
            .classify(),
            OtaPartitionLayout::DualSlot
        );

        // 3. Persistent invalid table checksum exhausts retries and remains unsettled (retryable).
        let mut inspect_calls = 0u8;
        let out = confirm_partitioned_ota_with_retries(
            OTA_CONFIRM_MAX_ATTEMPTS,
            || {
                inspect_calls += 1;
                Err(())
            },
            || OtaConfirmOutcome::Confirmed,
        );
        assert_eq!(out, OtaConfirmOutcome::Failed);
        assert!(!out.is_settled());
        assert_eq!(inspect_calls, OTA_CONFIRM_MAX_ATTEMPTS);

        // 4. Malformed layouts: missing factory (data-only), incomplete slots, missing OTA data,
        //    sparse slot IDs ({0, 2}, {1, 2}), duplicate slot IDs ({0, 0, 1}), duplicate OTA data,
        //    and out-of-range slot indices must all fail and remain retryable.
        let malformed_cases: &[(bool, u8, &[u8])] = &[
            (false, 0, &[]),         // data-only (no factory app, no OTA slots)
            (false, 1, &[]),         // OTA data without OTA slots
            (false, 1, &[0]),        // single OTA slot
            (false, 0, &[0, 1]),     // OTA slots without OTA data
            (false, 1, &[0, 2]),     // sparse slot IDs (missing ota_1)
            (false, 1, &[1, 2]),     // missing ota_0
            (false, 1, &[0, 0, 1]),  // duplicate ota_0
            (false, 2, &[0, 1]),     // duplicate OTA data
            (false, 1, &[0, 1, 16]), // out-of-range slot index
        ];
        for &(factory, ota_data, slots) in malformed_cases {
            assert_eq!(
                build_summary(factory, ota_data, slots).classify(),
                OtaPartitionLayout::Malformed,
                "case factory={factory} ota_data={ota_data} slots={slots:?}"
            );
            let mut calls = 0u8;
            let out = confirm_partitioned_ota_with_retries(
                OTA_CONFIRM_MAX_ATTEMPTS,
                || {
                    calls += 1;
                    Ok(build_summary(factory, ota_data, slots).classify())
                },
                || OtaConfirmOutcome::Confirmed,
            );
            assert_eq!(out, OtaConfirmOutcome::Failed);
            assert!(!out.is_settled());
            assert_eq!(calls, OTA_CONFIRM_MAX_ATTEMPTS);
        }
    }

    #[test]
    fn t5_ota_slot_guard_reserves_across_transports_and_fences_stale_generations() {
        let guard = OtaSlotGuard::new();
        assert_eq!(guard.try_acquire(0), None, "tag 0 is reserved for idle");

        // 1. BLE (tag 1) acquires slot -> Thread (tag 2) gets None (Busy).
        let gen_a = guard.try_acquire(1).expect("BLE acquires free slot");
        assert!(guard.is_owned_by(1, gen_a));
        assert_eq!(
            guard.try_acquire(2),
            None,
            "Thread must be rejected while BLE owns slot"
        );
        assert!(
            !guard.release(2, gen_a),
            "wrong tag cannot release BLE slot"
        );
        assert!(
            !guard.release(1, gen_a + 1),
            "wrong generation cannot release slot"
        );

        // 2. Abort cleanup releases slot -> Thread (tag 2) acquires a strictly newer generation.
        assert!(guard.release(1, gen_a));
        let gen_b = guard
            .try_acquire(2)
            .expect("Thread acquires after BLE abort");
        assert_ne!(gen_a, gen_b);
        assert!(guard.is_owned_by(2, gen_b));
        assert_eq!(
            guard.try_acquire(1),
            None,
            "BLE must be rejected while Thread owns slot"
        );

        // 3. Stale erase completion from gen_a does not match Thread's active (gen_b, offset).
        let stale_resp = OtaEraseResponse {
            generation: gen_a,
            offset: 0,
            result: Ok(()),
        };
        assert_ne!(stale_resp.generation, gen_b);

        // 4. Release Thread slot cleanly.
        assert!(guard.release(2, gen_b));
        assert!(!guard.is_owned_by(2, gen_b));
    }

    #[test]
    fn t5_interleaved_transports_and_abort_draining_with_fake_flash() {
        use core::cell::RefCell;
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn noop_waker() -> Waker {
            fn no_op(_: *const ()) {}
            fn clone(p: *const ()) -> RawWaker {
                RawWaker::new(p, &VTABLE)
            }
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
            unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
        }

        struct TrackingFlash {
            buf: [u8; 32],
            erases: usize,
            writes: usize,
            aborts: usize,
            marked_updated: bool,
            active_ops: usize,
            max_active_ops: usize,
            last_writer: Option<&'static str>,
            pending_erase: Option<OtaEraseRequest>,
            erase_response: Option<OtaEraseResponse>,
        }
        struct GuardedFakeOtaSink<'a> {
            tag: &'static str,
            owner_tag: u8,
            guard: &'a OtaSlotGuard,
            held_gen: Option<u32>,
            erase_pending: bool,
            next_erase: u32,
            inner: &'a RefCell<TrackingFlash>,
            hasher: Sha256,
        }
        impl GuardedFakeOtaSink<'_> {
            async fn wait_for_erase(&mut self) -> Result<(), OtaErrorCode> {
                if !self.erase_pending {
                    return Ok(());
                }
                let expected_gen = self.held_gen.ok_or(OtaErrorCode::BadState)?;
                let expected_offset = self.next_erase;
                let res = core::future::poll_fn(|_| {
                    let mut st = self.inner.borrow_mut();
                    let Some(resp) = st.erase_response.take() else {
                        return Poll::Pending;
                    };
                    if let Some(matched) = resp.matches(expected_gen, expected_offset) {
                        st.active_ops += 1;
                        st.max_active_ops = st.max_active_ops.max(st.active_ops);
                        if matched.is_ok() {
                            st.buf.fill(0xFF);
                        }
                        st.active_ops -= 1;
                        Poll::Ready(matched)
                    } else {
                        // Drop stale/mismatched completion and remain pending (`T5`).
                        Poll::Pending
                    }
                })
                .await;
                self.erase_pending = false;
                res?;
                self.next_erase += 32;
                Ok(())
            }
        }
        impl OtaSink for GuardedFakeOtaSink<'_> {
            fn target(&self) -> Option<OtaTarget> {
                Some(OtaTarget::Nrf52840)
            }
            fn slot_size(&self) -> u32 {
                32
            }
            fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
                &mut self.hasher
            }
            async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
                let Some(gen_id) = self.guard.try_acquire(self.owner_tag) else {
                    return Err(OtaErrorCode::Busy);
                };
                if self.inner.borrow().marked_updated {
                    self.guard.release(self.owner_tag, gen_id);
                    return Err(OtaErrorCode::BadState);
                }
                self.held_gen = Some(gen_id);
                self.next_erase = 0;
                self.erase_pending = true;
                let mut st = self.inner.borrow_mut();
                st.erases += 1;
                st.last_writer = Some(self.tag);
                st.pending_erase = Some(OtaEraseRequest {
                    generation: gen_id,
                    offset: 0,
                });
                Ok(())
            }
            async fn write_chunk(
                &mut self,
                offset: u32,
                data: &[u8],
                _stage: &mut [u8],
            ) -> Result<(), OtaErrorCode> {
                let Some(gen_id) = self.held_gen else {
                    return Err(OtaErrorCode::BadState);
                };
                if !self.guard.is_owned_by(self.owner_tag, gen_id) {
                    return Err(OtaErrorCode::Busy);
                }
                self.wait_for_erase().await?;
                let mut st = self.inner.borrow_mut();
                st.active_ops += 1;
                st.max_active_ops = st.max_active_ops.max(st.active_ops);
                st.writes += 1;
                st.last_writer = Some(self.tag);
                let start = offset as usize;
                st.buf[start..start + data.len()].copy_from_slice(data);
                st.active_ops -= 1;
                Ok(())
            }
            async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
                self.wait_for_erase().await?;
                // Match production `NrfOtaSink::finish`: mark updated and RETAIN
                // `OtaSlotGuard` ownership until reboot so a rival transport
                // cannot erase the newly staged image (`T5` + `T14`).
                self.inner.borrow_mut().marked_updated = true;
                Ok(())
            }
            async fn abort(&mut self) {
                let _ = self.wait_for_erase().await;
                if let Some(gen_id) = self.held_gen.take() {
                    assert!(self.guard.release(self.owner_tag, gen_id));
                    self.inner.borrow_mut().aborts += 1;
                }
            }
        }

        let guard = OtaSlotGuard::new();
        let flash = RefCell::new(TrackingFlash {
            buf: [0x00; 32],
            erases: 0,
            writes: 0,
            aborts: 0,
            marked_updated: false,
            active_ops: 0,
            max_active_ops: 0,
            last_writer: None,
            pending_erase: None,
            erase_response: None,
        });
        let mut ble_sink = GuardedFakeOtaSink {
            tag: "ble",
            owner_tag: 1,
            guard: &guard,
            held_gen: None,
            erase_pending: false,
            next_erase: 0,
            inner: &flash,
            hasher: Sha256::new(),
        };
        let mut thread_sink = GuardedFakeOtaSink {
            tag: "thread",
            owner_tag: 2,
            guard: &guard,
            held_gen: None,
            erase_pending: false,
            next_erase: 0,
            inner: &flash,
            hasher: Sha256::new(),
        };
        let mut ble_rx = OtaReceiver::default();
        let mut thread_rx = OtaReceiver::default();
        let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
        let mut stage_ble = [0u8; 16];
        let mut stage_thread = [0u8; 16];
        let mut cmd = [0u8; 128];
        let mut reply = [0u8; 64];

        let payload_ble = [0xAAu8; 8];
        let payload_thread = [0x55u8; 8];
        let hash_ble = sha256(&payload_ble);
        let hash_thread = sha256(&payload_thread);

        // 1. BLE starts OTA: schedules background erase (gen 1, offset 0) which stays paused.
        let n_start_ble = encode_start(
            &OtaStartRequest {
                total_len: payload_ble.len() as u32,
                sha256: hash_ble,
                flags: 0,
                target: OtaTarget::Nrf52840,
            },
            &mut cmd,
        )
        .unwrap();
        let OtaAction::Reply(rlen) = block_on(ble_rx.handle_frame(
            &cmd[..n_start_ble],
            &mut ble_sink,
            &mut inflater,
            &mut stage_ble,
            true,
            &mut reply,
        )) else {
            panic!("expected BLE start reply");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));
        assert!(ble_rx.is_active());
        assert_eq!(flash.borrow().erases, 1);
        assert_eq!(
            flash.borrow().pending_erase,
            Some(OtaEraseRequest {
                generation: 1,
                offset: 0,
            })
        );

        // 2. While BLE owns the slot with a paused erase, Thread is rejected with Busy (1 erase total).
        let mut cmd_thread = [0u8; 128];
        let n_start_thread = encode_start(
            &OtaStartRequest {
                total_len: payload_thread.len() as u32,
                sha256: hash_thread,
                flags: 0,
                target: OtaTarget::Nrf52840,
            },
            &mut cmd_thread,
        )
        .unwrap();
        let OtaAction::Reply(rlen) = block_on(thread_rx.handle_frame(
            &cmd_thread[..n_start_thread],
            &mut thread_sink,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        )) else {
            panic!("expected Thread busy reply");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_START as u8,
                code: OtaErrorCode::Busy,
            }
        );
        assert_eq!(flash.borrow().erases, 1);
        block_on(thread_rx.abort_if_active(&mut thread_sink));
        assert_eq!(flash.borrow().aborts, 0);

        // 3. BLE aborts while erase is STILL paused in flight: abort must suspend (`Pending`)
        //    and keep `OtaSlotGuard` locked so Thread is STILL rejected with Busy!
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        {
            let mut abort_fut = core::pin::pin!(ble_rx.abort_if_active(&mut ble_sink));
            assert!(abort_fut.as_mut().poll(&mut cx).is_pending());

            let OtaAction::Reply(rlen) = block_on(thread_rx.handle_frame(
                &cmd_thread[..n_start_thread],
                &mut thread_sink,
                &mut inflater,
                &mut stage_thread,
                true,
                &mut reply,
            )) else {
                panic!("expected Thread busy while BLE abort drains paused erase");
            };
            assert_eq!(
                decode_reply(&reply[..rlen]).unwrap(),
                OtaReply::Error {
                    op_lo: CMD_OTA_START as u8,
                    code: OtaErrorCode::Busy,
                }
            );
            assert_eq!(flash.borrow().erases, 1);

            // Deliver BLE's outstanding erase completion -> abort finishes and releases slot.
            flash.borrow_mut().erase_response = Some(OtaEraseResponse {
                generation: 1,
                offset: 0,
                result: Ok(()),
            });
            assert!(abort_fut.as_mut().poll(&mut cx).is_ready());
        }
        assert!(!ble_rx.is_active());
        assert_eq!(flash.borrow().aborts, 1);

        // 4. Thread now starts (gen 2, paused erase). Inject a stale gen-1 erase error and
        //    prove Thread ignores it, completes on gen-2 erase, and RETAINS slot on finish!
        let OtaAction::Reply(rlen) = block_on(thread_rx.handle_frame(
            &cmd_thread[..n_start_thread],
            &mut thread_sink,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        )) else {
            panic!("expected Thread start reply after BLE abort drained");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));
        assert_eq!(flash.borrow().erases, 2);

        let n_data_thread = encode_data(0, &payload_thread, &mut cmd_thread).unwrap();
        {
            let mut write_fut = core::pin::pin!(thread_rx.handle_frame(
                &cmd_thread[..n_data_thread],
                &mut thread_sink,
                &mut inflater,
                &mut stage_thread,
                true,
                &mut reply,
            ));
            // Stale gen-1 failure arrives late -> ignored, write stays Pending!
            flash.borrow_mut().erase_response = Some(OtaEraseResponse {
                generation: 1,
                offset: 0,
                result: Err(OtaErrorCode::FlashError),
            });
            assert!(write_fut.as_mut().poll(&mut cx).is_pending());

            // Real gen-2 completion arrives -> write succeeds!
            flash.borrow_mut().erase_response = Some(OtaEraseResponse {
                generation: 2,
                offset: 0,
                result: Ok(()),
            });
            assert!(matches!(
                write_fut.as_mut().poll(&mut cx),
                Poll::Ready(OtaAction::None)
            ));
        }

        let n = encode_finish(&mut cmd_thread).unwrap();
        let OtaAction::RebootAfterReply(rlen) = block_on(thread_rx.handle_frame(
            &cmd_thread[..n],
            &mut thread_sink,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        )) else {
            panic!("expected Thread finish RebootAfterReply");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::FinishOk);
        assert!(!thread_rx.is_active());
        assert!(flash.borrow().marked_updated);
        assert_eq!(&flash.borrow().buf[..8], &payload_thread);
        assert_eq!(flash.borrow().max_active_ops, 1);

        // Post-finish invariant: BLE cannot overwrite a marked slot before reboot!
        let OtaAction::Reply(rlen) = block_on(ble_rx.handle_frame(
            &cmd[..n_start_ble],
            &mut ble_sink,
            &mut inflater,
            &mut stage_ble,
            true,
            &mut reply,
        )) else {
            panic!("expected BLE busy after Thread finish");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_START as u8,
                code: OtaErrorCode::Busy,
            }
        );
        assert_eq!(&flash.borrow().buf[..8], &payload_thread);

        // 5. Reverse transport order on a second independent device: Thread starts while BLE
        //    is Busy, only 1 erase occurs, and Thread finishes byte-exact.
        let guard2 = OtaSlotGuard::new();
        let flash2 = RefCell::new(TrackingFlash {
            buf: [0x00; 32],
            erases: 0,
            writes: 0,
            aborts: 0,
            marked_updated: false,
            active_ops: 0,
            max_active_ops: 0,
            last_writer: None,
            pending_erase: None,
            erase_response: Some(OtaEraseResponse {
                generation: 1,
                offset: 0,
                result: Ok(()),
            }),
        });
        let mut thread_sink2 = GuardedFakeOtaSink {
            tag: "thread",
            owner_tag: 2,
            guard: &guard2,
            held_gen: None,
            erase_pending: false,
            next_erase: 0,
            inner: &flash2,
            hasher: Sha256::new(),
        };
        let mut ble_sink2 = GuardedFakeOtaSink {
            tag: "ble",
            owner_tag: 1,
            guard: &guard2,
            held_gen: None,
            erase_pending: false,
            next_erase: 0,
            inner: &flash2,
            hasher: Sha256::new(),
        };
        let mut thread_rx2 = OtaReceiver::default();
        let mut ble_rx2 = OtaReceiver::default();
        let n_start_thread2 = encode_start(
            &OtaStartRequest {
                total_len: payload_thread.len() as u32,
                sha256: hash_thread,
                flags: 0,
                target: OtaTarget::Nrf52840,
            },
            &mut cmd_thread,
        )
        .unwrap();
        let OtaAction::Reply(rlen) = block_on(thread_rx2.handle_frame(
            &cmd_thread[..n_start_thread2],
            &mut thread_sink2,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        )) else {
            panic!("expected Thread2 start reply");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));
        let OtaAction::Reply(rlen) = block_on(ble_rx2.handle_frame(
            &cmd[..n_start_ble],
            &mut ble_sink2,
            &mut inflater,
            &mut stage_ble,
            true,
            &mut reply,
        )) else {
            panic!("expected BLE busy while Thread active");
        };
        assert_eq!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Error {
                op_lo: CMD_OTA_START as u8,
                code: OtaErrorCode::Busy,
            }
        );
        assert_eq!(flash2.borrow().erases, 1);
        let n_data_thread2 = encode_data(0, &payload_thread, &mut cmd_thread).unwrap();
        let _ = block_on(thread_rx2.handle_frame(
            &cmd_thread[..n_data_thread2],
            &mut thread_sink2,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        ));
        let n_fin = encode_finish(&mut cmd_thread).unwrap();
        let OtaAction::RebootAfterReply(_) = block_on(thread_rx2.handle_frame(
            &cmd_thread[..n_fin],
            &mut thread_sink2,
            &mut inflater,
            &mut stage_thread,
            true,
            &mut reply,
        )) else {
            panic!("expected Thread2 RebootAfterReply");
        };
        assert_eq!(flash2.borrow().erases, 1);
        assert_eq!(&flash2.borrow().buf[..8], &payload_thread);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use od_ota::wire::{
        decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaReply,
        OtaStartRequest, RESP_OTA_ERR_PREFIX,
    };
    use od_proto::direct_receiver::{InflateChunkResult, InflateError};

    /// Prove that [`OtaPartitionSummary::classify`] accepts `FactoryOnly` iff there is a factory
    /// app with zero OTA data/slots and no malformed entries, accepts `DualSlot` iff there is
    /// exactly one OTA data partition plus >= 2 distinct contiguous slots `0..k`, and classifies
    /// every corrupt, sparse, duplicate, or out-of-range table as `Malformed`.
    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_ota_partition_summary_classification_invariants() {
        let mut summary = OtaPartitionSummary::new();

        let has_factory: bool = kani::any();
        if has_factory {
            summary.record_factory_app();
        }
        let ota_data_entries: u8 = kani::any();
        kani::assume(ota_data_entries <= 3);
        for _ in 0..ota_data_entries {
            summary.record_ota_data();
        }

        let slot_entries: u8 = kani::any();
        kani::assume(slot_entries <= 4);
        let mut ref_mask: u16 = 0;
        let mut ref_bad = false;
        let mut ref_count: u8 = 0;
        for _ in 0..slot_entries {
            let slot: u8 = kani::any();
            summary.record_ota_slot(slot);
            if slot >= 16 {
                ref_bad = true;
            } else {
                let bit = 1u16 << slot;
                if (ref_mask & bit) != 0 {
                    ref_bad = true;
                } else {
                    ref_mask |= bit;
                    ref_count += 1;
                }
            }
        }

        let got = summary.classify();

        // Independent specification: contiguous from 0 means every bit 0..ref_count is set
        // and no bit >= ref_count is set.
        let expected_contiguous_mask: u16 = if ref_count == 16 {
            u16::MAX
        } else {
            (1u16 << ref_count) - 1
        };
        let is_valid_dual = !ref_bad
            && ota_data_entries == 1
            && ref_count >= 2
            && ref_mask == expected_contiguous_mask;
        let is_valid_factory = !ref_bad && has_factory && ota_data_entries == 0 && ref_count == 0;

        if is_valid_dual {
            assert_eq!(got, OtaPartitionLayout::DualSlot);
        } else if is_valid_factory {
            assert_eq!(got, OtaPartitionLayout::FactoryOnly);
        } else {
            assert_eq!(got, OtaPartitionLayout::Malformed);
        }
        kani::cover!(got == OtaPartitionLayout::DualSlot);
        kani::cover!(got == OtaPartitionLayout::FactoryOnly);
        kani::cover!(got == OtaPartitionLayout::Malformed);

        // Also cover the full 16-slot u16::MAX boundary directly so `(mask as u32) + 1`
        // contiguity check is verified at all 16 bits set without needing 16 loop iterations.
        let mut full = OtaPartitionSummary::new();
        full.record_ota_data();
        for s in 0..16u8 {
            full.record_ota_slot(s);
        }
        assert_eq!(full.classify(), OtaPartitionLayout::DualSlot);
        full.record_ota_slot(0); // duplicate slot must flip to Malformed
        assert_eq!(full.classify(), OtaPartitionLayout::Malformed);
    }

    /// Prove that [`confirm_partitioned_ota_with_retries`] matches an independent step-by-step
    /// specification across all inspection outcomes (`FactoryOnly`, `DualSlot`, `Malformed`, `Err`)
    /// and dual-slot confirm outcomes (`Confirmed`, `AlreadyValid`, `Failed`), invoking
    /// `confirm_dual_slot` ONLY on attempts where `inspect_table` returned `Ok(DualSlot)`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_confirm_partitioned_ota_retry_and_settlement_invariants() {
        let max_attempts: u8 = kani::any();
        kani::assume(max_attempts <= 4);
        let limit = max_attempts.max(1);

        // Symbolic sequence of up to 4 inspection results and dual-slot confirm outcomes.
        let inspect_seq: [u8; 4] = kani::any();
        let confirm_seq: [u8; 4] = kani::any();
        for i in 0..4 {
            kani::assume(inspect_seq[i] <= 3);
            kani::assume(confirm_seq[i] <= 2);
        }

        let inspect_calls = core::cell::Cell::new(0u8);
        let confirm_calls = core::cell::Cell::new(0u8);

        let out = confirm_partitioned_ota_with_retries(
            max_attempts,
            || {
                let idx = usize::from(inspect_calls.get());
                inspect_calls.set(inspect_calls.get() + 1);
                match inspect_seq[idx] {
                    0 => Ok(OtaPartitionLayout::FactoryOnly),
                    1 => Ok(OtaPartitionLayout::DualSlot),
                    2 => Ok(OtaPartitionLayout::Malformed),
                    _ => Err(()),
                }
            },
            || {
                let idx = usize::from(inspect_calls.get() - 1);
                // Must NEVER invoke confirm_dual_slot unless THIS attempt inspected DualSlot.
                assert_eq!(inspect_seq[idx], 1);
                confirm_calls.set(confirm_calls.get() + 1);
                match confirm_seq[idx] {
                    0 => OtaConfirmOutcome::Confirmed,
                    1 => OtaConfirmOutcome::AlreadyValid,
                    _ => OtaConfirmOutcome::Failed,
                }
            },
        );

        // Independent reference specification over inspect_seq[..limit] / confirm_seq[..limit].
        let mut expected_out = OtaConfirmOutcome::Failed;
        let mut expected_inspects = 0u8;
        let mut expected_confirms = 0u8;
        for i in 0..usize::from(limit) {
            expected_inspects += 1;
            match inspect_seq[i] {
                0 => {
                    expected_out = OtaConfirmOutcome::FactoryOnly;
                    break;
                }
                1 => {
                    expected_confirms += 1;
                    let c = match confirm_seq[i] {
                        0 => OtaConfirmOutcome::Confirmed,
                        1 => OtaConfirmOutcome::AlreadyValid,
                        _ => OtaConfirmOutcome::Failed,
                    };
                    if matches!(
                        c,
                        OtaConfirmOutcome::Confirmed | OtaConfirmOutcome::AlreadyValid
                    ) {
                        expected_out = c;
                        break;
                    }
                }
                _ => {}
            }
        }

        assert_eq!(out, expected_out);
        assert_eq!(inspect_calls.get(), expected_inspects);
        assert_eq!(confirm_calls.get(), expected_confirms);
        kani::cover!(out == OtaConfirmOutcome::FactoryOnly);
        kani::cover!(out == OtaConfirmOutcome::Confirmed);
        kani::cover!(out == OtaConfirmOutcome::AlreadyValid);
        kani::cover!(out == OtaConfirmOutcome::Failed && expected_confirms > 0);
        kani::cover!(out == OtaConfirmOutcome::Failed && expected_confirms == 0);
    }

    #[cfg(target_has_atomic = "32")]
    #[kani::proof]
    fn proof_ota_slot_lease_exclusivity_fencing_and_drop() {
        let init_gen: u32 = kani::any();
        let tag_a: u8 = kani::any();
        let tag_b: u8 = kani::any();
        let offset: u32 = kani::any();
        let early_error: bool = kani::any();
        kani::assume(tag_a != 0 && tag_b != 0 && tag_a != tag_b);

        let guard = OtaSlotGuard::with_generation(init_gen);
        assert!(guard.try_acquire_lease(0).is_none());

        let gen_a;
        {
            let Some(lease_a) = guard.try_acquire_lease(tag_a) else {
                panic!("first OTA lease must succeed");
            };
            gen_a = lease_a.generation();
            assert!(gen_a == init_gen.wrapping_add(1));
            assert!(guard.is_owned_by(tag_a, gen_a));
            assert!(guard.try_acquire_lease(tag_b).is_none());
            // Stale or wrong-tag manual release must fail without evicting `tag_a`.
            assert!(!guard.release(tag_b, gen_a));
            assert!(!guard.release(tag_a, init_gen));
            assert!(guard.is_owned_by(tag_a, gen_a));
            let req = lease_a.erase_request(offset);
            assert!(req.generation == gen_a && req.offset == offset);
            let ok_resp = OtaEraseResponse {
                generation: gen_a,
                offset,
                result: Ok(()),
            };
            assert!(lease_a.match_erase_response(ok_resp, offset) == Some(Ok(())));
            if early_error {
                // Dropping without explicit release (e.g. `?` in `begin()`) frees the slot.
                drop(lease_a);
            } else {
                lease_a.release();
            }
        }

        assert!(!guard.is_owned_by(tag_a, gen_a));
        let Some(lease_b) = guard.try_acquire_lease(tag_b) else {
            panic!("second OTA lease must succeed after drop");
        };
        let gen_b = lease_b.generation();
        assert!(gen_b == gen_a.wrapping_add(1));
        assert!(gen_b != gen_a);
        // Stale response from `gen_a` is rejected by `lease_b`.
        let stale_resp = OtaEraseResponse {
            generation: gen_a,
            offset,
            result: Ok(()),
        };
        assert!(lease_b.match_erase_response(stale_resp, offset).is_none());
        drop(lease_b);
        assert!(!guard.is_owned_by(tag_b, gen_b));
        kani::cover!(init_gen == u32::MAX && gen_a == 0);
        kani::cover!(early_error);
        kani::cover!(!early_error);
    }

    #[kani::proof]
    fn proof_local_ota_slot_lease_exclusivity_rollover_and_drop() {
        let init_gen: u32 = kani::any();
        let tag_a: u8 = kani::any();
        let tag_b: u8 = kani::any();
        let offset: u32 = kani::any();
        let early_error: bool = kani::any();
        kani::assume(tag_a != 0 && tag_b != 0 && tag_a != tag_b);

        let guard = LocalOtaSlotGuard::with_generation(init_gen);
        assert!(guard.try_acquire_lease(0).is_none());

        let gen_a;
        {
            let Some(lease_a) = guard.try_acquire_lease(tag_a) else {
                panic!("first local OTA lease must succeed");
            };
            gen_a = lease_a.generation();
            assert!(gen_a == init_gen.wrapping_add(1));
            assert!(guard.is_owned_by(tag_a, gen_a));
            assert!(guard.try_acquire_lease(tag_b).is_none());
            assert!(guard.try_acquire_lease(tag_a).is_none());
            assert!(!guard.release(tag_b, gen_a));
            assert!(!guard.release(tag_a, init_gen));
            assert!(guard.is_owned_by(tag_a, gen_a));

            let req = lease_a.erase_request(offset);
            assert!(req.generation == gen_a && req.offset == offset);
            let ok_resp = OtaEraseResponse {
                generation: gen_a,
                offset,
                result: Ok(()),
            };
            assert!(lease_a.match_erase_response(ok_resp, offset) == Some(Ok(())));
            if early_error {
                drop(lease_a);
            } else {
                lease_a.release();
            }
        }

        assert!(!guard.is_owned_by(tag_a, gen_a));
        assert!(!guard.release(tag_a, gen_a));
        let Some(lease_b) = guard.try_acquire_lease(tag_b) else {
            panic!("second local OTA lease must succeed after drop");
        };
        let gen_b = lease_b.generation();
        assert!(gen_b == gen_a.wrapping_add(1));
        assert!(gen_b != gen_a);
        let stale_resp = OtaEraseResponse {
            generation: gen_a,
            offset,
            result: Ok(()),
        };
        assert!(lease_b.match_erase_response(stale_resp, offset).is_none());
        drop(lease_b);
        assert!(!guard.is_owned_by(tag_b, gen_b));
        kani::cover!(init_gen == u32::MAX && gen_a == 0);
        kani::cover!(early_error);
        kani::cover!(!early_error);
    }

    fn poll_ready_once<F: core::future::Future>(fut: F) -> F::Output {
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        // SAFETY: no-op vtable with null data pointer is never dereferenced.
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut pinned = core::pin::pin!(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("symbolic OTA sink future must complete synchronously"),
        }
    }

    struct KaniOtaSink {
        target: Option<OtaTarget>,
        slot_size: u32,
        fail_begin: bool,
        fail_write: bool,
        aborts: u8,
        writes: u8,
        hasher: od_crypto_rust::sha256::Sha256,
    }

    impl OtaSink for KaniOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            self.target
        }
        fn slot_size(&self) -> u32 {
            self.slot_size
        }
        fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
            if self.fail_begin {
                Err(OtaErrorCode::FlashError)
            } else {
                Ok(())
            }
        }
        async fn write_chunk(
            &mut self,
            _offset: u32,
            _data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            if self.fail_write {
                Err(OtaErrorCode::FlashError)
            } else {
                self.writes = self.writes.saturating_add(1);
                Ok(())
            }
        }
        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            Ok(())
        }
        async fn abort(&mut self) {
            self.aborts = self.aborts.saturating_add(1);
        }
    }

    struct KaniNoopInflater;
    impl DirectInflater for KaniNoopInflater {
        fn begin(&mut self, _expected_output: u32) -> Result<(), InflateError> {
            Ok(())
        }
        fn push(
            &mut self,
            _compressed: &[u8],
            _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
        ) -> Result<u32, InflateError> {
            Err(InflateError::Refused)
        }
        fn push_chunk(
            &mut self,
            _input: &[u8],
            _output: &mut [u8],
        ) -> Result<InflateChunkResult, InflateError> {
            Err(InflateError::Refused)
        }
        fn finish(
            &mut self,
            _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
        ) -> Result<u32, InflateError> {
            Ok(0)
        }
        fn reset(&mut self) {}
    }

    /// Prove that [`OtaReceiver::handle_frame`] enforces every `CMD_OTA_START` admission
    /// gate (`LowBattery`, `Unsupported`, `TargetMismatch`, `ImageTooLarge`, `FlashError`)
    /// in strict priority order, leaves `is_active() == false` on every rejection, and
    /// clears `is_active()` + aborts the sink on `CMD_OTA_ABORT`.
    #[kani::proof]
    fn proof_ota_receiver_admission_and_abort_invariants() {
        let allow_write: bool = kani::any();
        let has_target: bool = kani::any();
        let slot_size: u32 = kani::any();
        let total_len: u32 = kani::any();
        let req_target_match: bool = kani::any();
        let fail_begin: bool = kani::any();

        let sink_target = if has_target {
            Some(OtaTarget::Nrf52840)
        } else {
            None
        };
        let req_target = if req_target_match {
            OtaTarget::Nrf52840
        } else {
            OtaTarget::Esp32C3
        };

        let mut sink = KaniOtaSink {
            target: sink_target,
            slot_size,
            fail_begin,
            fail_write: false,
            aborts: 0,
            writes: 0,
            hasher: od_crypto_rust::sha256::Sha256::new(),
        };
        let mut inflater = KaniNoopInflater;
        let mut stage = [0u8; 8];
        let mut reply = [0u8; 16];
        let mut rx = OtaReceiver::default();

        let req = OtaStartRequest {
            total_len,
            sha256: [0x11; SHA256_LEN],
            flags: 0, // raw
            target: req_target,
        };
        let mut start_frame = [0u8; 40];
        let slen = encode_start(&req, &mut start_frame).unwrap();
        let action = poll_ready_once(rx.handle_frame(
            &start_frame[..slen],
            &mut sink,
            &mut inflater,
            &mut stage,
            allow_write,
            &mut reply,
        ));

        let expected_err = if !allow_write {
            Some(OtaErrorCode::LowBattery)
        } else if !has_target || slot_size == 0 {
            Some(OtaErrorCode::Unsupported)
        } else if !req_target_match {
            Some(OtaErrorCode::TargetMismatch)
        } else if total_len == 0 || total_len > slot_size {
            Some(OtaErrorCode::ImageTooLarge)
        } else if fail_begin {
            Some(OtaErrorCode::FlashError)
        } else {
            None
        };

        if let Some(code) = expected_err {
            assert!(!rx.is_active());
            assert!(action == OtaAction::Reply(3));
            assert!(reply[0] == RESP_OTA_ERR_PREFIX);
            assert!(reply[1] == CMD_OTA_START as u8);
            assert!(reply[2] == code as u8);
            kani::cover!(code == OtaErrorCode::LowBattery);
            kani::cover!(code == OtaErrorCode::Unsupported);
            kani::cover!(code == OtaErrorCode::TargetMismatch);
            kani::cover!(code == OtaErrorCode::ImageTooLarge);
            kani::cover!(code == OtaErrorCode::FlashError);
        } else {
            assert!(rx.is_active());
            assert!(action == OtaAction::Reply(12));
            assert!(matches!(decode_reply(&reply[..12]), Ok(OtaReply::Ready(_))));
            // Abort must always deactivate and invoke sink.abort().
            let mut abort_frame = [0u8; 2];
            encode_abort(&mut abort_frame).unwrap();
            let a_act = poll_ready_once(rx.handle_frame(
                &abort_frame,
                &mut sink,
                &mut inflater,
                &mut stage,
                allow_write,
                &mut reply,
            ));
            assert!(!rx.is_active());
            assert!(sink.aborts == 1);
            assert!(a_act == OtaAction::Reply(2));
            kani::cover!(true);
        }
    }

    /// Prove that [`OtaReceiver`] preserves sequence accounting (including modulo-256
    /// wraparound), emits a non-advancing SACK on out-of-order/duplicate frames, and
    /// aborts with `LengthMismatch` if a data chunk overflows `total_len` or if
    /// `CMD_OTA_FINISH` arrives before `written_len == total_len`.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_ota_receiver_sequence_ack_and_length_bounds() {
        let total_len: u32 = kani::any();
        kani::assume(total_len >= 3 && total_len <= 5);
        let init_seq: u8 = kani::any();
        let recv_seq: u8 = kani::any();
        let fail_write: bool = kani::any();

        let mut sink = KaniOtaSink {
            target: Some(OtaTarget::Nrf52840),
            slot_size: 16,
            fail_begin: false,
            fail_write,
            aborts: 0,
            writes: 0,
            hasher: od_crypto_rust::sha256::Sha256::new(),
        };
        let mut inflater = KaniNoopInflater;
        let mut stage = [0u8; 8];
        let mut reply = [0u8; 16];
        let mut rx = OtaReceiver::default();

        // Establish active session with symbolic next_seq (covers 255 -> 0 wraparound).
        rx.active = true;
        rx.compressed = false;
        rx.total_len = total_len;
        rx.written_len = 0;
        rx.next_seq = init_seq;
        rx.unacked = 0;

        // Fixed 4-byte payload tests both fits (total_len >= 4) and overflow (total_len < 4).
        let payload = [0xAAu8; 4];
        let mut data_frame = [0u8; 7];
        encode_data(recv_seq, &payload, &mut data_frame).unwrap();

        let act = poll_ready_once(rx.handle_frame(
            &data_frame,
            &mut sink,
            &mut inflater,
            &mut stage,
            true,
            &mut reply,
        ));

        if recv_seq != init_seq {
            // Out-of-order / duplicate: stays active, does not write or advance seq, emits SACK.
            assert!(rx.is_active());
            assert!(rx.written_len == 0);
            assert!(rx.next_seq == init_seq);
            assert!(sink.writes == 0);
            assert!(act == OtaAction::Reply(7));
            assert!(
                decode_reply(&reply[..7])
                    == Ok(OtaReply::DataAck(OtaDataAck {
                        highest_seq: init_seq.wrapping_sub(1),
                        ack_mask: 0,
                    }))
            );
            kani::cover!(init_seq == 0);
        } else if 4 > total_len {
            // Overflow beyond total_len must abort cleanly with LengthMismatch.
            assert!(!rx.is_active());
            assert!(sink.aborts == 1);
            assert!(sink.writes == 0);
            assert!(act == OtaAction::Reply(3));
            assert!(reply[0] == RESP_OTA_ERR_PREFIX);
            assert!(reply[2] == OtaErrorCode::LengthMismatch as u8);
            kani::cover!(true);
        } else if fail_write {
            // Flash write failure must abort cleanly with FlashError.
            assert!(!rx.is_active());
            assert!(sink.aborts == 1);
            assert!(act == OtaAction::Reply(3));
            assert!(reply[2] == OtaErrorCode::FlashError as u8);
            kani::cover!(true);
        } else {
            // In-order write succeeds and advances next_seq modulo 256.
            assert!(rx.is_active());
            assert!(rx.written_len == 4);
            assert!(rx.next_seq == init_seq.wrapping_add(1));
            assert!(sink.writes == 1);
            assert!(act == OtaAction::None);
            kani::cover!(init_seq == 255);

            // Early Finish when written_len < total_len must reject with LengthMismatch.
            if total_len > 4 {
                let mut fin_frame = [0u8; 2];
                encode_finish(&mut fin_frame).unwrap();
                let fin_act = poll_ready_once(rx.handle_frame(
                    &fin_frame,
                    &mut sink,
                    &mut inflater,
                    &mut stage,
                    true,
                    &mut reply,
                ));
                assert!(!rx.is_active());
                assert!(sink.aborts == 1);
                assert!(fin_act == OtaAction::Reply(3));
                assert!(reply[2] == OtaErrorCode::LengthMismatch as u8);
                kani::cover!(true);
            }
        }
    }
}

#[cfg(all(test, loom, target_has_atomic = "32"))]
mod loom_tests {
    use super::*;
    use loom::sync::atomic::{AtomicU32, AtomicUsize, Ordering as LoomOrdering};
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn loom_ota_slot_lease_concurrent_acquire_mutual_exclusion_and_monotonic_generations() {
        loom::model(|| {
            let guard = Arc::new(OtaSlotGuard::new());
            let active_holders = Arc::new(AtomicUsize::new(0));
            let gen1 = Arc::new(AtomicU32::new(0));
            let gen2 = Arc::new(AtomicU32::new(0));

            let g1 = Arc::clone(&guard);
            let h1 = Arc::clone(&active_holders);
            let out1 = Arc::clone(&gen1);
            let t1 = thread::spawn(move || {
                if let Some(lease) = g1.try_acquire_lease(1) {
                    let prev = h1.fetch_add(1, LoomOrdering::SeqCst);
                    assert_eq!(prev, 0, "two transports held OtaSlotGuard simultaneously");
                    let g = lease.generation();
                    assert!(g >= 1);
                    assert!(g1.is_owned_by(1, g));
                    out1.store(g, LoomOrdering::SeqCst);
                    h1.fetch_sub(1, LoomOrdering::SeqCst);
                    drop(lease);
                }
            });

            let g2 = Arc::clone(&guard);
            let h2 = Arc::clone(&active_holders);
            let out2 = Arc::clone(&gen2);
            let t2 = thread::spawn(move || {
                if let Some(lease) = g2.try_acquire_lease(2) {
                    let prev = h2.fetch_add(1, LoomOrdering::SeqCst);
                    assert_eq!(prev, 0, "two transports held OtaSlotGuard simultaneously");
                    let g = lease.generation();
                    assert!(g >= 1);
                    assert!(g2.is_owned_by(2, g));
                    out2.store(g, LoomOrdering::SeqCst);
                    h2.fetch_sub(1, LoomOrdering::SeqCst);
                    drop(lease);
                }
            });

            t1.join().unwrap();
            t2.join().unwrap();

            let v1 = gen1.load(LoomOrdering::SeqCst);
            let v2 = gen2.load(LoomOrdering::SeqCst);
            assert!(
                v1 > 0 || v2 > 0,
                "at least one transport must acquire the OTA slot"
            );
            if v1 > 0 && v2 > 0 {
                assert_ne!(
                    v1, v2,
                    "sequential OTA leases must receive distinct generations"
                );
            }
            assert_eq!(active_holders.load(LoomOrdering::SeqCst), 0);
            let final_lease = guard
                .try_acquire_lease(3)
                .expect("OTA slot must be released after both threads exit");
            assert!(final_lease.generation() > v1 && final_lease.generation() > v2);
        });
    }

    #[test]
    fn loom_ota_slot_lease_generation_fencing_and_cancellation_drop() {
        loom::model(|| {
            let guard = Arc::new(OtaSlotGuard::new());

            // Main thread acquires the initial OTA lease before rival thread starts.
            let initial_lease = guard
                .try_acquire_lease(1)
                .expect("initial OTA acquire succeeds");
            let old_gen = initial_lease.generation();
            assert_eq!(old_gen, 1);

            // Rival thread races to acquire the slot as main thread cancels (drops lease)
            // and later attempts a stale manual release with `old_gen`.
            let g2 = Arc::clone(&guard);
            let t2 = thread::spawn(move || {
                if let Some(lease) = g2.try_acquire_lease(2) {
                    assert!(
                        lease.generation() > old_gen,
                        "re-acquired OTA lease must bump generation past stale owner"
                    );
                    // Stale erase response from the cancelled generation must be rejected.
                    let stale_resp = OtaEraseResponse {
                        generation: old_gen,
                        offset: 0,
                        result: Ok(()),
                    };
                    assert_eq!(lease.match_erase_response(stale_resp, 0), None);
                    // Matching generation + offset is accepted.
                    let fresh_resp = OtaEraseResponse {
                        generation: lease.generation(),
                        offset: 0,
                        result: Ok(()),
                    };
                    assert_eq!(lease.match_erase_response(fresh_resp, 0), Some(Ok(())));
                    assert!(g2.is_owned_by(2, lease.generation()));
                    drop(lease);
                }
            });

            // Drop simulates cancelled begin()/abort() freeing the slot.
            drop(initial_lease);
            // Late/stale release attempt for the already-dropped generation must fail
            // and MUST NOT evict Thread 2 if it already re-acquired.
            assert!(!guard.release(1, old_gen));

            t2.join().unwrap();

            // Slot is cleanly released after both threads complete.
            let check = guard
                .try_acquire_lease(1)
                .expect("slot must be free after generation-fenced teardown");
            assert!(check.generation() >= 2);
        });
    }
}

#[cfg(test)]
mod build_identity_hash_tests {
    use super::*;
    use od_crypto_rust::sha256::Sha256;

    #[test]
    fn od138_build_identity_hash_is_deterministic_and_unique() {
        let mut h = Sha256::new();
        let h1 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Nrf52840),
            b"od-device-nrf52:0.1.0:abc123",
            &[],
        );
        let h2 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Nrf52840),
            b"od-device-nrf52:0.1.0:abc123",
            &[],
        );
        let h3 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Nrf52840),
            b"od-device-nrf52:0.1.0:def456",
            &[],
        );
        let h4 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Esp32C3),
            b"od-device-nrf52:0.1.0:abc123",
            &[],
        );
        let h5 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Esp32C3),
            b"od-device-xteink-x4:0.1.0:abc123",
            b"\xE9\x04\x02\x20",
        );
        let h6 = build_identity_hash_with_header_using(
            &mut h,
            Some(OtaTarget::Esp32C3),
            b"od-device-xteink-x4:0.1.0:abc123",
            b"\xE9\x04\x02\x21",
        );

        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
        assert_ne!(h1, h4);
        assert_ne!(h5, h6);
    }

    #[test]
    fn local_ota_slot_guard_enforces_exclusivity_rollover_and_stale_release_rejection() {
        let guard = LocalOtaSlotGuard::with_generation(u32::MAX);
        assert!(guard.try_acquire_lease(0).is_none());

        let lease1 = guard
            .try_acquire_lease(1)
            .expect("initial acquire wraps generation cleanly to 0");
        assert_eq!(lease1.generation(), 0);
        assert!(guard.is_owned_by(1, 0));
        assert!(guard.try_acquire_lease(2).is_none());
        assert!(!guard.release(2, 0));
        assert!(!guard.release(1, u32::MAX));
        drop(lease1);

        assert!(!guard.is_owned_by(1, 0));
        assert!(!guard.release(1, 0));
        let lease2 = guard
            .try_acquire_lease(2)
            .expect("rival acquires after drop");
        assert_eq!(lease2.generation(), 1);
        assert_eq!(
            lease2.match_erase_response(
                OtaEraseResponse {
                    generation: 0,
                    offset: 4096,
                    result: Ok(()),
                },
                4096
            ),
            None
        );
        lease2.release();
        assert!(!guard.is_owned_by(2, 1));

        #[cfg(all(target_has_atomic = "32", not(loom)))]
        {
            let atomic_guard = OtaSlotGuard::with_generation(u32::MAX);
            let a1 = atomic_guard
                .try_acquire_lease(1)
                .expect("atomic guard wraps generation cleanly to 0");
            assert_eq!(a1.generation(), 0);
            assert!(atomic_guard.is_owned_by(1, 0));
            drop(a1);
            assert!(!atomic_guard.is_owned_by(1, 0));
        }
    }
}
