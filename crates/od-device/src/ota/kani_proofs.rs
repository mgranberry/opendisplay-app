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
    let is_valid_dual =
        !ref_bad && ota_data_entries == 1 && ref_count >= 2 && ref_mask == expected_contiguous_mask;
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
    let Ok(slen) = encode_start(&req, &mut start_frame) else {
        panic!("encode_start must fit in 40-byte frame");
    };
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
        let Ok(_) = encode_abort(&mut abort_frame) else {
            panic!("encode_abort must fit in 2-byte frame");
        };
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
    let Ok(_) = encode_data(recv_seq, &payload, &mut data_frame) else {
        panic!("encode_data must fit in 7-byte frame");
    };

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
            let Ok(_) = encode_finish(&mut fin_frame) else {
                panic!("encode_finish must fit in 2-byte frame");
            };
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
