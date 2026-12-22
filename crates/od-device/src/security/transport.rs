//! Shared transport-neutral security dispatch helpers (`OD-29`) used by both
//! `od-device-net` (TCP/UDP) and `od-device-ble` (GATT) so encrypted multi-chunk
//! config reads and live SEC2 fragment streaming stay single-source-of-truth.

use od_proto::generated::wire_constants as wire;

use super::sec2_dispatch::{seal_v1_reply_session, v1_sealed_fits};
use super::v1::DeviceAuthSession;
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
pub async fn stream_sealed_config_read<E>(
    blob: &[u8],
    fits: impl Fn(usize) -> bool,
    mut seal_chunk: impl FnMut(&[u8], &mut [u8]) -> Option<usize>,
    mut send_chunk: impl core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
) -> Result<(), EncryptedConfigReadError<E>> {
    let chunks = config_read_chunk_count(blob.len());
    let mut cbuf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
    for idx in 0..chunks {
        let plain_len = encode_config_chunk(blob, idx, &mut cbuf).unwrap_or(2);
        if !fits(plain_len) {
            return Err(EncryptedConfigReadError::CapacityOrSeal);
        }
    }
    let mut sealed_buf = [0u8; 288];
    for idx in 0..chunks {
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
    }
    Ok(())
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
) -> Result<(), EncryptedConfigReadError<E>> {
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
    sec2.set_claim_mode(control.sec2_claim_mode());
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
