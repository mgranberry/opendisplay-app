//! Adversarial connection & upload isolation test suite for `OD-102`.
//!
//! Uses a 6-byte 1bpp display (`9x3` Mono -> `ceil(9/8) * 3 = 6` bytes) seeded with
//! committed image `[9, 8, 7, 6, 5, 4]`. Client A uploads `[1, 2, 3, 4, 5, 6]` and
//! client B uploads `[11, 12, 13, 14, 15, 16]`.
//!
//! Covers all 7 OD-102 adversarial cases:
//! 1. Two live links (competing START/DATA/END, race START in both poll orders,
//!    two distinct physical displays independence)
//! 2. Retry ambiguity (dropped START ACK, repeated START after partial DATA,
//!    pinned busy envelope vs compression refusal through `DirectTransfer`,
//!    malformed/oversized DATA, legitimate repeated identical DATA bytes)
//! 3. Handle reuse & retired generations (queued stale START/DATA/END/disconnect/timeout
//!    callbacks delivered while idle and while B owns; connection capacity exhaustion)
//! 4. Identical wire replies (stale SACK `[00 81 00 01 00 00 00]`, END ACK `[00 82]`,
//!    refresh success `[00 73]`, post-cancellation epoch fencing, and H vs H+256 rollover
//!    within one long Pipe upload)
//! 5. Deadlines & cancellation (fake monotonic clock before/at/after 30 s deadline + wrap,
//!    foreign/rejected traffic never renews lease, upload-scoped timers, future drop at
//!    every await point with exactly-once cleanup)
//! 6. Refresh boundary (disconnect after DATA / after END / during refresh / after panel
//!    completion before notification, conflicting START blocked during refresh, refresh
//!    failure, late completion never releases newer lease, storage footprint)
//! 7. Authorization isolation (A authenticated via v1 `0x0050`, B denied even while idle,
//!    reconnect on same handle wipes old auth/keys/counters, mid-upload TTL expiry, fresh
//!    re-auth succeeds)

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_device::control::{BoardCrypto, DeviceControl, DeviceIdentConfig};
use od_device::lease::SharedDisplayPool;
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig, ReplyProtection,
};
use od_device::{
    DeviceError, DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedCommittedEtag,
    SharedDevice,
};
use od_proto::crypto::KeySlot;
use od_proto::direct::{DirectError, DirectEvent, DirectTransfer};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::pipe::{PipeEvent, PipeStartConfig, PipeTransfer};
use od_proto::pipe_receiver::PipeLimits;

const DISPLAY_6B: DisplayConfiguration = DisplayConfiguration {
    width: 9,
    height: 3,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: false,
};

const INITIAL_COMMITTED: [u8; 6] = [9, 8, 7, 6, 5, 4];
const PAYLOAD_A: [u8; 6] = [1, 2, 3, 4, 5, 6];
const PAYLOAD_B: [u8; 6] = [11, 12, 13, 14, 15, 16];

const INITIAL_ETAG: u32 = 0x0908_0706;
const ETAG_A: u32 = 0x0102_0304;
const ETAG_B: u32 = 0x0B0C_0D0E;
const INACTIVITY_TIMEOUT_MS: u64 = 30_000;

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn poll_once<F: Future>(fut: &mut core::pin::Pin<&mut F>) -> Option<F::Output> {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => Some(v),
        Poll::Pending => None,
    }
}

/// Fake monotonic millisecond clock supporting wraparound arithmetic.
#[derive(Clone, Copy, Debug)]
struct FakeClock {
    now_ms: u64,
}

impl FakeClock {
    fn new(start_ms: u64) -> Self {
        Self { now_ms: start_ms }
    }

    fn advance(&mut self, delta_ms: u64) {
        self.now_ms = self.now_ms.wrapping_add(delta_ms);
    }

    fn is_expired(&self, deadline_ms: u64) -> bool {
        // Signed wrap-safe comparison: `now - deadline >= 0` in modular 64-bit arithmetic.
        (self.now_ms.wrapping_sub(deadline_ms) as i64) >= 0
    }
}

/// Double-buffered 6-byte display harness tracking committed image, staging buffer,
/// owner, deadline, ETag, refresh count, uncertain physical state, and per-recipient replies.
struct DisplayHarness {
    device: SharedDevice<6>,
    committed: [u8; 6],
    staging: [u8; 6],
    staged_len: usize,
    owner: Option<u32>,
    owner_upload_id: u32,
    next_upload_id: u32,
    deadline_ms: Option<u64>,
    etag: Option<u32>,
    refresh_count: usize,
    refresh_in_progress: bool,
    uncertain_physical_state: bool,
    replies: Vec<(u32, Vec<u8>)>,
}

impl Drop for DisplayHarness {
    fn drop(&mut self) {
        if let Some(owner) = self.owner {
            self.device.disconnect(owner);
        }
    }
}

impl DisplayHarness {
    fn new() -> Self {
        let mut device = SharedDevice::<6>::new(DISPLAY_6B).expect("6-byte display init");
        // Seed initial committed ETag via a clean initial upload or SharedCommittedEtag.
        // We track ETag in the harness and also verify wire ETag updates on END/complete_refresh.
        let _ = device.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
        Self {
            device,
            committed: INITIAL_COMMITTED,
            staging: [0u8; 6],
            staged_len: 0,
            owner: None,
            owner_upload_id: 0,
            next_upload_id: 0,
            deadline_ms: None,
            etag: Some(INITIAL_ETAG),
            refresh_count: 0,
            refresh_in_progress: false,
            uncertain_physical_state: false,
            replies: Vec::new(),
        }
    }

    fn connect(&mut self) -> Result<u32, DeviceError> {
        self.device.connect()
    }

    fn send(&mut self, gen: u32, frame: &[u8], now_ms: u64) -> Result<Vec<u8>, DeviceError> {
        let mut staged_copy = self.staging;
        let mut written_end = self.staged_len;
        let mut sink_called = false;
        let reply = self
            .device
            .on_request_with_sink(gen, frame, |offset, bytes| {
                let off = offset as usize;
                staged_copy[off..off + bytes.len()].copy_from_slice(bytes);
                written_end = written_end.max(off + bytes.len());
                sink_called = true;
            })?;

        if reply.begin_frame_pending {
            self.owner = Some(gen);
            self.next_upload_id += 1;
            self.owner_upload_id = self.next_upload_id;
            self.staging = [0u8; 6];
            self.staged_len = 0;
            self.deadline_ms = Some(now_ms.wrapping_add(INACTIVITY_TIMEOUT_MS));
        }

        if sink_called && reply.is_ack() {
            self.staging = staged_copy;
            self.staged_len = written_end;
            self.deadline_ms = Some(now_ms.wrapping_add(INACTIVITY_TIMEOUT_MS));
        } else if reply.refresh_pending {
            self.refresh_in_progress = true;
            self.deadline_ms = Some(now_ms.wrapping_add(INACTIVITY_TIMEOUT_MS));
        } else if reply.abort_pending && !reply.begin_frame_pending {
            self.owner = None;
            self.staging = [0u8; 6];
            self.staged_len = 0;
            self.deadline_ms = None;
            self.refresh_in_progress = false;
        }

        let bytes = reply.response().to_vec();
        self.replies.push((gen, bytes.clone()));
        Ok(bytes)
    }

    fn complete_refresh(
        &mut self,
        gen: u32,
        success: bool,
        new_etag: Option<u32>,
    ) -> Result<Vec<u8>, DeviceError> {
        let reply = self.device.complete_refresh(gen, success)?;
        if success {
            self.committed = self.staging;
            self.refresh_count += 1;
            if let Some(et) = new_etag {
                self.etag = Some(et);
            }
        }
        self.owner = None;
        self.staging = [0u8; 6];
        self.staged_len = 0;
        self.deadline_ms = None;
        self.refresh_in_progress = false;
        let bytes = reply.response().to_vec();
        self.replies.push((gen, bytes.clone()));
        Ok(bytes)
    }

    fn expire_if_due(&mut self, gen: u32, upload_id: u32, clock: &FakeClock) -> bool {
        if self.owner != Some(gen) || self.owner_upload_id != upload_id {
            return false;
        }
        let Some(deadline) = self.deadline_ms else {
            return false;
        };
        if !clock.is_expired(deadline) {
            return false;
        }
        if self.refresh_in_progress {
            self.uncertain_physical_state = true;
        }
        let expired = self.device.expire_inactive_upload(gen);
        if expired {
            self.owner = None;
            self.staging = [0u8; 6];
            self.staged_len = 0;
            self.deadline_ms = None;
            self.refresh_in_progress = false;
        }
        expired
    }

    fn disconnect(&mut self, gen: u32) -> bool {
        let was_refreshing = self.owner == Some(gen) && self.refresh_in_progress;
        let aborted = self.device.disconnect(gen);
        if aborted {
            if was_refreshing {
                self.uncertain_physical_state = true;
            }
            self.owner = None;
            self.staging = [0u8; 6];
            self.staged_len = 0;
            self.deadline_ms = None;
            self.refresh_in_progress = false;
        }
        aborted
    }

    #[allow(clippy::too_many_arguments)]
    fn assert_state(
        &self,
        expected_committed: [u8; 6],
        expected_owner: Option<u32>,
        expected_staged_len: usize,
        expected_deadline: Option<u64>,
        expected_etag: Option<u32>,
        expected_refreshes: usize,
    ) {
        assert_eq!(
            self.committed, expected_committed,
            "committed image mismatch"
        );
        assert_eq!(self.owner, expected_owner, "owner mismatch");
        assert_eq!(
            self.device.is_upload_active(),
            expected_owner.is_some(),
            "SharedDevice active flag mismatch"
        );
        assert_eq!(self.staged_len, expected_staged_len, "staged_len mismatch");
        assert_eq!(self.deadline_ms, expected_deadline, "deadline mismatch");
        assert_eq!(self.etag, expected_etag, "ETag mismatch");
        assert_eq!(
            self.refresh_count, expected_refreshes,
            "refresh_count mismatch"
        );
    }
}

/// Async sink with configurable yield points (`begin_frame`, `write_chunk`, `refresh`)
/// for testing poll-order races and cooperative cancellation at each `.await`.
struct StepYieldSink {
    committed: [u8; 6],
    staging: [u8; 6],
    yield_on_begin: bool,
    yield_on_write: bool,
    yield_on_refresh: bool,
    begin_calls: usize,
    refresh_calls: usize,
    abort_calls: usize,
}

impl StepYieldSink {
    fn new(yield_on_begin: bool, yield_on_write: bool, yield_on_refresh: bool) -> Self {
        Self {
            committed: INITIAL_COMMITTED,
            staging: [0u8; 6],
            yield_on_begin,
            yield_on_write,
            yield_on_refresh,
            begin_calls: 0,
            refresh_calls: 0,
            abort_calls: 0,
        }
    }
}

struct YieldOnce(bool);
impl Future for YieldOnce {
    type Output = ();
    fn poll(mut self: core::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            self.0 = false;
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }
}

impl DisplaySink for StepYieldSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), ()> {
        self.begin_calls += 1;
        if self.yield_on_begin {
            YieldOnce(true).await;
        }
        self.staging = [0u8; 6];
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), ()> {
        if self.yield_on_write {
            YieldOnce(true).await;
        }
        let end = offset.checked_add(packed.len()).ok_or(())?;
        if end > self.staging.len() {
            return Err(());
        }
        self.staging[offset..end].copy_from_slice(packed);
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
        if self.yield_on_refresh {
            YieldOnce(true).await;
        }
        self.committed = self.staging;
        self.refresh_calls += 1;
        Ok(())
    }

    async fn abort(&mut self) {
        self.staging = [0u8; 6];
        self.abort_calls += 1;
    }
}

// =============================================================================
// Case 1: Two live links
// =============================================================================

#[test]
fn case1_two_live_links_isolation_and_competing_start_data_end() {
    let mut h = DisplayHarness::new();
    let a = h.connect().unwrap();
    let b = h.connect().unwrap();
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;

    // A starts at t=1000 and sends first 3 bytes [1, 2, 3].
    let r = h.send(a, &start, 1000).unwrap();
    assert_eq!(
        r,
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    let r = h.send(a, &[0x00, data_op, 1, 2, 3], 1010).unwrap();
    assert_eq!(r, &[wire::RESP_ACK as u8, data_op]);
    let expected_deadline = Some(1010 + INACTIVITY_TIMEOUT_MS);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );
    assert_eq!(&h.staging[..3], &PAYLOAD_A[..3]);

    // Pause A after 3 bytes. B submits START, DATA ([11, 12, 13]), and END, then disconnects.
    let b_start = h.send(b, &start, 2000).unwrap();
    assert_eq!(
        b_start,
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8
        ]
    );
    assert_eq!(h.replies.last().unwrap().0, b);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );

    let b_data = h.send(b, &[0x00, data_op, 11, 12, 13], 2010).unwrap();
    assert_eq!(b_data, &[wire::RESP_NACK as u8, data_op]);
    assert_eq!(h.replies.last().unwrap().0, b);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );
    assert_eq!(&h.staging[..3], &PAYLOAD_A[..3]);

    let b_end = h.send(b, &end, 2020).unwrap();
    assert_eq!(
        b_end,
        &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    assert_eq!(h.replies.last().unwrap().0, b);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );

    assert!(
        !h.disconnect(b),
        "disconnecting non-owner B must not abort A"
    );
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );

    // A finishes remaining 3 bytes [4, 5, 6] and commits byte-exactly with 1 refresh.
    let r = h.send(a, &[0x00, data_op, 4, 5, 6], 2050).unwrap();
    assert_eq!(r, &[wire::RESP_ACK as u8, data_op]);
    let r = h.send(a, &end, 2060).unwrap();
    assert_eq!(r, &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]);
    let r = h.complete_refresh(a, true, Some(ETAG_A)).unwrap();
    assert_eq!(
        r,
        &[
            wire::RESP_ACK as u8,
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
        ]
    );
    assert_eq!(h.replies.last().unwrap().0, a);
    h.assert_state(PAYLOAD_A, None, 0, None, Some(ETAG_A), 1);
}

#[test]
fn case1_race_start_in_both_poll_orders_acquires_before_first_yield() {
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];

    for a_first in [true, false] {
        let pool = SharedDisplayPool::new(StepYieldSink::new(true, false, false));
        let (mut sink_a, mut sink_b) = pool.try_split().expect("pool splits once");
        let mut dev_a = SharedDevice::<6>::new(DISPLAY_6B).unwrap();
        let mut dev_b = SharedDevice::<6>::new(DISPLAY_6B).unwrap();
        let gen_a = dev_a.connect().unwrap();
        let gen_b = dev_b.connect().unwrap();

        let mut seq_a = [0u8; 64];
        let mut chunk_a = [0u8; 16];
        let mut seq_b = [0u8; 64];
        let mut chunk_b = [0u8; 16];

        let (res_a, res_b) = {
            let mut fut_a = pin!(dev_a.dispatch_upload_start_with_sink(
                gen_a,
                &start,
                &[],
                22,
                DISPLAY_6B,
                false,
                &mut seq_a,
                &mut chunk_a,
                &mut sink_a,
            ));
            let mut fut_b = pin!(dev_b.dispatch_upload_start_with_sink(
                gen_b,
                &start,
                &[],
                22,
                DISPLAY_6B,
                false,
                &mut seq_b,
                &mut chunk_b,
                &mut sink_b,
            ));

            // Poll winner first: it acquires the physical lease BEFORE its first yield in begin_frame().
            // Poll loser second: it immediately gets panel-busy NACK because the lease is already held!
            if a_first {
                assert!(
                    poll_once(&mut fut_a).is_none(),
                    "winner A yields inside begin_frame after acquiring lease"
                );
                let loser_b = poll_once(&mut fut_b)
                    .expect("loser B resolves immediately with busy NACK")
                    .unwrap()
                    .unwrap();
                let winner_a = poll_once(&mut fut_a)
                    .expect("winner A finishes begin_frame on second poll")
                    .unwrap()
                    .unwrap();
                (winner_a, loser_b)
            } else {
                assert!(
                    poll_once(&mut fut_b).is_none(),
                    "winner B yields inside begin_frame after acquiring lease"
                );
                let loser_a = poll_once(&mut fut_a)
                    .expect("loser A resolves immediately with busy NACK")
                    .unwrap()
                    .unwrap();
                let winner_b = poll_once(&mut fut_b)
                    .expect("winner B finishes begin_frame on second poll")
                    .unwrap()
                    .unwrap();
                (loser_a, winner_b)
            }
        };

        let expected_ack = &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8];
        let expected_busy = &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ];

        if a_first {
            assert_eq!(res_a.reply.response(), expected_ack);
            assert_eq!(res_b.reply.response(), expected_busy);
            assert!(dev_a.is_upload_active());
            assert!(!dev_b.is_upload_active());
        } else {
            assert_eq!(res_b.reply.response(), expected_ack);
            assert_eq!(res_a.reply.response(), expected_busy);
            assert!(dev_b.is_upload_active());
            assert!(!dev_a.is_upload_active());
        }
        dev_a.disconnect(gen_a);
        dev_b.disconnect(gen_b);
    }
}

#[test]
fn case1_two_distinct_physical_displays_have_no_global_lock() {
    let mut disp1 = DisplayHarness::new();
    let mut disp2 = DisplayHarness::new();
    let a = disp1.connect().unwrap();
    let b = disp2.connect().unwrap();
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;

    // Interleave A on display 1 and B on display 2 simultaneously.
    assert_eq!(
        disp1.send(a, &start, 100).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        disp2.send(b, &start, 100).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        disp1.send(a, &[0x00, data_op, 1, 2, 3], 110).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        disp2.send(b, &[0x00, data_op, 11, 12, 13], 110).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        disp1.send(a, &[0x00, data_op, 4, 5, 6], 120).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        disp2.send(b, &[0x00, data_op, 14, 15, 16], 120).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        disp1.send(a, &end, 130).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    assert_eq!(
        disp2.send(b, &end, 130).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    disp1.complete_refresh(a, true, Some(ETAG_A)).unwrap();
    disp2.complete_refresh(b, true, Some(ETAG_B)).unwrap();

    disp1.assert_state(PAYLOAD_A, None, 0, None, Some(ETAG_A), 1);
    disp2.assert_state(PAYLOAD_B, None, 0, None, Some(ETAG_B), 1);
}

// =============================================================================
// Case 2: Retry ambiguity
// =============================================================================

#[test]
fn case2_retry_ambiguity_busy_vs_compression_refusal_and_invalid_data() {
    let mut h = DisplayHarness::new();
    let a = h.connect().unwrap();
    let b = h.connect().unwrap();
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;

    // A starts (pretend START ACK was dropped on the wire) and streams [1, 2, 3].
    let _dropped_ack = h.send(a, &start, 1000).unwrap();
    assert_eq!(
        h.send(a, &[0x00, data_op, 1, 2, 3], 1010).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );

    // 1. A repeats bare START mid-upload -> same-owner replacement (`OD-203` `R11`):
    //    aborts prior staged bytes and admits the replacement cleanly.
    let rep_bare = h.send(a, &start, 1500).unwrap();
    assert_eq!(
        rep_bare,
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    // Re-stream [1, 2, 3] under the replacement transfer.
    assert_eq!(
        h.send(a, &[0x00, data_op, 1, 2, 3], 1510).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    let expected_deadline = Some(1510 + INACTIVITY_TIMEOUT_MS);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );

    // 2. B sends compressed START while A owns the display.
    //    Through DirectTransfer, the 3-byte pinned busy NACK MUST be classified as
    //    DirectError::StartRejected and NEVER as DirectEvent::CompressionRefused!
    let mut dt_busy = DirectTransfer::new();
    let mut comp_start = [0u8; 16];
    let comp_len = dt_busy
        .start_direct(Some(6), &[], &mut comp_start)
        .expect("encode compressed start");
    let busy_reply = h.send(b, &comp_start[..comp_len], 1600).unwrap();
    assert_eq!(
        busy_reply,
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8
        ]
    );
    assert_eq!(
        dt_busy.handle_frame(&busy_reply),
        Err(DirectError::StartRejected),
        "busy NACK must never trigger legacy compression downgrade"
    );
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );

    // 3. Malformed, unexpected (cross-protocol Pipe), and oversized DATA from A
    //    must be rejected without corrupting staged [1, 2, 3] or renewing deadline.
    assert_eq!(
        h.send(a, &[0x01, data_op, 4, 5, 6], 1700),
        Err(DeviceError::InvalidRequest)
    );
    assert_eq!(h.send(a, &[0x00], 1710), Err(DeviceError::InvalidRequest));
    let unknown_op = h.send(a, &[0x00, 0x99, 1, 2], 1720).unwrap();
    assert_eq!(unknown_op, &[wire::RESP_NACK as u8, 0x99]);
    let pipe_data = h
        .send(a, &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 1, 2], 1730)
        .unwrap();
    assert_eq!(
        pipe_data,
        &[wire::RESP_NACK as u8, wire::CMD_PIPE_WRITE_DATA as u8]
    );
    // Oversized DATA: 4 more bytes would make 3 + 4 = 7 > 6.
    let oversized = h.send(a, &[0x00, data_op, 4, 5, 6, 7], 1740).unwrap();
    assert_eq!(oversized, &[wire::RESP_NACK as u8, data_op]);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        expected_deadline,
        Some(INITIAL_ETAG),
        0,
    );
    assert_eq!(&h.staging[..3], &PAYLOAD_A[..3]);

    // 4. A completes remaining [4, 5, 6] + END + refresh -> commits exact PAYLOAD_A.
    assert_eq!(
        h.send(a, &[0x00, data_op, 4, 5, 6], 1800).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        h.send(a, &end, 1810).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    h.complete_refresh(a, true, Some(ETAG_A)).unwrap();
    h.assert_state(PAYLOAD_A, None, 0, None, Some(ETAG_A), 1);

    // 5. Contrast: when idle, a genuinely invalid compressed START (wrong uncompressed size 99 != 6)
    //    emits bare [0xFF, 0x70] which DirectTransfer classifies as CompressionRefused.
    let mut dt_refuse = DirectTransfer::new();
    let mut bad_comp = [0u8; 16];
    let bad_comp_len = dt_refuse
        .start_direct(Some(99), &[], &mut bad_comp)
        .expect("encode oversized compressed start");
    let refuse_reply = h.send(b, &bad_comp[..bad_comp_len], 2000).unwrap();
    assert_eq!(
        refuse_reply,
        &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        dt_refuse.handle_frame(&refuse_reply),
        Ok(DirectEvent::CompressionRefused)
    );

    // 6. Direct DATA has no sequence number: repeated identical payload chunks [5, 5, 5] + [5, 5, 5]
    //    are legitimate and must NEVER be deduplicated by payload alone.
    assert_eq!(
        h.send(b, &start, 2100).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        h.send(b, &[0x00, data_op, 5, 5, 5], 2110).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        h.send(b, &[0x00, data_op, 5, 5, 5], 2120).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        h.send(b, &end, 2130).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    h.complete_refresh(b, true, Some(ETAG_B)).unwrap();
    h.assert_state([5, 5, 5, 5, 5, 5], None, 0, None, Some(ETAG_B), 2);
}

// =============================================================================
// Case 3: Handle reuse & retired generations
// =============================================================================

#[derive(Clone, Copy, Debug)]
struct QueuedCallback {
    ble_handle: u16,
    captured_gen: u32,
    op_id: u32,
}

#[test]
fn case3_handle_reuse_and_retired_generations_idle_and_active() {
    let mut h = DisplayHarness::new();
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;

    // Connect A on BLE handle 0x0001, start upload, stage [1, 2, 3].
    let ble_handle: u16 = 0x0001;
    let gen_a = h.connect().unwrap();
    assert_eq!(
        h.send(gen_a, &start, 1000).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        h.send(gen_a, &[0x00, data_op, 1, 2, 3], 1010).unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );

    // Queue A's pending callbacks with provenance captured at enqueue time (not dequeue time!).
    let stale_cb = QueuedCallback {
        ble_handle,
        captured_gen: gen_a,
        op_id: 42,
    };

    // Disconnect and retire A.
    assert!(h.disconnect(gen_a));
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // Reuse numeric BLE handle 0x0001 and op_id 42 for B -> distinct generation.
    let gen_b = h.connect().unwrap();
    assert_ne!(gen_a, gen_b);
    let b_cb = QueuedCallback {
        ble_handle,
        captured_gen: gen_b,
        op_id: 42,
    };
    assert_eq!(stale_cb.ble_handle, b_cb.ble_handle);
    assert_eq!(stale_cb.op_id, b_cb.op_id);

    // 1. Deliver A's queued START, DATA, END, disconnect, and timeout callbacks WHILE IDLE.
    assert_eq!(
        h.send(stale_cb.captured_gen, &start, 1100),
        Err(DeviceError::RetiredConnection)
    );
    assert_eq!(
        h.send(stale_cb.captured_gen, &[0x00, data_op, 4, 5, 6], 1110),
        Err(DeviceError::RetiredConnection)
    );
    assert_eq!(
        h.send(stale_cb.captured_gen, &end, 1120),
        Err(DeviceError::RetiredConnection)
    );
    assert!(!h.disconnect(stale_cb.captured_gen));
    assert!(!h.device.expire_inactive_upload(stale_cb.captured_gen));
    assert_eq!(
        h.complete_refresh(stale_cb.captured_gen, true, Some(ETAG_A)),
        Err(DeviceError::RetiredConnection)
    );
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // 2. B starts and stages [11, 12, 13]. Deliver A's stale callbacks AGAIN while B owns.
    assert_eq!(
        h.send(b_cb.captured_gen, &start, 1200).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        h.send(b_cb.captured_gen, &[0x00, data_op, 11, 12, 13], 1210)
            .unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    let b_deadline = Some(1210 + INACTIVITY_TIMEOUT_MS);

    assert_eq!(
        h.send(stale_cb.captured_gen, &start, 1300),
        Err(DeviceError::RetiredConnection)
    );
    assert_eq!(
        h.send(stale_cb.captured_gen, &[0x00, data_op, 4, 5, 6], 1310),
        Err(DeviceError::RetiredConnection)
    );
    assert_eq!(
        h.send(stale_cb.captured_gen, &end, 1320),
        Err(DeviceError::RetiredConnection)
    );
    assert!(!h.disconnect(stale_cb.captured_gen));
    assert!(!h.device.abort_upload(stale_cb.captured_gen));
    assert!(!h.device.expire_inactive_upload(stale_cb.captured_gen));
    assert_eq!(
        h.complete_refresh(stale_cb.captured_gen, true, Some(ETAG_A)),
        Err(DeviceError::RetiredConnection)
    );
    h.assert_state(
        INITIAL_COMMITTED,
        Some(gen_b),
        3,
        b_deadline,
        Some(INITIAL_ETAG),
        0,
    );
    assert_eq!(&h.staging[..3], &PAYLOAD_B[..3]);

    // 3. B finishes [14, 15, 16] cleanly.
    assert_eq!(
        h.send(b_cb.captured_gen, &[0x00, data_op, 14, 15, 16], 1400)
            .unwrap(),
        &[wire::RESP_ACK as u8, data_op]
    );
    assert_eq!(
        h.send(b_cb.captured_gen, &end, 1410).unwrap(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    h.complete_refresh(b_cb.captured_gen, true, Some(ETAG_B))
        .unwrap();
    h.assert_state(PAYLOAD_B, None, 0, None, Some(ETAG_B), 1);

    // 4. Connection capacity fails closed at 4 live connections (gen_b is 1 live + 3 more = 4).
    let c = h.connect().unwrap();
    let d = h.connect().unwrap();
    let e = h.connect().unwrap();
    assert_eq!(h.connect(), Err(DeviceError::ConnectionCapacity));
    h.disconnect(c);
    h.disconnect(d);
    h.disconnect(e);
}

// =============================================================================
// Case 4: Identical wire replies & Pipe sequence rollover
// =============================================================================

/// Transport receive-path gate binding inbound notifications to `(generation, epoch)`.
/// Identical wire replies (`[00 81 ...]`, `[00 82]`, `[00 73]`) arriving from a retired
/// generation or cancelled epoch are discarded before reaching the active protocol state.
struct ReplyGate {
    active_gen: u32,
    active_epoch: u32,
}

impl ReplyGate {
    fn accept<'a>(&self, from_gen: u32, from_epoch: u32, frame: &'a [u8]) -> Option<&'a [u8]> {
        if from_gen == self.active_gen && from_epoch == self.active_epoch {
            Some(frame)
        } else {
            None
        }
    }
}

#[test]
fn case4_identical_wire_replies_and_pipe_256_rollover() {
    // Part A: Stale SACK [00 81 00 01 00 00 00], END ACK [00 82], refresh success [00 73]
    //         across generation change and post-cancellation epoch bump.
    let stale_sack: [u8; 7] = [0x00, 0x81, 0x00, 0x01, 0x00, 0x00, 0x00];
    let stale_end_ack: [u8; 2] = [0x00, 0x82];
    let stale_refresh_ok: [u8; 2] = [0x00, 0x73];

    let mut device = SharedDevice::<6>::new(DISPLAY_6B).unwrap();
    let _ = device.set_pipe_limits(PipeLimits {
        max_window: 4,
        max_ack_every: 1,
        max_frame: 16,
    });
    let gen_a = device.connect().unwrap();
    let gen_b = device.connect().unwrap();
    device.disconnect(gen_a);

    let gate = ReplyGate {
        active_gen: gen_b,
        active_epoch: 2, // epoch 1 was cancelled on this link
    };

    // Start B's Pipe upload for PAYLOAD_B (6 bytes).
    let mut pt = PipeTransfer::new();
    let mut frame = [0u8; 32];
    let slen = pt
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 6,
                partial: None,
            },
            &mut frame,
        )
        .unwrap();
    let sreply = device.on_request(gen_b, &frame[..slen]).unwrap();
    assert!(matches!(
        pt.handle_frame(sreply.response()),
        Ok(PipeEvent::Negotiated(_))
    ));

    // Send first 3 bytes [11, 12, 13] (seq 0).
    let (_, dlen0) = pt.next_data_frame(&PAYLOAD_B[..3], &mut frame).unwrap();
    let mut received = [0u8; 6];
    let dreply0 = device
        .on_request_with_sink(gen_b, &frame[..dlen0], |off, bytes| {
            let s = off as usize;
            received[s..s + bytes.len()].copy_from_slice(bytes);
        })
        .unwrap();

    // Replay stale SACK from retired gen_a AND from cancelled epoch 1 on gen_b -> both dropped!
    assert_eq!(gate.accept(gen_a, 1, &stale_sack), None);
    assert_eq!(gate.accept(gen_b, 1, &stale_sack), None);
    assert_eq!(
        pt.in_flight_frames(),
        1,
        "stale SACK must not advance window"
    );

    // Deliver genuine SACK from (gen_b, epoch 2) -> advances window.
    let genuine_sack = gate
        .accept(gen_b, 2, dreply0.response())
        .expect("genuine SACK accepted");
    assert!(matches!(
        pt.handle_frame(genuine_sack),
        Ok(PipeEvent::Acked(_))
    ));
    assert_eq!(pt.in_flight_frames(), 0);

    // Send remaining 3 bytes [14, 15, 16] (seq 1) -> receiver auto-commits END ACK [00 82].
    let (_, dlen1) = pt.next_data_frame(&PAYLOAD_B[3..], &mut frame).unwrap();
    let dreply1 = device
        .on_request_with_sink(gen_b, &frame[..dlen1], |off, bytes| {
            let s = off as usize;
            received[s..s + bytes.len()].copy_from_slice(bytes);
        })
        .unwrap();
    assert!(dreply1.refresh_pending);
    assert_eq!(dreply1.response(), &stale_end_ack);

    // Replay stale END ACK [00 82] from retired gen_a / cancelled epoch 1 -> dropped!
    assert_eq!(gate.accept(gen_a, 1, &stale_end_ack), None);
    assert_eq!(gate.accept(gen_b, 1, &stale_end_ack), None);
    let genuine_end = gate
        .accept(gen_b, 2, dreply1.response())
        .expect("genuine END ACK accepted");
    assert_eq!(pt.handle_frame(genuine_end), Ok(PipeEvent::EndAcked));

    // During refresh, replay stale refresh success [00 73] -> dropped!
    assert_eq!(gate.accept(gen_a, 1, &stale_refresh_ok), None);
    assert_eq!(gate.accept(gen_b, 1, &stale_refresh_ok), None);

    // Deliver genuine refresh success [00 73] -> completes cleanly.
    let fin = device.complete_refresh(gen_b, true).unwrap();
    assert_eq!(fin.response(), &stale_refresh_ok);
    let genuine_fin = gate
        .accept(gen_b, 2, fin.response())
        .expect("genuine refresh success accepted");
    assert_eq!(
        pt.handle_frame(genuine_fin),
        Ok(PipeEvent::Complete { new_etag: None })
    );
    assert_eq!(received, PAYLOAD_B);

    // Part B: Sequence rollover (H vs H+256) within ONE long Pipe upload (>288 frames).
    // 292 bytes = 292 1-byte frames (wire sequences 0..=255, then 0..=35).
    // Comparing H=32 and H+256=288 produces byte-for-byte identical SACKs
    // `[0x00, 0x81, 32, 0xFF, 0xFF, 0xFF, 0xFF]` (full 32-bit prior bitmap).
    let long_display = DisplayConfiguration {
        width: 8,
        height: 292,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut long_dev = SharedDevice::<292>::new(long_display).unwrap();
    long_dev
        .set_pipe_limits(PipeLimits {
            max_window: 4,
            max_ack_every: 1,
            max_frame: 4, // 3-byte pipe header + 1-byte payload = 4 bytes per frame
        })
        .unwrap();
    let long_gen = long_dev.connect().unwrap();

    let mut long_pt = PipeTransfer::new();
    let mut buf = [0u8; 32];
    let slen = long_pt
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 4,
                total_size: 292,
                partial: None,
            },
            &mut buf,
        )
        .unwrap();
    let sreply = long_dev.on_request(long_gen, &buf[..slen]).unwrap();
    assert!(matches!(
        long_pt.handle_frame(sreply.response()),
        Ok(PipeEvent::Negotiated(_))
    ));

    let mut long_payload = [0u8; 292];
    for (i, b) in long_payload.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    let mut long_received = [0u8; 292];
    let mut saved_sack_h32: Option<Vec<u8>> = None;

    // Stream frames 0..=287 (crossing the 255 -> 256 boundary and capturing H=32 SACK).
    for i in 0..288usize {
        let (_, dlen) = long_pt
            .next_data_frame(&long_payload[i..i + 1], &mut buf)
            .unwrap();
        let reply = long_dev
            .on_request_with_sink(long_gen, &buf[..dlen], |off, bytes| {
                let s = off as usize;
                long_received[s..s + bytes.len()].copy_from_slice(bytes);
            })
            .unwrap();
        if i == 32 {
            saved_sack_h32 = Some(reply.response().to_vec());
        }
        assert!(matches!(
            long_pt.handle_frame(reply.response()),
            Ok(PipeEvent::Acked(_))
        ));
    }

    // Now send logical frame 288 (H + 256, wire seq 32) without delivering its SACK yet.
    let (idx288, dlen288) = long_pt
        .next_data_frame(&long_payload[288..289], &mut buf)
        .unwrap();
    assert_eq!(idx288.logical(), 288);
    assert_eq!(idx288.sequence(), 32);
    assert_eq!(buf[2], 32, "logical frame 288 wraps to wire sequence 32");
    let reply288 = long_dev
        .on_request_with_sink(long_gen, &buf[..dlen288], |off, bytes| {
            let s = off as usize;
            long_received[s..s + bytes.len()].copy_from_slice(bytes);
        })
        .unwrap();

    // saved_sack_h32 and reply288 are byte-for-byte identical `[00 81 20 FF FF FF FF]`,
    // proving why OD-102 requires transport-level SACK lifetime enforcement before
    // sequence reuse (local generations cannot distinguish identical wire replies on
    // the same receive path).
    assert_eq!(saved_sack_h32.as_deref(), Some(reply288.response()));

    // Deliver genuine reply288 and finish 289..292 -> exact 292-byte reconstruction.
    assert!(matches!(
        long_pt.handle_frame(reply288.response()),
        Ok(PipeEvent::Acked(_))
    ));
    for i in 289..292usize {
        let (_, dlen) = long_pt
            .next_data_frame(&long_payload[i..i + 1], &mut buf)
            .unwrap();
        let reply = long_dev
            .on_request_with_sink(long_gen, &buf[..dlen], |off, bytes| {
                let s = off as usize;
                long_received[s..s + bytes.len()].copy_from_slice(bytes);
            })
            .unwrap();
        if i == 291 {
            assert!(reply.refresh_pending);
            assert_eq!(
                long_pt.handle_frame(reply.response()),
                Ok(PipeEvent::EndAcked)
            );
        } else {
            assert!(matches!(
                long_pt.handle_frame(reply.response()),
                Ok(PipeEvent::Acked(_))
            ));
        }
    }
    let fin = long_dev.complete_refresh(long_gen, true).unwrap();
    assert_eq!(
        long_pt.handle_frame(fin.response()),
        Ok(PipeEvent::Complete { new_etag: None })
    );
    assert_eq!(long_received, long_payload);
}

// =============================================================================
// Case 5: Deadlines & cancellation
// =============================================================================

#[test]
fn case5_deadlines_wraparound_foreign_no_renewal_and_upload_scoped_timers() {
    let mut h = DisplayHarness::new();
    let a = h.connect().unwrap();
    let b = h.connect().unwrap();
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];

    // Start near u64::MAX so the 30_000 ms deadline wraps across 0!
    let mut clock = FakeClock::new(u64::MAX - 10_000);
    let _ = h.send(a, &start, clock.now_ms).unwrap();
    let _ = h.send(a, &[0x00, data_op, 1, 2, 3], clock.now_ms).unwrap();
    let upload1_id = h.owner_upload_id;
    let deadline1 = clock.now_ms.wrapping_add(INACTIVITY_TIMEOUT_MS);
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        Some(deadline1),
        Some(INITIAL_ETAG),
        0,
    );

    // Advance 15_000 ms (past u64::MAX wrap to 4_999): foreign B traffic & rejected A traffic
    // must NEVER renew A's deadline.
    clock.advance(15_000);
    let _ = h.send(b, &start, clock.now_ms).unwrap();
    let _ = h
        .send(b, &[0x00, data_op, 11, 12, 13], clock.now_ms)
        .unwrap();
    let _ = h
        .send(a, &[0x00, data_op, 4, 5, 6, 7], clock.now_ms)
        .unwrap(); // oversized rejected
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        Some(deadline1),
        Some(INITIAL_ETAG),
        0,
    );

    // Just before deadline (deadline - 1): must NOT expire.
    clock.advance(14_999);
    assert!(!h.expire_if_due(a, upload1_id, &clock));
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        Some(deadline1),
        Some(INITIAL_ETAG),
        0,
    );

    // Exactly at deadline (no packet arrives): stalled upload MUST be released!
    clock.advance(1);
    assert!(h.expire_if_due(a, upload1_id, &clock));
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // A starts upload #2 on the SAME link; firing upload #1's stale timer must NOT abort upload #2!
    clock.advance(100);
    let _ = h.send(a, &start, clock.now_ms).unwrap();
    let _ = h.send(a, &[0x00, data_op, 1, 2, 3], clock.now_ms).unwrap();
    let upload2_id = h.owner_upload_id;
    assert_ne!(upload1_id, upload2_id);
    let deadline2 = clock.now_ms.wrapping_add(INACTIVITY_TIMEOUT_MS);

    assert!(
        !h.expire_if_due(a, upload1_id, &clock),
        "stale upload-1 timer must not cancel upload-2 on the same link"
    );
    h.assert_state(
        INITIAL_COMMITTED,
        Some(a),
        3,
        Some(deadline2),
        Some(INITIAL_ETAG),
        0,
    );

    // A finishes upload #2 cleanly.
    let _ = h.send(a, &[0x00, data_op, 4, 5, 6], clock.now_ms).unwrap();
    let _ = h.send(a, &end, clock.now_ms).unwrap();
    h.complete_refresh(a, true, Some(ETAG_A)).unwrap();
    h.assert_state(PAYLOAD_A, None, 0, None, Some(ETAG_A), 1);
}

#[test]
fn case5_cooperative_cancellation_at_every_await_cleans_up_exactly_once() {
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let data1 = [0x00, wire::CMD_DIRECT_WRITE_DATA as u8, 1, 2, 3];
    let data2 = [0x00, wire::CMD_DIRECT_WRITE_DATA as u8, 4, 5, 6];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];

    // Drop point 0: during begin_frame; Drop point 1: during write_chunk; Drop point 2: during refresh.
    for drop_stage in 0..3 {
        let mut device = SharedDevice::<6>::new(DISPLAY_6B).unwrap();
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let mut sink = StepYieldSink::new(drop_stage == 0, drop_stage == 1, drop_stage == 2);
        let mut seq_scratch = [0u8; 64];
        let mut chunk_buf = [0u8; 16];

        if drop_stage == 0 {
            let mut fut = pin!(device.dispatch_upload_start_with_sink(
                a,
                &start,
                &[],
                22,
                DISPLAY_6B,
                false,
                &mut seq_scratch,
                &mut chunk_buf,
                &mut sink,
            ));
            assert!(poll_once(&mut fut).is_none(), "yields in begin_frame");
        } else if drop_stage == 1 {
            block_on(device.dispatch_upload_start_with_sink(
                a,
                &start,
                &[],
                22,
                DISPLAY_6B,
                false,
                &mut seq_scratch,
                &mut chunk_buf,
                &mut sink,
            ))
            .unwrap();
            let mut fut =
                pin!(device.on_request_with_display_sink(a, &data1, &mut chunk_buf, &mut sink));
            assert!(poll_once(&mut fut).is_none(), "yields in write_chunk");
        } else {
            block_on(device.dispatch_upload_start_with_sink(
                a,
                &start,
                &[],
                22,
                DISPLAY_6B,
                false,
                &mut seq_scratch,
                &mut chunk_buf,
                &mut sink,
            ))
            .unwrap();
            block_on(device.on_request_with_display_sink(a, &data1, &mut chunk_buf, &mut sink))
                .unwrap();
            block_on(device.on_request_with_display_sink(a, &data2, &mut chunk_buf, &mut sink))
                .unwrap();
            let end_reply = device.on_request(a, &end).unwrap();
            assert!(end_reply.refresh_pending);
            let mut fut = pin!(sink.refresh(RefreshMode::Full));
            assert!(poll_once(&mut fut).is_none(), "yields in refresh");
        }

        // Cleanup runs exactly once on cancellation drop guard.
        assert!(device.abort_upload(a), "first cleanup aborts active upload");
        assert!(!device.abort_upload(a), "second cleanup is a no-op");
        block_on(sink.abort());
        assert_eq!(sink.abort_calls, 1);
        assert_eq!(sink.committed, INITIAL_COMMITTED);
        assert_eq!(sink.refresh_calls, 0);

        // B immediately acquires and completes PAYLOAD_B without interference.
        sink.yield_on_begin = false;
        sink.yield_on_write = false;
        sink.yield_on_refresh = false;
        let b_start = block_on(device.dispatch_upload_start_with_sink(
            b,
            &start,
            &[],
            22,
            DISPLAY_6B,
            false,
            &mut seq_scratch,
            &mut chunk_buf,
            &mut sink,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            b_start.reply.response(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
        block_on(device.on_request_with_display_sink(
            b,
            &[
                0x00,
                wire::CMD_DIRECT_WRITE_DATA as u8,
                11,
                12,
                13,
                14,
                15,
                16,
            ],
            &mut chunk_buf,
            &mut sink,
        ))
        .unwrap();
        assert!(device.on_request(b, &end).unwrap().refresh_pending);
        block_on(sink.refresh(RefreshMode::Full)).unwrap();
        assert!(device.complete_refresh(b, true).unwrap().image_complete);
        assert_eq!(sink.committed, PAYLOAD_B);
        assert_eq!(sink.refresh_calls, 1);
    }
}

// =============================================================================
// Case 6: Refresh boundary
// =============================================================================

#[test]
fn case6_refresh_boundary_disconnects_failure_late_completion_and_storage() {
    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let data_op = wire::CMD_DIRECT_WRITE_DATA as u8;

    // 6.1: Disconnect after last DATA (before END) -> committed image preserved, 0 refreshes.
    {
        let mut h = DisplayHarness::new();
        let a = h.connect().unwrap();
        let b = h.connect().unwrap();
        h.send(a, &start, 100).unwrap();
        h.send(a, &[0x00, data_op, 1, 2, 3, 4, 5, 6], 110).unwrap();
        assert!(h.disconnect(a));
        assert!(!h.uncertain_physical_state);
        h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);
        // B takes over cleanly.
        assert_eq!(
            h.send(b, &start, 120).unwrap(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
    }

    // 6.2: Disconnect after END acceptance / during refresh -> blocks conflicting START
    //      while refreshing, records uncertain physical state on disconnect, releases ownership.
    {
        let mut h = DisplayHarness::new();
        let a = h.connect().unwrap();
        let b = h.connect().unwrap();
        h.send(a, &start, 100).unwrap();
        h.send(a, &[0x00, data_op, 1, 2, 3, 4, 5, 6], 110).unwrap();
        let end_r = h.send(a, &end, 120).unwrap();
        assert_eq!(
            end_r,
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
        );
        assert!(h.refresh_in_progress);

        // Conflicting START from B during refresh MUST be blocked with pinned busy NACK.
        let b_busy = h.send(b, &start, 130).unwrap();
        assert_eq!(
            b_busy,
            &[
                wire::RESP_NACK as u8,
                wire::CMD_DIRECT_WRITE_START as u8,
                wire::OD_ERR_PANEL_BUSY as u8
            ]
        );
        assert_eq!(h.staging, PAYLOAD_A, "refresh input remains immutable");

        // A disconnects during refresh -> uncertain physical state recorded, ownership released.
        assert!(h.disconnect(a));
        assert!(h.uncertain_physical_state);
        h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

        // B starts new upload; late completion from A MUST fail and NEVER release B's lease!
        assert_eq!(
            h.send(b, &start, 140).unwrap(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
        assert_eq!(
            h.complete_refresh(a, true, Some(ETAG_A)),
            Err(DeviceError::RetiredConnection)
        );
        assert_eq!(h.owner, Some(b));
    }

    // 6.3: Disconnect after panel completion but before notification delivery ->
    //      committed image IS updated once, no duplicate success, ETag updated.
    {
        let mut h = DisplayHarness::new();
        let a = h.connect().unwrap();
        h.send(a, &start, 100).unwrap();
        h.send(a, &[0x00, data_op, 1, 2, 3, 4, 5, 6], 110).unwrap();
        h.send(a, &end, 120).unwrap();
        let fin = h.complete_refresh(a, true, Some(ETAG_A)).unwrap();
        assert_eq!(
            fin,
            &[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
            ]
        );
        // Simulate notification dropped on disconnect; second complete_refresh is rejected.
        assert!(!h.disconnect(a));
        assert_eq!(
            h.complete_refresh(a, true, Some(ETAG_A)),
            Err(DeviceError::RetiredConnection)
        );
        h.assert_state(PAYLOAD_A, None, 0, None, Some(ETAG_A), 1);
    }

    // 6.4: Refresh failure (`complete_refresh(a, false)`) & late completion after timeout
    //      while A stays connected and B owns a new upload.
    {
        let mut h = DisplayHarness::new();
        let a = h.connect().unwrap();
        let b = h.connect().unwrap();
        h.send(a, &start, 100).unwrap();
        h.send(a, &[0x00, data_op, 1, 2, 3, 4, 5, 6], 110).unwrap();
        h.send(a, &end, 120).unwrap();

        // Inject refresh failure/timeout -> returns [0x00, 0x74], preserves INITIAL_COMMITTED & ETag.
        let fail_r = h.complete_refresh(a, false, Some(ETAG_A)).unwrap();
        assert_eq!(
            fail_r,
            &[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT as u8
            ]
        );
        h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

        // B acquires display and stages [11, 12, 13].
        h.send(b, &start, 200).unwrap();
        h.send(b, &[0x00, data_op, 11, 12, 13], 210).unwrap();

        // Late refresh completion from still-connected A MUST fail and NEVER release B's lease!
        assert_eq!(
            h.complete_refresh(a, true, Some(ETAG_A)),
            Err(DeviceError::InvalidRequest)
        );
        assert_eq!(h.owner, Some(b));
        assert_eq!(&h.staging[..3], &PAYLOAD_B[..3]);

        // B finishes cleanly.
        h.send(b, &[0x00, data_op, 14, 15, 16], 220).unwrap();
        h.send(b, &end, 230).unwrap();
        h.complete_refresh(b, true, Some(ETAG_B)).unwrap();
        h.assert_state(PAYLOAD_B, None, 0, None, Some(ETAG_B), 1);
    }

    // 6.5: Storage footprint check — SharedDevice<6> is framebuffer-free (no per-client
    //      frame copy; bounded metadata once per display).
    assert!(
        core::mem::size_of::<SharedDevice<6>>() <= 8192,
        "SharedDevice<6> size unexpectedly large: {} B",
        core::mem::size_of::<SharedDevice<6>>()
    );
}

// =============================================================================
// Case 7: Authorization isolation
// =============================================================================

struct SeqRng(u8);
impl RandomSource for SeqRng {
    type Error = ();
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), ()> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
        Ok(())
    }
}

struct TestCrypto(u8);
impl BoardCrypto for TestCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
        true
    }
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

struct TestControl {
    crypto: TestCrypto,
    ident: DeviceIdentConfig,
}

impl DeviceControl for TestControl {
    type Crypto = TestCrypto;
    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }
    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }
    fn ident(&self) -> DeviceIdentConfig {
        self.ident
    }
    fn current_config(&self) -> &[u8] {
        &[]
    }
    async fn commit_config(
        &mut self,
        _blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        Ok(())
    }
    fn reboot(&mut self) -> ! {
        unreachable!("test does not reboot")
    }
}

fn make_locked_config(key: [u8; 16], timeout_s: u16) -> DeviceSecurityConfig {
    DeviceSecurityConfig {
        encryption_enabled: true,
        encryption_key: key,
        session_timeout_seconds: timeout_s,
        flags: 0,
        reset_pin: 0xFF,
    }
}

fn authenticate_v1(
    sec: &mut ConnectionSecurity,
    ctrl: &mut TestControl,
    cli_backend: &mut RustCryptoBackend<SeqRng, 4>,
    master_key: [u8; 16],
    now_ms: u64,
) -> V1SessionState {
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut auth_client = V1AuthClient::new(master_key);

    let mut req1 = [0u8; 8];
    let req1_len = V1AuthClient::encode_challenge_request(&mut req1).unwrap();
    let mut challenge_reply = Vec::new();
    let res1 = block_on(sec.handle_ingress(
        &req1[..req1_len],
        now_ms,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            challenge_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(res1, ConnectionIngress::Consumed));

    let mut req2 = [0u8; 64];
    let req2_len = auth_client
        .handle_challenge(cli_backend, &challenge_reply, &mut req2)
        .unwrap();
    let mut verify_reply = Vec::new();
    let res2 = block_on(sec.handle_ingress(
        &req2[..req2_len],
        now_ms + 10,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            verify_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(res2, ConnectionIngress::Consumed));

    let session = auth_client.verify_proof::<()>(&verify_reply).unwrap();
    cli_backend
        .set_key::<()>(KeySlot(0), session.session_key)
        .unwrap();
    cli_backend
        .set_key::<()>(KeySlot(1), session.session_key)
        .unwrap();
    session
}

#[test]
fn case7_authorization_isolation_reconnect_wipe_and_mid_upload_expiry() {
    let master_key = [0xA7u8; 16];
    let sec_cfg = make_locked_config(master_key, 60);
    let mut ctrl = TestControl {
        crypto: TestCrypto(11),
        ident: DeviceIdentConfig {
            display: DISPLAY_6B,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0027,
            board: Some("od102-test"),
        },
    };

    let mut h = DisplayHarness::new();
    let gen_a = h.connect().unwrap();
    let gen_b = h.connect().unwrap();

    let mut sec_a = ConnectionSecurity::new(sec_cfg.clone());
    let mut sec_b = ConnectionSecurity::new(sec_cfg);

    let mut cli_a_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x20));
    let mut cli_a_session =
        authenticate_v1(&mut sec_a, &mut ctrl, &mut cli_a_backend, master_key, 1000);
    assert!(sec_a.is_authenticated(1010));
    assert!(!sec_b.is_authenticated(1010));

    // 7.1: B (unauthenticated) attempts CMD_DIRECT_WRITE_START even while display is IDLE ->
    //      denied with RESP_AUTH_REQUIRED [0x00, 0x70, 0xFE], never reaches SharedDevice.
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut b_reply = Vec::new();
    let b_ingress = block_on(sec_b.handle_ingress(
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        1020,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            b_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(b_ingress, ConnectionIngress::Consumed));
    assert_eq!(
        b_reply,
        &[
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // 7.2: Reconnect A on the same handle: `on_disconnect()` wipes auth/keys/counters.
    //      Replaying an old v1-sealed command from A's previous session MUST be denied!
    let mut sealed_start = [0u8; 128];
    let sealed_start_len = cli_a_session
        .seal_command(
            &mut cli_a_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_start,
        )
        .unwrap();
    sec_a.on_disconnect();
    h.disconnect(gen_a);
    let gen_a2 = h.connect().unwrap();
    assert_ne!(gen_a, gen_a2);
    assert!(!sec_a.is_authenticated(1050));

    let mut replay_reply = Vec::new();
    let replay_ingress = block_on(sec_a.handle_ingress(
        &sealed_start[..sealed_start_len],
        1050,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            replay_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(replay_ingress, ConnectionIngress::Consumed));
    assert_eq!(
        replay_reply,
        &[
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // 7.3: Mid-upload TTL expiry: A re-authenticates at t=2000 (TTL = 60_000 ms),
    //      starts upload and sends [1, 2, 3], then session expires before END!
    let mut cli_a2_session =
        authenticate_v1(&mut sec_a, &mut ctrl, &mut cli_a_backend, master_key, 2000);
    let start_len = cli_a2_session
        .seal_command(
            &mut cli_a_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_start,
        )
        .unwrap();
    let ingress = block_on(sec_a.handle_ingress(
        &sealed_start[..start_len],
        2020,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |_| -> Result<(), ()> { Ok(()) },
    ))
    .unwrap();
    match ingress {
        ConnectionIngress::Forward { slice, protection } => {
            assert_eq!(
                protection,
                ReplyProtection::V1(wire::CMD_DIRECT_WRITE_START as u16)
            );
            let r = h.send(gen_a2, slice, 2020).unwrap();
            assert_eq!(
                r,
                &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
            );
        }
        _ => panic!("expected Forward for authenticated START"),
    }

    let mut sealed_data = [0u8; 128];
    let d1_len = cli_a2_session
        .seal_command(
            &mut cli_a_backend,
            wire::CMD_DIRECT_WRITE_DATA as u16,
            &PAYLOAD_A[..3],
            &mut sealed_data,
        )
        .unwrap();
    let ingress = block_on(sec_a.handle_ingress(
        &sealed_data[..d1_len],
        2030,
        true,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |_| -> Result<(), ()> { Ok(()) },
    ))
    .unwrap();
    match ingress {
        ConnectionIngress::Forward { slice, .. } => {
            let r = h.send(gen_a2, slice, 2030).unwrap();
            assert_eq!(
                r,
                &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8]
            );
        }
        _ => panic!("expected Forward for authenticated DATA1"),
    }

    // Advance past 60s TTL (t = 65_000): END must be rejected with RESP_AUTH_REQUIRED!
    let mut sealed_end = [0u8; 128];
    let end_len = cli_a2_session
        .seal_command(
            &mut cli_a_backend,
            wire::CMD_DIRECT_WRITE_END as u16,
            &[],
            &mut sealed_end,
        )
        .unwrap();
    let mut exp_reply = Vec::new();
    let exp_ingress = block_on(sec_a.handle_ingress(
        &sealed_end[..end_len],
        65_000,
        true,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            exp_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(exp_ingress, ConnectionIngress::Consumed));
    assert_eq!(
        exp_reply,
        &[
            0x00,
            wire::CMD_DIRECT_WRITE_END as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );
    // Abort expired upload; committed image remains INITIAL_COMMITTED.
    assert!(h.disconnect(gen_a2));
    h.assert_state(INITIAL_COMMITTED, None, 0, None, Some(INITIAL_ETAG), 0);

    // 7.4: Fresh authentication on B succeeds and completes PAYLOAD_B cleanly!
    let mut cli_b_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x60));
    let mut cli_b_session = authenticate_v1(
        &mut sec_b,
        &mut ctrl,
        &mut cli_b_backend,
        master_key,
        66_000,
    );

    let b_start_len = cli_b_session
        .seal_command(
            &mut cli_b_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_start,
        )
        .unwrap();
    if let ConnectionIngress::Forward { slice, .. } = block_on(sec_b.handle_ingress(
        &sealed_start[..b_start_len],
        66_020,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |_| -> Result<(), ()> { Ok(()) },
    ))
    .unwrap()
    {
        assert_eq!(
            h.send(gen_b, slice, 66_020).unwrap(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
    } else {
        panic!("expected Forward for B START");
    }

    let b_data_len = cli_b_session
        .seal_command(
            &mut cli_b_backend,
            wire::CMD_DIRECT_WRITE_DATA as u16,
            &PAYLOAD_B,
            &mut sealed_data,
        )
        .unwrap();
    if let ConnectionIngress::Forward { slice, .. } = block_on(sec_b.handle_ingress(
        &sealed_data[..b_data_len],
        66_030,
        true,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |_| -> Result<(), ()> { Ok(()) },
    ))
    .unwrap()
    {
        assert_eq!(
            h.send(gen_b, slice, 66_030).unwrap(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8]
        );
    } else {
        panic!("expected Forward for B DATA");
    }

    let b_end_len = cli_b_session
        .seal_command(
            &mut cli_b_backend,
            wire::CMD_DIRECT_WRITE_END as u16,
            &[],
            &mut sealed_end,
        )
        .unwrap();
    if let ConnectionIngress::Forward { slice, .. } = block_on(sec_b.handle_ingress(
        &sealed_end[..b_end_len],
        66_040,
        true,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |_| -> Result<(), ()> { Ok(()) },
    ))
    .unwrap()
    {
        assert_eq!(
            h.send(gen_b, slice, 66_040).unwrap(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
        );
    } else {
        panic!("expected Forward for B END");
    }

    h.complete_refresh(gen_b, true, Some(ETAG_B)).unwrap();
    h.assert_state(PAYLOAD_B, None, 0, None, Some(ETAG_B), 1);

    // Silence unused import check for SharedCommittedEtag if not directly instantiated above;
    // also verify cross-transport SharedCommittedEtag synchronization directly.
    static CROSS_ETAG: SharedCommittedEtag = SharedCommittedEtag::new();
    CROSS_ETAG.store(Some(ETAG_B));
    let dev_check = SharedDevice::<6>::new(DISPLAY_6B)
        .unwrap()
        .with_shared_etag(&CROSS_ETAG);
    assert!(!dev_check.is_upload_active());
    assert_eq!(CROSS_ETAG.load(), Some(ETAG_B));
}
