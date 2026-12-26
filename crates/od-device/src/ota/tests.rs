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
    decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaReply, OtaStartRequest,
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
