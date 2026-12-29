//! Transport-neutral device command decisions, reply lifecycle types, and
//! committed reboot obligations shared across BLE (`od-device-ble`) and IP
//! (`od-device-net`) (`OD-169`).
//!
//! # Compile-time boundaries
//!
//! 1. **Private `RebootObligation` constructor** — callers outside `od-device`
//!    cannot forge a committed reboot obligation:
//!
//! ```compile_fail
//! use od_device::command_dispatch::{RebootObligation, RebootReason};
//!
//! let _forged = RebootObligation {
//!     reason: RebootReason::OtaCommitted,
//! };
//! ```
//!
//! Compiling twin (inspecting a minted obligation):
//!
//! ```
//! use od_device::command_dispatch::{CommandOutcome, RebootObligation, RebootReason};
//!
//! fn inspect(outcome: CommandOutcome) -> Option<RebootReason> {
//!     match outcome {
//!         CommandOutcome::CommittedReboot(ob) => Some(ob.into_reason()),
//!         CommandOutcome::Silence
//!         | CommandOutcome::SingleReply { .. }
//!         | CommandOutcome::StreamedConfigRead { .. }
//!         | CommandOutcome::Close
//!         | CommandOutcome::Unhandled => None,
//!     }
//! }
//!
//! assert_eq!(inspect(CommandOutcome::Silence), None);
//! ```
//!
//! 2. **Single mutable borrower on [`TransferScratch`]** — two active users
//!    cannot borrow shared transfer scratch simultaneously:
//!
//! ```compile_fail
//! use od_device::command_dispatch::TransferScratch;
//!
//! let mut backing = [0u8; 64];
//! let mut scratch = TransferScratch::new(&mut backing);
//! let a = scratch.as_mut_slice();
//! let b = scratch.as_mut_slice();
//! a[0] = 1;
//! b[0] = 2;
//! ```
//!
//! Compiling twin (sequential exclusive borrows):
//!
//! ```
//! use od_device::command_dispatch::TransferScratch;
//!
//! let mut backing = [0u8; 64];
//! let mut scratch = TransferScratch::new(&mut backing);
//! scratch.as_mut_slice()[0] = 1;
//! scratch.as_mut_slice()[1] = 2;
//! assert_eq!(&backing[..2], &[1, 2]);
//! ```
//!
//! 3. **Distinct [`PreparedReply`] vs [`SealedReply`](crate::security::SealedReply)** —
//!    a prepared plaintext reply cannot be submitted directly to a send-only API
//!    that requires a sealed reply:
//!
//! ```compile_fail
//! use od_device::command_dispatch::PreparedReply;
//! use od_device::security::SealedReply;
//!
//! fn send_only_sealed(_reply: SealedReply<'_>) {}
//!
//! let raw = [0x00u8, 0x70];
//! let prepared = PreparedReply::new(&raw);
//! send_only_sealed(prepared);
//! ```
//!
//! Compiling twin (sealing a prepared reply via `ConnectionSecurity::seal_prepared_reply`):
//!
//! ```
//! use od_device::command_dispatch::PreparedReply;
//! use od_device::control::{BoardCrypto, NoopBoardCrypto};
//! use od_device::security::{ConnectionSecurity, DeviceSecurityConfig, ReplyProtection, SealedReply};
//!
//! fn send_only_sealed(reply: SealedReply<'_>) -> usize {
//!     reply.len()
//! }
//!
//! let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
//! let raw = [0x00u8, 0x70];
//! let prepared = PreparedReply::new(&raw);
//! let mut out = [0u8; 16];
//! let sealed = sec
//!     .seal_prepared_reply(NoopBoardCrypto.aes_engine(), ReplyProtection::Plain, prepared, 0, &mut out)
//!     .expect("plain seal fits");
//! assert_eq!(send_only_sealed(sealed), 2);
//! ```

use od_proto::generated::wire_constants as wire;
use od_proto::response::ResponseEncoder;

use crate::control::{ControlCommitError, DeviceControl};
use crate::ota::OtaAction;

/// Why a [`RebootObligation`] was minted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebootReason {
    /// Durable OTA image verified and marked updated in the DFU slot.
    OtaCommitted,
    /// Durable Flex configuration committed to persistent storage.
    ConfigCommitted,
    /// Persisted Flex configuration cleared back to factory defaults (`CMD_CONFIG_CLEAR`).
    ConfigCleared,
    /// Explicit `CMD_REBOOT` (`0x000F`) accepted.
    ExplicitCommand,
    /// Explicit `CMD_ENTER_DFU` (`0x0051`) accepted; reset into bootloader/DFU mode.
    EnterDfu,
}

/// Proof minted inside `od-device` that a durable update or explicit reboot
/// committed and MUST reboot the device even if final reply delivery fails.
///
/// The private `reason` field prevents callers outside `od-device` from forging
/// a reboot obligation without going through the persistence/OTA/control owner.
#[must_use = "a committed reboot obligation must be executed even if final reply delivery fails"]
#[derive(Debug, PartialEq, Eq)]
pub struct RebootObligation {
    reason: RebootReason,
}

impl RebootObligation {
    #[inline]
    pub(crate) const fn new(reason: RebootReason) -> Self {
        Self { reason }
    }

    /// Returns the reason this reboot obligation was minted.
    #[inline]
    pub const fn reason(&self) -> RebootReason {
        self.reason
    }

    /// Consumes the obligation and returns its [`RebootReason`] (for transport
    /// adapters that unwind local connection state before invoking `reboot()`).
    #[inline]
    pub const fn into_reason(self) -> RebootReason {
        self.reason
    }

    /// Executes the board reboot directly via `control`.
    #[inline]
    pub fn execute_reboot<C: DeviceControl>(self, control: &mut C) -> ! {
        let _ = self.reason;
        control.reboot()
    }
}

/// Exclusive single-borrower handle over a transport's shared transfer scratch
/// buffer (`OD-169`).
pub struct TransferScratch<'a> {
    buf: &'a mut [u8],
}

impl<'a> TransferScratch<'a> {
    #[inline]
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.buf
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.buf
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// Plaintext reply staged by a command handler prior to transport protection /
/// sealing. Intentionally distinct from [`crate::security::SealedReply`] so
/// prepared replies cannot be passed directly to send-only APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedReply<'a> {
    bytes: &'a [u8],
}

impl<'a> PreparedReply<'a> {
    #[inline]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    #[inline]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.bytes.len()
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Exhaustive logical outcome of dispatching one transport-neutral device
/// command across BLE, TCP, and UDP (`OD-169`).
#[derive(Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Command handled with no reply frame emitted.
    Silence,
    /// Command emitted a single reply frame (`len` plaintext bytes).
    SingleReply { len: usize },
    /// Command streamed `chunks_sent` `CMD_CONFIG_READ` chunks and cleared
    /// `reboot_flag` only after every chunk was delivered.
    StreamedConfigRead { chunks_sent: u16 },
    /// Command accepted `CMD_POWER_OFF`; caller should close the session cleanly.
    Close,
    /// Durable update or `CMD_REBOOT` committed; caller MUST honor the
    /// [`RebootObligation`] even if final reply delivery failed.
    CommittedReboot(RebootObligation),
    /// Frame was not handled by security/OTA/control/busy-guard; caller should
    /// dispatch to display upload handling.
    Unhandled,
}

/// Pure progression cursor for multi-chunk `CMD_CONFIG_READ` streaming (`OD-169`).
///
/// Guarantees:
/// - contiguous chunk indices `0, 1, ..., total_chunks - 1`,
/// - at most one index advancement per accepted send, and
/// - `should_clear_reboot_flag()` becomes `true` ONLY after every chunk has
///   been accepted (never on partial, failed, or cancelled delivery).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigReadCursor {
    total_chunks: u16,
    next_index: u16,
}

impl ConfigReadCursor {
    #[inline]
    pub const fn new(total_chunks: u16) -> Self {
        Self {
            total_chunks,
            next_index: 0,
        }
    }

    /// Returns the next chunk index to encode and send, or `None` once complete.
    #[inline]
    pub const fn next_chunk_index(&self) -> Option<u16> {
        if self.next_index < self.total_chunks {
            Some(self.next_index)
        } else {
            None
        }
    }

    /// Records that the current chunk (`next_index`) was accepted by the transport.
    /// Advances `next_index` by exactly 1 (saturating at `total_chunks`).
    #[inline]
    pub fn on_chunk_accepted(&mut self) {
        if self.next_index < self.total_chunks {
            self.next_index += 1;
        }
    }

    /// Number of chunks confirmed accepted by the transport so far.
    #[inline]
    pub const fn chunks_sent(&self) -> u16 {
        self.next_index
    }

    /// Returns `true` iff every planned chunk was accepted by the transport.
    /// Callers MUST gate `control.clear_reboot_flag()` on this predicate.
    #[inline]
    pub const fn should_clear_reboot_flag(&self) -> bool {
        self.next_index == self.total_chunks
    }
}

/// Resolves an [`OtaAction`] plus the transport's final-send result into an
/// exhaustive [`CommandOutcome`], preserving [`RebootObligation`] across every
/// final-send result once OTA staging has committed (`T14` / `OD-169`).
#[inline]
pub fn finalize_ota_action<E>(
    action: OtaAction,
    send_result: Result<(), E>,
) -> Result<CommandOutcome, E> {
    match action {
        OtaAction::None => Ok(CommandOutcome::Silence),
        OtaAction::Reply(len) => {
            send_result?;
            Ok(CommandOutcome::SingleReply { len })
        }
        OtaAction::RebootAfterReply(_) => {
            // Once OTA is durably marked updated in the DFU slot, the reboot
            // obligation survives even if delivering the final reply fails.
            let _ = send_result;
            Ok(CommandOutcome::CommittedReboot(RebootObligation::new(
                RebootReason::OtaCommitted,
            )))
        }
    }
}

/// Resolves a `CMD_CONFIG_WRITE` commit result plus the transport's final-send
/// result into an exhaustive [`CommandOutcome`], preserving [`RebootObligation`]
/// even if delivering the final ACK fails after a durable config commit (`OD-169`).
#[inline]
pub fn finalize_config_commit<E>(
    commit_result: Result<(), ControlCommitError>,
    reply_len: usize,
    send_result: Result<(), E>,
) -> Result<CommandOutcome, E> {
    match commit_result {
        Ok(()) => {
            let _ = send_result;
            Ok(CommandOutcome::CommittedReboot(RebootObligation::new(
                RebootReason::ConfigCommitted,
            )))
        }
        Err(_) => {
            send_result?;
            Ok(CommandOutcome::SingleReply { len: reply_len })
        }
    }
}

/// Resolves a `CMD_CONFIG_CLEAR` result plus the transport's final-send result
/// into an exhaustive [`CommandOutcome`], preserving [`RebootObligation`] even
/// if delivering the final ACK fails after a durable config clear (`OD-199`).
#[inline]
pub fn finalize_config_clear<E>(
    clear_result: Result<(), ControlCommitError>,
    reply_len: usize,
    send_result: Result<(), E>,
) -> Result<CommandOutcome, E> {
    match clear_result {
        Ok(()) => {
            let _ = send_result;
            Ok(CommandOutcome::CommittedReboot(RebootObligation::new(
                RebootReason::ConfigCleared,
            )))
        }
        Err(_) => {
            send_result?;
            Ok(CommandOutcome::SingleReply { len: reply_len })
        }
    }
}

/// Encodes the canonical busy-upload NACK for `frame` across BLE, TCP, and UDP:
/// - `CMD_DRIVE_WRITE_START` (`0x0076`) -> 4-byte `[RESP_NACK, 0x76, OD_ERR_DRIVE_PANEL_BUSY, mode_id]`
/// - other upload starts (`0x0070`/`0x0075`/`0x0080`/`0x0085`) -> 3-byte `[RESP_NACK, op, OD_ERR_PANEL_BUSY]`
/// - other frames while OTA is active -> 2-byte `[RESP_NACK, op]`
#[inline]
pub fn encode_busy_upload_nack(frame: &[u8], out: &mut [u8; 4]) -> usize {
    let op_lo = frame.get(1).copied().unwrap_or(0);
    let op = wire::CommandOpcode(u16::from(op_lo));
    if crate::is_upload_start_frame(frame) {
        if u32::from(op_lo) == wire::CMD_DRIVE_WRITE_START {
            let mode_id = frame.get(2).copied().unwrap_or(0);
            return ResponseEncoder::encode_nack(
                op,
                &[wire::OD_ERR_DRIVE_PANEL_BUSY as u8, mode_id],
                out,
            )
            .unwrap_or(0);
        }
        return ResponseEncoder::encode_nack(op, &[wire::OD_ERR_PANEL_BUSY as u8], out)
            .unwrap_or(0);
    }
    ResponseEncoder::encode_nack(op, &[], out).unwrap_or(0)
}

/// Pure busy-transfer admission guard shared by BLE, TCP, and UDP:
/// rejects any frame when `ota_active` is true (so OTA's ownership of
/// `TransferScratch` is never disturbed) or any upload-start frame when
/// `!allow_write`, returning the encoded NACK length without touching scratch
/// or existing transfer ownership.
#[inline]
pub fn guard_busy_upload_frame(
    frame: &[u8],
    ota_active: bool,
    allow_write: bool,
    out: &mut [u8; 4],
) -> Option<usize> {
    if ota_active || (crate::is_upload_start_frame(frame) && !allow_write) {
        Some(encode_busy_upload_nack(frame, out))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_upload_nack_matches_exact_wire_bytes_for_all_opcodes() {
        let mut out = [0u8; 4];

        // Drive write start with mode_id = 3 -> 4 bytes
        let drive = [0x00, wire::CMD_DRIVE_WRITE_START as u8, 3, 0];
        let n = guard_busy_upload_frame(&drive, true, true, &mut out).unwrap();
        assert_eq!(
            &out[..n],
            &[
                wire::RESP_NACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
                3
            ]
        );

        // Pipe write start while !allow_write -> 3 bytes
        let pipe = [0x00, wire::CMD_PIPE_WRITE_START as u8, 0, 0];
        let n = guard_busy_upload_frame(&pipe, false, false, &mut out).unwrap();
        assert_eq!(
            &out[..n],
            &[
                wire::RESP_NACK as u8,
                wire::CMD_PIPE_WRITE_START as u8,
                wire::OD_ERR_PANEL_BUSY as u8,
            ]
        );

        // Non-start frame while OTA active -> 2 bytes
        let data = [0x00, wire::CMD_DIRECT_WRITE_DATA as u8, 1, 2];
        let n = guard_busy_upload_frame(&data, true, true, &mut out).unwrap();
        assert_eq!(
            &out[..n],
            &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8]
        );

        // Allowed frame when idle -> None
        assert_eq!(guard_busy_upload_frame(&pipe, false, true, &mut out), None);
    }

    #[test]
    fn finalize_ota_and_config_commit_preserve_reboot_on_final_send_error() {
        let ota = finalize_ota_action(OtaAction::RebootAfterReply(2), Err("lost-reply"));
        assert_eq!(
            ota.unwrap().into_reboot_reason(),
            Some(RebootReason::OtaCommitted)
        );

        let cfg = finalize_config_commit(Ok(()), 2, Err("lost-ack"));
        assert_eq!(
            cfg.unwrap().into_reboot_reason(),
            Some(RebootReason::ConfigCommitted)
        );

        let cleared = finalize_config_clear(Ok(()), 2, Err("lost-ack"));
        assert_eq!(
            cleared.unwrap().into_reboot_reason(),
            Some(RebootReason::ConfigCleared)
        );

        let clear_err = finalize_config_clear(Err(ControlCommitError::Busy), 3, Err("lost-nack"));
        assert_eq!(clear_err, Err("lost-nack"));

        // Non-committed reply still propagates send error.
        let reply = finalize_ota_action(OtaAction::Reply(2), Err("lost-reply"));
        assert_eq!(reply, Err("lost-reply"));
    }

    impl CommandOutcome {
        fn into_reboot_reason(self) -> Option<RebootReason> {
            match self {
                Self::CommittedReboot(ob) => Some(ob.into_reason()),
                _ => None,
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves `ConfigReadCursor` emits contiguous indices `0, 1, ..., k-1`,
    /// advances at most once per accepted send, and never sets
    /// `should_clear_reboot_flag()` on partial, failed, or cancelled delivery.
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_config_read_cursor_contiguous_and_no_partial_clear() {
        let total_chunks: u16 = kani::any();
        kani::assume(total_chunks <= 6);
        let fail_at: u16 = kani::any();
        let cancel_at: u16 = kani::any();
        let do_fail: bool = kani::any();
        let do_cancel: bool = kani::any();

        let mut cursor = ConfigReadCursor::new(total_chunks);
        let mut expected_next: u16 = 0;
        let mut stopped_early = false;

        while let Some(idx) = cursor.next_chunk_index() {
            assert!(idx == expected_next);
            assert!(!cursor.should_clear_reboot_flag());

            if do_cancel && idx == cancel_at {
                stopped_early = true;
                break;
            }
            if do_fail && idx == fail_at {
                stopped_early = true;
                break;
            }

            let before = cursor.chunks_sent();
            cursor.on_chunk_accepted();
            assert!(cursor.chunks_sent() == before + 1);
            expected_next += 1;
        }

        if stopped_early {
            assert!(cursor.chunks_sent() < total_chunks);
            assert!(!cursor.should_clear_reboot_flag());
        } else {
            assert!(cursor.chunks_sent() == total_chunks);
            assert!(cursor.should_clear_reboot_flag());
        }

        // Extra accepted calls after completion are saturating no-ops.
        let final_sent = cursor.chunks_sent();
        if !stopped_early {
            cursor.on_chunk_accepted();
            assert!(cursor.chunks_sent() == final_sent);
        }

        kani::cover!(total_chunks == 0 && !stopped_early, "empty_delivery");
        kani::cover!(total_chunks == 1 && !stopped_early, "single_chunk_ok");
        kani::cover!(total_chunks >= 3 && !stopped_early, "multi_chunk_ok");
        kani::cover!(
            total_chunks >= 3 && stopped_early && do_fail,
            "failed_delivery"
        );
        kani::cover!(
            total_chunks >= 3 && stopped_early && do_cancel,
            "cancelled_delivery"
        );
    }

    /// Proves durable OTA completion and durable config commit retain their
    /// `RebootObligation` across EVERY final-send result (`Ok` and `Err`),
    /// while non-committed actions never mint a `RebootObligation`.
    #[kani::proof]
    fn proof_durable_reboot_obligation_survives_every_final_send_result() {
        let send_ok: bool = kani::any();
        let send_res: Result<(), u8> = if send_ok { Ok(()) } else { Err(1) };
        let len: usize = kani::any();
        kani::assume(len <= 32);

        let ota_reboot = finalize_ota_action(OtaAction::RebootAfterReply(len), send_res);
        assert!(matches!(
            ota_reboot,
            Ok(CommandOutcome::CommittedReboot(ref ob)) if ob.reason() == RebootReason::OtaCommitted
        ));

        let cfg_reboot = finalize_config_commit(Ok(()), len, send_res);
        assert!(matches!(
            cfg_reboot,
            Ok(CommandOutcome::CommittedReboot(ref ob)) if ob.reason() == RebootReason::ConfigCommitted
        ));

        let ota_reply = finalize_ota_action(OtaAction::Reply(len), send_res);
        if send_ok {
            assert!(matches!(
                ota_reply,
                Ok(CommandOutcome::SingleReply { len: l }) if l == len
            ));
        } else {
            assert!(ota_reply.is_err());
        }

        let ota_none = finalize_ota_action(OtaAction::None, send_res);
        assert!(matches!(ota_none, Ok(CommandOutcome::Silence)));

        let cfg_err = finalize_config_commit(Err(ControlCommitError::Failed), len, send_res);
        if send_ok {
            assert!(matches!(
                cfg_err,
                Ok(CommandOutcome::SingleReply { len: l }) if l == len
            ));
        } else {
            assert!(cfg_err.is_err());
        }

        kani::cover!(send_ok, "final_send_ok");
        kani::cover!(!send_ok, "final_send_err");
    }

    /// Proves busy-transfer rejection leaves existing `TransferScratch` bytes
    /// and transfer ownership completely unchanged.
    #[kani::proof]
    fn proof_busy_rejection_leaves_transfer_ownership_and_scratch_unchanged() {
        let frame: [u8; 4] = kani::any();
        let ota_active: bool = kani::any();
        let allow_write: bool = kani::any();
        let mut backing: [u8; 8] = kani::any();
        let snapshot = backing;
        let scratch = TransferScratch::new(&mut backing);

        let mut out = [0u8; 4];
        let guarded = guard_busy_upload_frame(&frame, ota_active, allow_write, &mut out);
        let expect_reject = ota_active || (crate::is_upload_start_frame(&frame) && !allow_write);
        assert!(guarded.is_some() == expect_reject);

        if let Some(n) = guarded {
            assert!(n >= 2 && n <= 4);
            assert!(out[0] == wire::RESP_NACK as u8);
            assert!(out[1] == frame[1]);
        }

        // Scratch contents are untouched regardless of rejection or admission.
        let witness: usize = kani::any();
        kani::assume(witness < 8);
        assert!(scratch.as_slice()[witness] == snapshot[witness]);

        kani::cover!(expect_reject && ota_active, "rejected_ota_active");
        kani::cover!(
            expect_reject && !ota_active && !allow_write,
            "rejected_write_disallowed"
        );
        kani::cover!(!expect_reject, "admitted_when_idle");
    }
}
