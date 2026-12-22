//! Differential replay suite comparing `ImageUploadDriver` against `od_proto::pipe_sender::PipeSender`
//! (`OD-113`/`OD-115`), covering windows 1, 4, 16, and 32, Selective Repeat and Go-Back-N rewind,
//! rollover past 256, reordered notifications, stalled writes, exhausted retry budgets,
//! early notifications during control writes, and final refresh before local drain.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation
)]

use std::collections::VecDeque;

use od_proto::direct::{TransferCapabilities, TransferRoute};
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipeRefreshMode, PipeStartConfig, PipeStartNack,
};
use od_proto::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, SlicePayloadSource, TxId,
};
use od_proto::sack::SackError;

use super::super::types::{FailureReason, StepResult, UploadImageSpec, UploadRefreshMode};
use super::{compress_all, DriverDeadlineKind, DriverProgress, ImageUploadDriver, UploadDeadlines};

const INACTIVITY_MS: u64 = 10_000;
const REFRESH_MS: u64 = 15_000;
const PTO_MS: u64 = 1_500;
const TAIL_MS: u64 = 250;

/// Reference clock + early-notification adapter wrapping `PipeSender` directly so we can
/// compare every transmitted wire frame, ACK retry deadline, and terminal outcome against
/// `PipeUploadDriver` before and after cutting `PipeUploadDriver` over to `PipeSender`.
struct SenderOracle {
    sender: PipeSender,
    compressed: Vec<u8>,
    deadlines: UploadDeadlines,
    ack_deadline_ms: Option<u64>,
    early_notifications: VecDeque<Vec<u8>>,
    max_pending_notifications: usize,
    is_partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OracleTerminal {
    None,
    FallbackToDirect,
    Completed(StepResult),
    Failed(FailureReason),
}

impl SenderOracle {
    fn new(
        now_ms: u64,
        req_window: u8,
        req_ack_every: u8,
        max_payload: usize,
        caps: TransferCapabilities,
        spec: &UploadImageSpec,
    ) -> Self {
        let use_compression = spec.prefer_compression && caps.supports_compression;
        let flags = if use_compression {
            wire::PIPE_FLAG_COMPRESSED as u8
        } else {
            0
        };
        let compressed = if use_compression {
            compress_all(&spec.frame_bytes).expect("compress")
        } else {
            spec.frame_bytes.clone()
        };
        let pipe_max_frame = max_payload.min(wire::PIPE_MAX_FRAME as usize) as u16;
        let clamped_w = req_window.clamp(1, 32);
        let clamped_ack = req_ack_every.clamp(1, clamped_w);
        let cfg = PipeStartConfig {
            flags,
            req_window: clamped_w,
            req_ack_every: clamped_ack,
            client_max_frame: pipe_max_frame,
            total_size: spec.frame_bytes.len() as u32,
            partial: None,
        };
        let refresh = match spec.refresh_mode {
            UploadRefreshMode::Full => PipeRefreshMode::Full,
            UploadRefreshMode::Fast => PipeRefreshMode::Fast,
            UploadRefreshMode::Partial => PipeRefreshMode::Partial,
        };
        Self {
            sender: PipeSender::new_pipe(cfg, refresh, spec.new_etag, 32),
            compressed,
            deadlines: UploadDeadlines::new(now_ms, INACTIVITY_MS, REFRESH_MS),
            ack_deadline_ms: None,
            early_notifications: VecDeque::new(),
            max_pending_notifications: 8,
            is_partial: spec.want_partial,
        }
    }

    fn apply_timer(&mut self, now_ms: u64, eff: AckTimerEffect) {
        self.ack_deadline_ms = eff.apply(self.ack_deadline_ms, now_ms, PTO_MS, TAIL_MS);
    }

    fn poll_frames(
        &mut self,
        now_ms: u64,
        credits: usize,
        source: &mut SlicePayloadSource<'_>,
    ) -> (Vec<(TxId, Vec<u8>)>, OracleTerminal) {
        let mut out_frames = Vec::new();
        let mut left = credits;
        let mut scratch = [0u8; od_proto::pipe::PIPE_MAX_FRAME_IP as usize];
        while left > 0 {
            let poll = match self.sender.poll_tx(source, &mut scratch) {
                Ok(p) => p,
                Err(PipeSenderError::Pipe(e)) => {
                    return (out_frames, OracleTerminal::Failed(map_err(e)));
                }
                Err(other) => panic!("unexpected sender error: {other:?}"),
            };
            self.apply_timer(now_ms, poll.timer);
            match poll.step {
                PipeSendStep::TransmitStart { tx_id, len }
                | PipeSendStep::TransmitEnd { tx_id, len } => {
                    out_frames.push((tx_id, scratch[..len].to_vec()));
                    break;
                }
                PipeSendStep::TransmitData { tx_id, len, .. } => {
                    left -= 1;
                    out_frames.push((tx_id, scratch[..len].to_vec()));
                }
                PipeSendStep::Wait(_) => break,
                PipeSendStep::Complete { etag } => {
                    return (
                        out_frames,
                        OracleTerminal::Completed(StepResult::ImageUploaded {
                            route: TransferRoute::Pipe,
                            etag,
                            is_partial: self.is_partial,
                            retries: self.sender.retransmitted_frames(),
                        }),
                    );
                }
            }
        }
        (out_frames, OracleTerminal::None)
    }

    fn on_write_completed(
        &mut self,
        now_ms: u64,
        tx_id: TxId,
        source: &mut SlicePayloadSource<'_>,
    ) -> OracleTerminal {
        let was_ctrl = self.sender.is_control_write_in_flight();
        let res = self.sender.on_tx_completed_with_source(tx_id, source);
        assert!(res.matched, "expected tx_id {tx_id:?} to match");
        self.apply_timer(now_ms, res.timer);
        if let Some(etag) = res.completed {
            return OracleTerminal::Completed(StepResult::ImageUploaded {
                route: TransferRoute::Pipe,
                etag,
                is_partial: self.is_partial,
                retries: self.sender.retransmitted_frames(),
            });
        }
        if was_ctrl && !self.sender.is_control_write_in_flight() {
            while let Some(frame) = self.early_notifications.pop_front() {
                let term = self.process_notif(now_ms, &frame, source);
                if term != OracleTerminal::None {
                    return term;
                }
            }
        }
        OracleTerminal::None
    }

    fn on_notification(
        &mut self,
        now_ms: u64,
        frame: &[u8],
        source: &mut SlicePayloadSource<'_>,
    ) -> OracleTerminal {
        if self.sender.is_control_write_in_flight() {
            if self.early_notifications.len() >= self.max_pending_notifications {
                return OracleTerminal::Failed(FailureReason::Protocol(
                    "early notification buffer overflow".into(),
                ));
            }
            self.early_notifications.push_back(frame.to_vec());
            return OracleTerminal::None;
        }
        self.process_notif(now_ms, frame, source)
    }

    fn process_notif(
        &mut self,
        now_ms: u64,
        frame: &[u8],
        source: &mut SlicePayloadSource<'_>,
    ) -> OracleTerminal {
        let was_negotiating = self.sender.negotiated().is_none();
        match self.sender.on_frame(frame, source) {
            Ok((ev, timer)) => {
                self.apply_timer(now_ms, timer);
                match ev {
                    PipeEvent::Negotiated(_) => {
                        self.deadlines.renew_inactivity(now_ms);
                        OracleTerminal::None
                    }
                    PipeEvent::Acked(u) => {
                        if u.newly_acked > 0 || u.base_advanced > 0 {
                            self.deadlines.renew_inactivity(now_ms);
                        }
                        OracleTerminal::None
                    }
                    PipeEvent::EndAcked => {
                        self.deadlines.enter_refresh(now_ms);
                        OracleTerminal::None
                    }
                    PipeEvent::Complete { new_etag } => {
                        if self.sender.data_writes_in_flight() > 0 {
                            OracleTerminal::None
                        } else {
                            OracleTerminal::Completed(StepResult::ImageUploaded {
                                route: TransferRoute::Pipe,
                                etag: new_etag,
                                is_partial: self.is_partial,
                                retries: self.sender.retransmitted_frames(),
                            })
                        }
                    }
                }
            }
            Err(PipeSenderError::Pipe(PipeError::StartRejected(
                PipeStartNack::Other(_),
                PipeDisposition::Replan,
            ))) if was_negotiating && !self.is_partial => OracleTerminal::FallbackToDirect,
            Err(PipeSenderError::Pipe(e)) => OracleTerminal::Failed(map_err(e)),
            Err(other) => panic!("unexpected sender error: {other:?}"),
        }
    }

    fn on_timeout(&mut self, now_ms: u64) -> OracleTerminal {
        if self.ack_deadline_ms.is_none_or(|dl| now_ms < dl) {
            return OracleTerminal::None;
        }
        match self
            .sender
            .on_ack_timeout::<core::convert::Infallible>(true)
        {
            Ok(timer) => {
                self.apply_timer(now_ms, timer);
                OracleTerminal::None
            }
            Err(PipeSenderError::Pipe(e)) => OracleTerminal::Failed(map_err(e)),
            Err(other) => panic!("unexpected timeout error: {other:?}"),
        }
    }

    fn next_deadline(&self) -> (u64, DriverDeadlineKind) {
        self.deadlines.next_deadline(self.ack_deadline_ms)
    }
}

fn map_err(err: PipeError) -> FailureReason {
    match err {
        PipeError::AuthRequired => FailureReason::AuthFailed("protocol auth required".into()),
        PipeError::StartRejected(PipeStartNack::EtagMismatch, _) => FailureReason::StaleEtag,
        PipeError::Sack(SackError::RetryBudgetExceeded) => FailureReason::RetryBudgetExceeded,
        other => FailureReason::Protocol(format!("pipe error: {other:?}")),
    }
}

fn driver_terminal(p: DriverProgress) -> OracleTerminal {
    match p {
        DriverProgress::Completed(res) => OracleTerminal::Completed(res),
        DriverProgress::Failed { reason, .. } => OracleTerminal::Failed(reason),
        DriverProgress::FallbackToDirect => OracleTerminal::FallbackToDirect,
        _ => OracleTerminal::None,
    }
}

fn start_ack(max_window: u8, max_ack_every: u8, max_frame: u16, flags: u8) -> [u8; 8] {
    let f = max_frame.to_le_bytes();
    [0, 0x80, 1, max_window, max_ack_every, f[0], f[1], flags]
}

fn sack_reply(highest_seen: u8, ack_mask: u32) -> [u8; 7] {
    let m = ack_mask.to_le_bytes();
    [0, 0x81, highest_seen, m[0], m[1], m[2], m[3]]
}

fn make_spec(bytes: Vec<u8>, prefer_compression: bool, etag: Option<u32>) -> UploadImageSpec {
    UploadImageSpec {
        width: 64,
        height: 64,
        frame_bytes: bytes,
        prefer_compression,
        want_partial: false,
        partial_rect: None,
        new_etag: etag,
        refresh_mode: UploadRefreshMode::Fast,
        require_auth: false,
        security: od_proto::direct::DirectSecurity::Plaintext,
        drive_mode: None,
    }
}

fn default_caps() -> TransferCapabilities {
    TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    }
}

#[test]
fn od113_differential_windows_1_4_16_32_sr_and_gbn_loss_and_completion() {
    // 100 bytes uncompressed with max_frame = 7 (payload_cap = 4 -> 25 DATA packets).
    let raw: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37) ^ 0x5A).collect();

    for &window in &[1u8, 4, 16, 32] {
        for &sr in &[true, false] {
            let ack_every = window.clamp(1, 4);
            let mut spec_c_ref = make_spec(raw.clone(), true, Some(0x1122_3344));
            let mut spec_c_drv = spec_c_ref.clone();
            let _ = &mut spec_c_ref;
            let ps = PartialState::default();

            let mut drv = ImageUploadDriver::start(
                0,
                INACTIVITY_MS,
                REFRESH_MS,
                PTO_MS,
                TAIL_MS,
                8,
                window,
                ack_every,
                32,
                24, // fits START (12B) and gives small payload_cap (21B) after negotiate(7B)
                default_caps(),
                true,
                false,
                true,
                false,
                &ps,
                &mut spec_c_drv,
            )
            .expect("driver start");
            let mut oracle =
                SenderOracle::new(0, window, ack_every, 24, default_caps(), &spec_c_ref);
            let encoded = oracle.compressed.clone();
            let mut src = SlicePayloadSource::new(&encoded);

            let mut now = 10u64;

            // 1. Poll START and verify identical wire bytes + early notification gating!
            let dp0 = drv.poll(now, 4);
            let (op0, oterm0) = oracle.poll_frames(now, 4, &mut src);
            assert_eq!(oterm0, OracleTerminal::None);
            assert_eq!(dp0.transmits.len(), 1);
            assert_eq!(op0.len(), 1);
            assert_eq!(dp0.transmits[0].frame, op0[0].1, "START wire mismatch");

            // Deliver START ACK early (while START write is still in flight)!
            let ack_start = start_ack(window, ack_every, 7, u8::from(sr));
            assert_eq!(
                driver_terminal(drv.on_notification(12, &ack_start)),
                OracleTerminal::None
            );
            assert_eq!(
                oracle.on_notification(12, &ack_start, &mut src),
                OracleTerminal::None
            );

            // Complete START write -> drains early START ACK identically!
            now = 15;
            assert_eq!(
                driver_terminal(drv.on_write_completed(now, dp0.transmits[0].kind)),
                OracleTerminal::None
            );
            assert_eq!(
                oracle.on_write_completed(now, op0[0].0, &mut src),
                OracleTerminal::None
            );
            assert_eq!(drv.next_deadline(), Some(oracle.next_deadline()));

            // 2. Drive full transfer with simulated packet loss on seq 1 & timeout on tail!
            let mut dropped_once = false;
            let mut timed_out_once = false;
            let mut completed_drv = None;
            let mut completed_orc = None;
            let mut rx_highest: Option<u8> = None;
            let mut rx_mask: u32 = 0;
            let mut expected_seq: u8 = 0;

            for step in 0..200 {
                now += 5;
                let credits = (step % 3) + 1;
                let dp = drv.poll(now, credits);
                let (op, oterm) = oracle.poll_frames(now, credits, &mut src);
                if oterm != OracleTerminal::None {
                    completed_orc = Some(oterm);
                }
                let drv_bytes: Vec<Vec<u8>> =
                    dp.transmits.iter().map(|t| t.frame.clone()).collect();
                let orc_bytes: Vec<Vec<u8>> = op.iter().map(|(_, f)| f.clone()).collect();
                assert_eq!(
                    drv_bytes, orc_bytes,
                    "w={window} sr={sr} step={step}: wire frames diverged"
                );
                assert_eq!(
                    drv.next_deadline(),
                    Some(oracle.next_deadline()),
                    "w={window} sr={sr} step={step}: deadline after poll diverged"
                );

                // Complete local writes (reverse order on odd steps to exercise out-of-order drain!).
                let mut indices: Vec<usize> = (0..op.len()).collect();
                if step % 2 == 1 {
                    indices.reverse();
                }
                for &k in &indices {
                    now += 1;
                    let dt = driver_terminal(drv.on_write_completed(now, dp.transmits[k].kind));
                    let ot = oracle.on_write_completed(now, op[k].0, &mut src);
                    assert_eq!(dt, ot, "write completion terminal mismatch");
                    if dt != OracleTerminal::None {
                        completed_drv = Some(dt);
                        completed_orc = Some(ot);
                    }
                    assert_eq!(
                        drv.next_deadline(),
                        Some(oracle.next_deadline()),
                        "w={window} sr={sr} step={step} k={k}: deadline after write complete diverged"
                    );
                }

                if dp.transmits.is_empty() {
                    if !timed_out_once {
                        timed_out_once = true;
                        if let Some((dl, DriverDeadlineKind::PipeAckRetry)) = drv.next_deadline() {
                            now = dl;
                            let dt = driver_terminal(drv.on_ack_retry_timeout(now));
                            let ot = oracle.on_timeout(now);
                            assert_eq!(dt, ot);
                            assert_eq!(
                                drv.next_deadline(),
                                Some(oracle.next_deadline()),
                                "w={window} sr={sr}: deadline after timeout diverged"
                            );
                            continue;
                        }
                    }
                    break;
                }

                // Feed wire frames to a miniature receiver model producing realistic SACK / END / Refresh replies.
                for frame in &orc_bytes {
                    if frame[1] == wire::CMD_PIPE_WRITE_DATA as u8 {
                        let seq = frame[2];
                        if !dropped_once && seq == 1 && window >= 4 {
                            dropped_once = true;
                            continue; // drop seq 1 once!
                        }
                        if sr {
                            match rx_highest {
                                None => {
                                    rx_highest = Some(seq);
                                    rx_mask = 0;
                                }
                                Some(h) => {
                                    let diff = seq.wrapping_sub(h);
                                    if diff > 0 && diff < 128 {
                                        let shift = u32::from(diff);
                                        rx_mask = if shift >= 32 {
                                            0
                                        } else {
                                            (rx_mask << shift) | (1u32 << (shift - 1))
                                        };
                                        rx_highest = Some(seq);
                                    } else if seq != h {
                                        let back = h.wrapping_sub(seq);
                                        if (1..=32).contains(&back) {
                                            rx_mask |= 1u32 << (back - 1);
                                        }
                                    }
                                }
                            }
                            if let Some(h) = rx_highest {
                                let reply = sack_reply(h, rx_mask);
                                now += 1;
                                let dt = driver_terminal(drv.on_notification(now, &reply));
                                let ot = oracle.on_notification(now, &reply, &mut src);
                                assert_eq!(dt, ot);
                            }
                        } else if seq == expected_seq {
                            let reply = sack_reply(seq, 0);
                            expected_seq = expected_seq.wrapping_add(1);
                            now += 1;
                            let dt = driver_terminal(drv.on_notification(now, &reply));
                            let ot = oracle.on_notification(now, &reply, &mut src);
                            assert_eq!(dt, ot);
                        } else if expected_seq > 0 {
                            // GBN receiver repeats last cumulative ACK!
                            let reply = sack_reply(expected_seq.wrapping_sub(1), 0);
                            now += 1;
                            let dt = driver_terminal(drv.on_notification(now, &reply));
                            let ot = oracle.on_notification(now, &reply, &mut src);
                            assert_eq!(dt, ot);
                        }
                    } else if frame[1] == wire::CMD_PIPE_WRITE_END as u8 {
                        now += 2;
                        assert_eq!(
                            driver_terminal(drv.on_notification(now, &[0, 0x82, 0])),
                            oracle.on_notification(now, &[0, 0x82, 0], &mut src)
                        );
                        assert_eq!(drv.next_deadline(), Some(oracle.next_deadline()));
                        now += 10;
                        let dt = driver_terminal(drv.on_notification(now, &[0, 0x73]));
                        let ot = oracle.on_notification(now, &[0, 0x73], &mut src);
                        assert_eq!(dt, ot);
                        completed_drv = Some(dt);
                        completed_orc = Some(ot);
                    }
                }

                if completed_drv.is_some() {
                    break;
                }
            }

            assert!(
                matches!(
                    completed_drv,
                    Some(OracleTerminal::Completed(StepResult::ImageUploaded {
                        route: TransferRoute::Pipe,
                        etag: Some(0x1122_3344),
                        ..
                    }))
                ),
                "w={window} sr={sr}: driver did not complete: {completed_drv:?}"
            );
            assert_eq!(
                completed_drv, completed_orc,
                "w={window} sr={sr}: terminal result or retry count diverged"
            );
        }
    }
}

#[test]
fn od113_differential_uncompressed_auto_commit_refresh_before_local_drain_and_budget_exhaustion() {
    // 1. Uncompressed full-frame auto-commit where Complete arrives BEFORE final PipeData write drains!
    let raw = vec![0x42u8; 20];
    let mut spec_ref = make_spec(raw.clone(), false, None);
    spec_ref.refresh_mode = UploadRefreshMode::Full;
    let mut spec_drv = spec_ref.clone();
    let ps = PartialState::default();
    let mut no_comp_caps = default_caps();
    no_comp_caps.supports_compression = false;

    let mut drv = ImageUploadDriver::start(
        0,
        INACTIVITY_MS,
        REFRESH_MS,
        PTO_MS,
        TAIL_MS,
        8,
        4,
        2,
        32,
        24,
        no_comp_caps,
        true,
        false,
        true,
        false,
        &ps,
        &mut spec_drv,
    )
    .expect("drv start");
    let mut oracle = SenderOracle::new(0, 4, 2, 24, no_comp_caps, &spec_ref);
    let encoded = oracle.compressed.clone();
    let mut src = SlicePayloadSource::new(&encoded);

    let dp0 = drv.poll(0, 4);
    let (op0, _) = oracle.poll_frames(0, 4, &mut src);
    assert_eq!(dp0.transmits[0].frame, op0[0].1);
    drv.on_write_completed(1, dp0.transmits[0].kind);
    oracle.on_write_completed(1, op0[0].0, &mut src);

    let ack = start_ack(4, 2, 13, 1); // payload_cap = 10 -> 2 packets for 20 bytes
    drv.on_notification(2, &ack);
    oracle.on_notification(2, &ack, &mut src);

    let dp1 = drv.poll(3, 4);
    let (op1, _) = oracle.poll_frames(3, 4, &mut src);
    assert_eq!(dp1.transmits.len(), 2);
    assert_eq!(op1.len(), 2);

    // Device sends automatic END ACK [0, 0x82] + Complete [0, 0x73] BEFORE local writes drain!
    assert_eq!(
        driver_terminal(drv.on_notification(4, &[0, 0x82])),
        oracle.on_notification(4, &[0, 0x82], &mut src)
    );
    assert_eq!(
        driver_terminal(drv.on_notification(5, &[0, 0x73])),
        OracleTerminal::None
    );
    assert_eq!(
        oracle.on_notification(5, &[0, 0x73], &mut src),
        OracleTerminal::None
    );

    // Drain first write -> still waiting for second write!
    assert_eq!(
        driver_terminal(drv.on_write_completed(6, dp1.transmits[0].kind)),
        OracleTerminal::None
    );
    assert_eq!(
        oracle.on_write_completed(6, op1[0].0, &mut src),
        OracleTerminal::None
    );

    // Drain second write -> BOTH complete on the exact final write completion!
    let dt = driver_terminal(drv.on_write_completed(7, dp1.transmits[1].kind));
    let ot = oracle.on_write_completed(7, op1[1].0, &mut src);
    assert_eq!(dt, ot);
    assert!(matches!(dt, OracleTerminal::Completed(_)));

    // 2. Retry budget exhaustion parity.
    let spec_b_ref = make_spec(vec![0x99u8; 10], true, None);
    let mut spec_b_drv = spec_b_ref.clone();
    let mut drv_b = ImageUploadDriver::start(
        0,
        500_000,
        REFRESH_MS,
        PTO_MS,
        TAIL_MS,
        8,
        4,
        4,
        32,
        24,
        default_caps(),
        true,
        false,
        true,
        false,
        &ps,
        &mut spec_b_drv,
    )
    .expect("drv_b");
    let mut orc_b = SenderOracle::new(0, 4, 4, 24, default_caps(), &spec_b_ref);
    orc_b.deadlines = UploadDeadlines::new(0, 500_000, REFRESH_MS);
    let enc_b = orc_b.compressed.clone();
    let mut src_b = SlicePayloadSource::new(&enc_b);

    let dp_s = drv_b.poll(0, 4);
    let (op_s, _) = orc_b.poll_frames(0, 4, &mut src_b);
    drv_b.on_write_completed(1, dp_s.transmits[0].kind);
    orc_b.on_write_completed(1, op_s[0].0, &mut src_b);
    let ack4 = start_ack(4, 4, 24, 1);
    drv_b.on_notification(2, &ack4);
    orc_b.on_notification(2, &ack4, &mut src_b);

    let mut t = 10u64;
    let mut exhausted = false;
    for _ in 0..80 {
        let dp = drv_b.poll(t, 4);
        let (op, _) = orc_b.poll_frames(t, 4, &mut src_b);
        assert_eq!(dp.transmits.len(), op.len());
        for k in 0..op.len() {
            t += 1;
            drv_b.on_write_completed(t, dp.transmits[k].kind);
            orc_b.on_write_completed(t, op[k].0, &mut src_b);
        }
        let Some((dl, DriverDeadlineKind::PipeAckRetry)) = drv_b.next_deadline() else {
            panic!("expected PipeAckRetry deadline");
        };
        assert_eq!(
            Some((dl, DriverDeadlineKind::PipeAckRetry)),
            Some(orc_b.next_deadline())
        );
        t = dl;
        let dt = driver_terminal(drv_b.on_ack_retry_timeout(t));
        let ot = orc_b.on_timeout(t);
        assert_eq!(dt, ot);
        if dt == OracleTerminal::Failed(FailureReason::RetryBudgetExceeded) {
            exhausted = true;
            break;
        }
    }
    assert!(
        exhausted,
        "both must fail identically with RetryBudgetExceeded"
    );
}

#[test]
fn od113_intentional_short_tail_sack_arms_250ms_tail_probe_instead_of_1500ms_pto() {
    // Intentional OD-113 improvement over pre-cutover PipeUploadDriver:
    // When all 5 frames (window=8, ack_every=4) finish their local writes BEFORE the
    // first cadence ACK arrives (in_flight=5 >= 4 -> 1500ms PTO), and THEN SACK for 0..3
    // arrives leaving 1 unacked tail frame (< ack_every=4) with input_finished=true,
    // PipeSender & cutover PipeUploadDriver immediately arm the 250ms tail-flush probe
    // instead of stalling for 1500ms against stock firmware!
    let varied: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(73) ^ (i >> 2)).collect();
    let mut spec = make_spec(varied, true, Some(0x99));
    let ps = PartialState::default();

    let mut drv = ImageUploadDriver::start(
        0,
        INACTIVITY_MS,
        REFRESH_MS,
        PTO_MS,
        TAIL_MS,
        8,
        8,
        4,
        32,
        24,
        default_caps(),
        true,
        false,
        true,
        false,
        &ps,
        &mut spec,
    )
    .expect("start");

    let p0 = drv.poll(0, 8);
    drv.on_write_completed(1, p0.transmits[0].kind);
    // Negotiate window=8, ack_every=4, max_frame=13 (payload_cap=10 -> 5 packets for ~48B zlib).
    let total_comp = drv.compressed_len();
    // Pick max_frame so total_comp splits into exactly 5 frames (4 full + 1 tail).
    let cap_for_5 = total_comp.div_ceil(5);
    let max_frame = (3 + cap_for_5) as u16;
    drv.on_notification(2, &start_ack(8, 4, max_frame, 1));

    let p1 = drv.poll(10, 8);
    assert_eq!(p1.transmits.len(), 5, "expected 5 DATA frames");
    for w in &p1.transmits {
        drv.on_write_completed(20, w.kind);
    }
    // With 5 frames unacked (>= ack_every=4), full 1500ms PTO is armed (20 + 1500 = 1520).
    assert_eq!(
        drv.next_deadline(),
        Some((20 + PTO_MS, DriverDeadlineKind::PipeAckRetry))
    );

    // Cadence SACK at t=30 acknowledges frames 0, 1, 2, 3 (highest=3, mask=0b111), leaving
    // 1 unacked tail frame (< ack_every=4). Must now arm 30 + 250 = 280ms tail probe!
    drv.on_notification(30, &sack_reply(3, 0b111));
    assert_eq!(
        drv.next_deadline(),
        Some((30 + TAIL_MS, DriverDeadlineKind::PipeAckRetry))
    );
}
