//! Shared transport-neutral security dispatch helpers (`OD-29`) used by both
//! `od-device-net` (TCP/UDP) and `od-device-ble` (GATT) so encrypted multi-chunk
//! config reads and live SEC2 fragment streaming stay single-source-of-truth.

use od_proto::generated::wire_constants as wire;

use super::sec2_dispatch::{seal_v1_reply_session, v1_sealed_fits};
use super::v1::DeviceAuthSession;
use crate::command_dispatch::ConfigReadCursor;
#[cfg(feature = "sec2-ecdh")]
use crate::control::BoardCrypto;
use crate::control::{
    config_read_chunk_count, encode_config_chunk, BlockCipher128, MAX_CONFIG_CHUNK_FRAME_LEN,
};

/// Error returned by [`stream_encrypted_config_read`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncryptedConfigReadError<E> {
    /// At least one sealed chunk exceeds `wire_cap` (`A10`) or failed to seal (`A8`).
    CapacityOrSeal,
    /// Underlying transport send failed.
    Send(E),
}

/// Shared preflight + encode + seal + send loop for multi-chunk `CMD_CONFIG_READ`
/// (`0x0040`) replies across BLE, IP v1, and IP SEC2 transports.
///
/// Runs `fits(plain_len)` for every chunk before sealing or sending any byte (`A10`),
/// then seals each encoded chunk (or `[RESP_NACK, CMD_CONFIG_READ]` on encode error)
/// into a single stack buffer and passes the sealed slice to `send_chunk`.
#[inline(never)]
pub async fn stream_sealed_config_read<E>(
    blob: &[u8],
    fits: impl Fn(usize) -> bool,
    mut seal_chunk: impl FnMut(&[u8], &mut [u8]) -> Option<usize>,
    mut send_chunk: impl core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
) -> Result<u16, EncryptedConfigReadError<E>> {
    let chunks = config_read_chunk_count(blob.len());
    let mut cbuf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
    for idx in 0..chunks {
        let plain_len = encode_config_chunk(blob, idx, &mut cbuf).unwrap_or(2);
        if !fits(plain_len) {
            return Err(EncryptedConfigReadError::CapacityOrSeal);
        }
    }
    let mut cursor = ConfigReadCursor::new(chunks);
    let mut sealed_buf = [0u8; 288];
    while let Some(idx) = cursor.next_chunk_index() {
        let plain = match encode_config_chunk(blob, idx, &mut cbuf) {
            Ok(n) => &cbuf[..n],
            Err(_) => &[wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8],
        };
        let Some(n) = seal_chunk(plain, &mut sealed_buf) else {
            return Err(EncryptedConfigReadError::CapacityOrSeal);
        };
        send_chunk(&sealed_buf[..n])
            .await
            .map_err(EncryptedConfigReadError::Send)?;
        cursor.on_chunk_accepted();
    }
    debug_assert!(cursor.should_clear_reboot_flag());
    Ok(cursor.chunks_sent())
}

/// Streams an encrypted `CMD_CONFIG_READ` (`0x0040`) response chunk-by-chunk (`A9`),
/// preflighting every chunk against `wire_cap` before sending any byte (`A10`) and
/// failing closed without clearing `reboot_flag` on any seal or send error.
#[allow(clippy::too_many_arguments)]
pub async fn stream_encrypted_config_read<E>(
    auth: &mut DeviceAuthSession,
    aes: &dyn BlockCipher128,
    opcode: u16,
    blob: &[u8],
    wire_cap: usize,
    now_ms: u64,
    send_chunk: impl core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
) -> Result<u16, EncryptedConfigReadError<E>> {
    stream_sealed_config_read(
        blob,
        |plain_len| v1_sealed_fits(plain_len, wire_cap),
        |plain, sealed_buf| seal_v1_reply_session(auth, aes, opcode, plain, now_ms, sealed_buf),
        send_chunk,
    )
    .await
}

/// Dispatches one incoming SEC2 (`0x0055` / `0x0056`) fragment over any async
/// transport, enforcing `busy_for_commit` (`A13`) and streaming outbound
/// fragments at the live negotiated `frag_max` (`A12`).
#[cfg(feature = "sec2-ecdh")]
pub async fn dispatch_sec2_transport_frame<C: crate::control::DeviceControl, E>(
    sec2: &mut super::sec2_live::LiveSec2Session,
    frame: &[u8],
    frag_max: usize,
    busy_for_commit: bool,
    control: &mut C,
    config_scratch: &mut [u8],
    mut send_reply: impl core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
) -> Result<super::sec2_live::LiveSec2Outcome, E> {
    sec2.set_claim_mode(control.board_crypto().sec2_claim_mode());
    if frame.len() >= 2 && frame[0] == 0x00 && u32::from(frame[1]) == wire::CMD_SEC_STATUS {
        if frame.len() == 2 {
            let mut status_buf = [0u8; wire::OD_SEC2_STATUS_LEN as usize];
            let len = super::sec2_live::encode_sec_status_reply(
                control,
                sec2.is_active(),
                &mut status_buf,
            );
            send_reply(&status_buf[..len]).await?;
            return Ok(super::sec2_live::LiveSec2Outcome::Replied);
        }
        let nack = [
            wire::RESP_NACK as u8,
            wire::CMD_SEC_STATUS as u8,
            wire::OD_SEC_ERR_MALFORMED as u8,
        ];
        send_reply(&nack).await?;
        return Ok(super::sec2_live::LiveSec2Outcome::Error(
            wire::OD_SEC_ERR_MALFORMED as u8,
        ));
    }
    let (outcome, reply) = sec2
        .step_fragment(frame, busy_for_commit, control, config_scratch)
        .await;
    if let Some(logical) = reply {
        logical
            .send_fragments_async(frag_max, &mut send_reply)
            .await?;
    }
    let err_code = match outcome {
        super::sec2_live::LiveSec2Outcome::Error(c) => Some(c),
        super::sec2_live::LiveSec2Outcome::CommitFailed(_)
        | super::sec2_live::LiveSec2Outcome::RngUnavailable => {
            Some(wire::OD_SEC_ERR_CRYPTO_ERROR as u8)
        }
        _ => None,
    };
    if let Some(code) = err_code {
        let nack = [
            wire::RESP_NACK as u8,
            frame.get(1).copied().unwrap_or(0),
            code,
        ];
        send_reply(&nack).await?;
    }
    Ok(outcome)
}

#[cfg(any(test, kani))]
fn poll_ready_once<F: core::future::Future>(fut: F) -> F::Output {
    let mut fut = core::pin::pin!(fut);
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        core::task::Poll::Ready(out) => out,
        core::task::Poll::Pending => panic!("transport helper future unexpectedly pending"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::config_read::{ConfigReaderStorage, ReadProgress};

    #[test]
    fn od162_stream_sealed_config_read_three_chunks_roundtrips_exactly() {
        // 0x01 SystemConfig (24 B) + 0x2C DataExtended (290 B) + 8 B envelope = 322 B -> 4 chunks.
        let mut pkts = [0u8; 24 + 290];
        pkts[0] = 0;
        pkts[1] = wire::OD_PKT_SYSTEM as u8;
        pkts[2] = wire::OD_IC_TYPE_NRF52840 as u8;
        pkts[24] = 0;
        pkts[25] = wire::OD_PKT_DATA_EXTENDED as u8;
        for (i, b) in pkts[26..].iter_mut().enumerate() {
            *b = (i.wrapping_mul(37).wrapping_add(11) & 0xFF) as u8;
        }
        let mut blob_buf = [0u8; 340];
        let blob_len =
            od_proto::config::encode_config(&pkts, &mut blob_buf).expect("valid config encodes");
        let blob = &blob_buf[..blob_len];
        let expected_chunks = usize::from(config_read_chunk_count(blob.len()));
        assert_eq!(expected_chunks, 4);

        let mut sent_count = 0usize;
        let mut storage = ConfigReaderStorage::<512, 8>::new();
        let mut reader = storage.reader();
        let mut completed = false;

        let res = poll_ready_once(stream_sealed_config_read(
            blob,
            |plain_len| plain_len <= MAX_CONFIG_CHUNK_FRAME_LEN,
            |plain, out| {
                out[..plain.len()].copy_from_slice(plain);
                Some(plain.len())
            },
            |chunk: &[u8]| {
                sent_count += 1;
                let progress = reader.push(chunk).expect("chunk must decode cleanly");
                if progress == ReadProgress::Complete {
                    completed = true;
                }
                core::future::ready(Ok::<(), ()>(()))
            },
        ));
        assert_eq!(res, Ok(expected_chunks as u16));
        assert_eq!(sent_count, expected_chunks);
        assert!(completed);
        assert_eq!(reader.completed(), Some(blob));
    }

    #[test]
    fn od162_stream_sealed_config_read_failure_on_chunk_two_stops_immediately() {
        let blob = [0x5Au8; 250]; // 3 chunks
        let mut sealed_calls = 0usize;
        let mut sent_calls = 0usize;
        let mut reboot_flag = true;

        let res = poll_ready_once(stream_sealed_config_read(
            &blob,
            |_| true,
            |plain, out| {
                sealed_calls += 1;
                out[..plain.len()].copy_from_slice(plain);
                Some(plain.len())
            },
            async |_| {
                sent_calls += 1;
                if sent_calls == 2 {
                    Err("chunk-2-notify-failed")
                } else {
                    Ok(())
                }
            },
        ));
        if res.is_ok() {
            reboot_flag = false;
        }
        assert_eq!(
            res,
            Err(EncryptedConfigReadError::Send("chunk-2-notify-failed"))
        );
        // Chunk 3 must NEVER be sealed or sent after chunk 2 fails.
        assert_eq!(sealed_calls, 2);
        assert_eq!(sent_calls, 2);
        // Caller must NOT clear reboot_flag on partial send failure.
        assert!(reboot_flag);
    }

    #[test]
    fn od162_stream_sealed_config_read_preflight_mtu_drop_sends_zero_chunks() {
        let blob = [0xA5u8; 250]; // 3 chunks: plain lengths 100, 100, 64
        let exact_max = wire::MAX_RESPONSE_DATA_SIZE as usize;
        let mut sealed_calls = 0usize;
        let mut sent_calls = 0usize;

        // Exact limit: 100 B fits all 3 chunks.
        let ok_res = poll_ready_once(stream_sealed_config_read(
            &blob,
            |plain_len| plain_len <= exact_max,
            |plain, out| {
                sealed_calls += 1;
                out[..plain.len()].copy_from_slice(plain);
                Some(plain.len())
            },
            async |_| {
                sent_calls += 1;
                Ok::<(), ()>(())
            },
        ));
        assert_eq!(ok_res, Ok(3));
        assert_eq!(sealed_calls, 3);
        assert_eq!(sent_calls, 3);

        // One byte short (MTU dropped to 99 B): preflight rejects with 0 seals and 0 sends.
        sealed_calls = 0;
        sent_calls = 0;
        let fail_res = poll_ready_once(stream_sealed_config_read(
            &blob,
            |plain_len| plain_len < exact_max,
            |plain, out| {
                sealed_calls += 1;
                out[..plain.len()].copy_from_slice(plain);
                Some(plain.len())
            },
            async |_| {
                sent_calls += 1;
                Ok::<(), ()>(())
            },
        ));
        assert_eq!(fail_res, Err(EncryptedConfigReadError::CapacityOrSeal));
        assert_eq!(sealed_calls, 0);
        assert_eq!(sent_calls, 0);
    }

    #[cfg(feature = "sec2-ecdh")]
    #[test]
    fn od162_sec2_claim_during_ota_busy_is_rejected_without_mutating_config() {
        use crate::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
        use crate::DisplayConfiguration;
        use od_proto::identity::FirmwareTarget;

        struct BusyOtaControl {
            claim_open: bool,
            commit_calls: usize,
            cfg: [u8; 16],
        }
        impl BoardCrypto for BusyOtaControl {
            fn aes_engine(&self) -> &dyn crate::control::BlockCipher128 {
                crate::control::NoopBoardCrypto.aes_engine()
            }
            fn p256_engine(&self) -> &dyn crate::control::P256Provider {
                crate::control::NoopBoardCrypto.p256_engine()
            }
            fn sec2_claim_window_s(&self) -> u16 {
                if self.claim_open {
                    60
                } else {
                    0
                }
            }
            fn consume_sec2_claim_mode(&mut self) {
                self.claim_open = false;
            }
        }
        impl DeviceControl for BusyOtaControl {
            type Crypto = Self;
            fn board_crypto(&self) -> &Self::Crypto {
                self
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                self
            }
            fn ident(&self) -> DeviceIdentConfig {
                DeviceIdentConfig {
                    display: DisplayConfiguration {
                        width: 800,
                        height: 480,
                        color_scheme: 0,
                        supports_partial: true,
                    },
                    target: FirmwareTarget::Nrf52840,
                    panel_ic_type: 1,
                    board: None,
                }
            }
            fn current_config(&self) -> &[u8] {
                &self.cfg
            }
            async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
                self.commit_calls += 1;
                Ok(())
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
        }

        let mut sec2 =
            super::super::sec2_live::LiveSec2Session::new_unclaimed([0x11; 8], 0, 30, 100);
        let mut ctrl = BusyOtaControl {
            claim_open: true,
            commit_calls: 0,
            cfg: [0x22; 16],
        };
        let mut scratch = [0u8; 256];
        let mut replies: [[u8; 64]; 4] = [[0; 64]; 4];
        let mut reply_lens = [0usize; 4];
        let mut reply_count = 0usize;

        // Send a CMD_SEC_CLAIM (0x0055) frame while busy_for_commit = true (OTA active).
        let claim_frame = [0x00, wire::CMD_SEC_CLAIM as u8, 0x01, 0x00, 0x01, 0xAA];
        let outcome = poll_ready_once(dispatch_sec2_transport_frame(
            &mut sec2,
            &claim_frame,
            244,
            true, // OTA active -> busy_for_commit
            &mut ctrl,
            &mut scratch,
            async |r| {
                let n = r.len().min(64);
                replies[reply_count][..n].copy_from_slice(&r[..n]);
                reply_lens[reply_count] = n;
                reply_count += 1;
                Ok::<(), ()>(())
            },
        ))
        .expect("transport send ok");

        assert!(matches!(
            outcome,
            super::super::sec2_live::LiveSec2Outcome::Error(_)
        ));
        assert!(reply_count >= 1);
        assert_eq!(replies[reply_count - 1][0], wire::RESP_NACK as u8);
        assert_eq!(replies[reply_count - 1][1], wire::CMD_SEC_CLAIM as u8);
        assert_eq!(ctrl.commit_calls, 0);
        assert!(
            ctrl.claim_open,
            "claim window must remain open when rejected due to OTA busy"
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Specializing `const LEN` lets CBMC fold slice bounds in `encode_config_chunk` +
    /// `copy_from_slice` while keeping `wire_cap`, `fail_on_idx`, and `seal_fail_idx` symbolic.
    fn verify_stream_sealed_invariants<const LEN: usize>() {
        let blob = [0xABu8; LEN];
        let expected_chunks = usize::from(config_read_chunk_count(LEN));

        let wire_cap: usize = kani::any();
        kani::assume(wire_cap <= 128);
        let fail_on_idx: usize = kani::any(); // 0..expected_chunks fails that chunk; >= fails none
        let seal_fail_idx: usize = kani::any(); // 0..expected_chunks fails seal on that chunk

        let mut sealed_calls = 0usize;
        let mut sent_calls = 0usize;

        let res = poll_ready_once(stream_sealed_config_read(
            &blob,
            |plain_len| plain_len <= wire_cap,
            |plain, out| {
                let idx = sealed_calls;
                sealed_calls += 1;
                if idx == seal_fail_idx {
                    return None;
                }
                out[..plain.len()].copy_from_slice(plain);
                Some(plain.len())
            },
            |chunk: &[u8]| {
                assert!(chunk.len() <= wire_cap);
                let idx = sent_calls;
                sent_calls += 1;
                core::future::ready(if idx == fail_on_idx { Err(()) } else { Ok(()) })
            },
        ));

        match res {
            Ok(_) => {
                assert!(sealed_calls == expected_chunks);
                assert!(sent_calls == expected_chunks);
                assert!(fail_on_idx >= expected_chunks);
                assert!(seal_fail_idx >= expected_chunks);
            }
            Err(EncryptedConfigReadError::CapacityOrSeal) => {
                if sealed_calls == 0 {
                    // Preflight failure MUST happen before sealing or sending a single byte.
                    assert!(sent_calls == 0);
                } else {
                    // Seal failure on `seal_fail_idx` stops immediately without sending that chunk.
                    assert!(seal_fail_idx < expected_chunks);
                    assert!(sealed_calls == seal_fail_idx + 1);
                    assert!(sent_calls == seal_fail_idx);
                }
            }
            Err(EncryptedConfigReadError::Send(())) => {
                assert!(fail_on_idx < expected_chunks);
                assert!(sent_calls == fail_on_idx + 1);
                assert!(sealed_calls == fail_on_idx + 1);
            }
        }
    }

    /// Proves that `stream_sealed_config_read` preflights every chunk before sealing or
    /// sending any byte, and stops immediately on any seal or send failure across 1-, 2-,
    /// and 3-chunk boundary sizes (`0`, `94`, `95`, `191`, `250`).
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_od162_stream_sealed_config_read_preflight_and_chunk_failure_invariants() {
        let case: u8 = kani::any();
        kani::assume(case < 5);
        match case {
            0 => verify_stream_sealed_invariants::<0>(),
            1 => verify_stream_sealed_invariants::<94>(),
            2 => verify_stream_sealed_invariants::<95>(),
            3 => verify_stream_sealed_invariants::<191>(),
            _ => verify_stream_sealed_invariants::<250>(),
        }
    }
}
