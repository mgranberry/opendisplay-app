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
mod tests;

#[cfg(kani)]
mod kani_proofs;

#[cfg(all(test, loom, target_has_atomic = "32"))]
mod loom_tests;

#[cfg(test)]
mod build_identity_hash_tests;
