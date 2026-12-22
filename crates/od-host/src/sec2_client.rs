//! Host-side FW 3.x SEC2 (`0x0054` status + `0x0056` P-256 ECDH + SECTION 10
//! AES-CCM record layer) client session and [`AsyncTransport`] wrapper.
//!
//! Used by the `od` CLI (`info`, `upload`, `config`, `ota`) when
//! `--encryption-key <HEX32>` or `OD_ENCRYPTION_KEY` is provided.

use std::collections::VecDeque;
use std::io::Read as _;

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2AuthClient, Sec2Reassembler, SEC2_FRAG_HDR_LEN, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::sec2::UID_LEN;
use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, RandomSource, SoftwareAes128};
use od_proto::crypto::{sec2_nonce, CRYPTO_KEY_LEN, CRYPTO_TAG_LEN};
use od_proto::generated::wire_constants as wire;

use crate::coordinator::types::{ConnectFailureKind, CoordinatorEffect, CoordinatorEvent, WriteId};
use crate::update::AsyncTransport;

/// Per-frame H->D SEC2 sealing overhead (`2B opcode + 4B ctr + 12B tag`).
pub const SEC2_H2D_OVERHEAD: usize = wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize;

/// Parses a 32-hex-character (16-byte) encryption key, allowing optional `0x` prefix.
///
/// Validates ASCII hex bytes without slicing on UTF-8 boundaries (`A18`) and
/// never echoes supplied key material in error messages.
pub fn parse_encryption_key_hex(input: &str) -> Result<[u8; CRYPTO_KEY_LEN], String> {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let bytes = hex.as_bytes();
    if let Some(pos) = bytes.iter().position(|b| !b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid non-hex character at byte offset {pos} in encryption key"
        ));
    }
    if bytes.len() != CRYPTO_KEY_LEN * 2 {
        return Err(format!(
            "encryption key must be {} hex characters (16 bytes), got {}",
            CRYPTO_KEY_LEN * 2,
            bytes.len()
        ));
    }
    let hex_val = |b: u8| -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => unreachable!("validated ascii hexdigit"),
        }
    };
    let mut key = [0u8; CRYPTO_KEY_LEN];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in key.iter_mut().zip(pairs) {
        *slot = (hex_val(pair[0]) << 4) | hex_val(pair[1]);
    }
    Ok(key)
}

/// Returns `true` for opcodes that always travel in plaintext even inside a SEC2 session.
#[inline]
pub fn is_always_plaintext_opcode(opcode: u16) -> bool {
    matches!(
        u32::from(opcode),
        wire::CMD_FIRMWARE_VERSION
            | wire::CMD_READ_MSD
            | wire::CMD_READ_IDENT
            | wire::CMD_AUTHENTICATE
            | wire::CMD_SEC_STATUS
            | wire::CMD_SEC_CLAIM
            | wire::CMD_SEC_AUTH
    )
}

/// OS CSPRNG backed by `/dev/urandom` (fails closed if unreadable).
pub struct OsRandomSource;

impl RandomSource for OsRandomSource {
    type Error = String;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| format!("failed to open /dev/urandom: {e}"))?;
        f.read_exact(dest)
            .map_err(|e| format!("failed to read OS randomness: {e}"))
    }
}

/// Active per-connection SEC2 SECTION 10 record-layer state (zeroized on drop).
pub struct Sec2ClientSession {
    k_h2d: [u8; CRYPTO_KEY_LEN],
    k_d2h: [u8; CRYPTO_KEY_LEN],
    tx_counter: u32,
    rx_counter: u32,
}

impl Drop for Sec2ClientSession {
    fn drop(&mut self) {
        self.k_h2d.fill(0);
        self.k_d2h.fill(0);
        self.tx_counter = 0;
        self.rx_counter = 0;
    }
}

impl Sec2ClientSession {
    pub fn new(k_h2d: [u8; CRYPTO_KEY_LEN], k_d2h: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self {
            k_h2d,
            k_d2h,
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    /// Seals an outgoing H->D command frame (`[cmd_hi, cmd_lo, payload...]`),
    /// leaving always-plaintext opcodes untouched.
    pub fn seal_h2d(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        if frame.len() < 2 {
            return Ok(frame.to_vec());
        }
        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
        if is_always_plaintext_opcode(opcode) {
            return Ok(frame.to_vec());
        }
        let next_ctr = self
            .tx_counter
            .checked_add(1)
            .filter(|&c| c < u32::MAX)
            .ok_or_else(|| "SEC2 TX counter exhausted".to_string())?;
        let mut payload = frame[2..].to_vec();
        let nonce = sec2_nonce(false, next_ctr);
        let aad = [wire::OD_SEC2_VERSION as u8, frame[0], frame[1]];
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        ccm_seal_in_place(
            &SoftwareAes128,
            &self.k_h2d,
            &nonce,
            &aad,
            &mut payload,
            &mut tag,
        )
        .map_err(|e| format!("SEC2 seal failed: {e:?}"))?;
        let mut out = Vec::with_capacity(frame.len() + 4 + CRYPTO_TAG_LEN);
        out.push(frame[0]);
        out.push(frame[1]);
        out.extend_from_slice(&next_ctr.to_le_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&tag);
        self.tx_counter = next_ctr;
        Ok(out)
    }

    /// Returns `true` when an unsealed D->H frame is explicitly permitted inside
    /// an active SEC2 session (`SECURITY_V2.md § 9.5`, `A17`):
    /// - 3-byte session-gone `[0x00, cmd_lo, 0xFE]`
    /// - plaintext ACK/NACK for an always-plaintext opcode (`0x0043/44/46/50/54/55/56`)
    fn allows_unsealed_d2h(frame: &[u8]) -> bool {
        if frame.len() < 2 {
            return false;
        }
        if frame.len() == 3
            && frame[0] == wire::RESP_ACK as u8
            && frame[2] == wire::RESP_AUTH_REQUIRED as u8
        {
            return true;
        }
        (frame[0] == wire::RESP_ACK as u8 || frame[0] == wire::RESP_NACK as u8)
            && is_always_plaintext_opcode(u16::from(frame[1]))
    }

    /// Opens an incoming D->H frame inside an active SEC2 session (`A17`):
    /// - `0xE5`-prefixed frames MUST be complete sealed records (`>= 17 B`) with
    ///   strictly increasing counter and valid AES-CCM tag; truncated `0xE5`
    ///   envelopes are rejected.
    /// - Unsealed frames are accepted ONLY if [`Self::allows_unsealed_d2h`] holds;
    ///   unexpected plaintext application replies are rejected.
    pub fn open_d2h(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        if frame.is_empty() {
            return Err("empty D->H frame inside active SEC2 session".into());
        }
        let overhead = wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize;
        if frame[0] == wire::OD_SEC2_SEALED_STATUS as u8 {
            if frame.len() < overhead {
                return Err(format!(
                    "truncated SEC2 sealed frame ({} B < {overhead} B)",
                    frame.len()
                ));
            }
            let ctr = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
            if ctr == 0 || ctr == u32::MAX || ctr <= self.rx_counter {
                return Err(format!(
                    "SEC2 replay/invalid counter {ctr} (last={})",
                    self.rx_counter
                ));
            }
            let mut plain = frame[5..frame.len() - CRYPTO_TAG_LEN].to_vec();
            let tag: [u8; CRYPTO_TAG_LEN] = frame[frame.len() - CRYPTO_TAG_LEN..]
                .try_into()
                .expect("12-byte tag");
            let nonce = sec2_nonce(true, ctr);
            let aad = [
                wire::OD_SEC2_VERSION as u8,
                wire::OD_SEC2_SEALED_STATUS as u8,
            ];
            ccm_open_in_place(&SoftwareAes128, &self.k_d2h, &nonce, &aad, &mut plain, &tag)
                .map_err(|_| "SEC2 D->H integrity verification failed".to_string())?;
            self.rx_counter = ctr;
            return Ok(plain);
        }
        if Self::allows_unsealed_d2h(frame) {
            return Ok(frame.to_vec());
        }
        Err(format!(
            "unexpected unsealed D->H frame ({} B, prefix 0x{:02x}) inside active SEC2 session",
            frame.len(),
            frame[0]
        ))
    }
}

/// Minimal frame send/receive link used by [`sec2_authenticate_async`].
#[allow(async_fn_in_trait)]
pub trait Sec2FrameLink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String>;
    async fn recv_frame(&mut self) -> Result<Vec<u8>, String>;
}

/// Runs `CMD_SEC_STATUS` (`0x0054`) and, if the device is claimed, completes a
/// live P-256 ECDH `CMD_SEC_AUTH` (`0x0056` HELLO/FINISH) handshake.
///
/// Returns `Ok(None)` when the device reports `UNCLAIMED` (open).
pub async fn sec2_authenticate_async<L: Sec2FrameLink>(
    key: &[u8; CRYPTO_KEY_LEN],
    frag_max: usize,
    link: &mut L,
) -> Result<Option<Sec2ClientSession>, String> {
    let frag_cap = frag_max.clamp(20, SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN);

    // 1. Query CMD_SEC_STATUS (0x0054).
    link.send_frame(&[0x00, wire::CMD_SEC_STATUS as u8]).await?;
    let status = link.recv_frame().await?;
    if status.len() < wire::OD_SEC2_STATUS_LEN as usize
        || status[0] != wire::RESP_ACK as u8
        || status[1] != wire::CMD_SEC_STATUS as u8
    {
        return Err(format!(
            "unexpected CMD_SEC_STATUS reply ({} B): {:02x?}",
            status.len(),
            &status[..status.len().min(8)]
        ));
    }
    let state = u32::from(status[3]);
    if state == wire::OD_SEC2_STATE_UNCLAIMED {
        return Ok(None);
    }
    if state == wire::OD_SEC2_STATE_LOCKED {
        return Err("device is locked out; factory reset required".into());
    }
    if state != wire::OD_SEC2_STATE_CLAIMED {
        return Err(format!("device is not claimed (sec_status state={state})"));
    }
    let uid: [u8; UID_LEN] = status[7..15].try_into().expect("8-byte uid");

    // 2. Generate ephemeral P-256 keypair + 16-byte client nonce.
    let mut rng = OsRandomSource;
    let kp = EphemeralKeyPair::generate(&mut rng)
        .map_err(|e| format!("ECDH keypair generation failed: {e:?}"))?;
    let mut nc = [0u8; 16];
    rng.fill_random(&mut nc)?;
    let mut cli = Sec2AuthClient::new(uid, key, kp.public_xy(), nc);

    // 3. Send HELLO fragments and reassemble HELLO reply.
    let mut body_buf = [0u8; SEC2_MAX_BODY_LEN];
    let hello_len = cli
        .encode_hello_body(frag_cap as u8, &mut body_buf)
        .map_err(|e| format!("encode SEC2 HELLO failed: {e:?}"))?;
    let mut hello_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_buf[..hello_len],
        frag_cap,
        |f| {
            hello_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .map_err(|e| format!("fragment SEC2 HELLO failed: {e:?}"))?;
    for f in &hello_frags {
        link.send_frame(f).await?;
    }
    let hello_reply = recv_sec2_message(link, wire::CMD_SEC_AUTH as u8).await?;

    // 4. Derive session keys, send FINISH fragments, and verify device proof.
    let finish_len = cli
        .handle_hello_reply(&hello_reply, |peer| kp.agree(peer), &mut body_buf)
        .map_err(|e| format!("SEC2 HELLO verification failed: {e:?}"))?;
    let mut finish_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body_buf[..finish_len],
        frag_cap,
        |f| {
            finish_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .map_err(|e| format!("fragment SEC2 FINISH failed: {e:?}"))?;
    for f in &finish_frags {
        link.send_frame(f).await?;
    }
    let finish_reply = recv_sec2_message(link, wire::CMD_SEC_AUTH as u8).await?;
    let auth = cli
        .handle_finish_reply::<()>(&finish_reply)
        .map_err(|e| format!("SEC2 FINISH mutual-auth failed (wrong key?): {e:?}"))?;

    Ok(Some(Sec2ClientSession::new(
        auth.session_keys.k_h2d,
        auth.session_keys.k_d2h,
    )))
}

async fn recv_sec2_message<L: Sec2FrameLink>(
    link: &mut L,
    expected_cmd_lo: u8,
) -> Result<Vec<u8>, String> {
    let mut reasm = Sec2Reassembler::new();
    loop {
        let frame = link.recv_frame().await?;
        if frame.len() >= 2 && frame[0] == wire::RESP_NACK as u8 && frame[1] == expected_cmd_lo {
            let code = frame.get(2).copied().unwrap_or(0);
            return Err(format!(
                "device rejected SEC2 command 0x{expected_cmd_lo:02x} with error 0x{code:02x}"
            ));
        }
        match reasm.push(&frame) {
            Ok(Some(msg)) => return Ok(msg.body.to_vec()),
            Ok(None) => continue,
            Err(e) => return Err(format!("malformed SEC2 reply fragment: {e:?}")),
        }
    }
}

/// Transparent [`AsyncTransport`] decorator that performs SEC2 authentication on
/// `Connected` and seals/opens application frames when an encryption key is configured.
pub struct Sec2AsyncTransport<T> {
    inner: T,
    key: Option<[u8; CRYPTO_KEY_LEN]>,
    frag_max: usize,
    session: Option<Sec2ClientSession>,
    pending_events: VecDeque<CoordinatorEvent>,
    next_internal_write_id: u64,
}

impl<T> Sec2AsyncTransport<T> {
    pub fn new(inner: T, key: Option<[u8; CRYPTO_KEY_LEN]>, frag_max: usize) -> Self {
        Self {
            inner,
            key,
            frag_max,
            session: None,
            pending_events: VecDeque::new(),
            next_internal_write_id: u64::MAX,
        }
    }

    pub fn into_inner(self) -> T {
        self.inner
    }

    fn alloc_internal_write_id(&mut self) -> WriteId {
        let id = WriteId(self.next_internal_write_id);
        self.next_internal_write_id = self.next_internal_write_id.saturating_sub(1);
        id
    }
}

impl<T: AsyncTransport> AsyncTransport for Sec2AsyncTransport<T> {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        if self.session.is_none() {
            self.inner.dispatch(effects, now_ms).await;
            return;
        }
        let mut sealed_effects = Vec::with_capacity(effects.len());
        for effect in effects {
            match effect {
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                } => {
                    let Some(sess) = self.session.as_mut() else {
                        return;
                    };
                    match sess.seal_h2d(&frame) {
                        Ok(sealed) => sealed_effects.push(CoordinatorEffect::Transmit {
                            device_id,
                            handle,
                            generation,
                            write_id,
                            frame: sealed,
                        }),
                        Err(reason) => {
                            // Fail closed (A16): never transmit unsealed plaintext or any
                            // remaining unsent batch frames; retire session and disconnect.
                            self.session = None;
                            self.pending_events
                                .push_back(CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason,
                                });
                            self.pending_events
                                .push_back(CoordinatorEvent::Disconnected {
                                    device_id,
                                    handle,
                                    generation,
                                });
                            self.inner
                                .dispatch(
                                    vec![CoordinatorEffect::Disconnect {
                                        device_id,
                                        handle,
                                        generation,
                                    }],
                                    now_ms,
                                )
                                .await;
                            return;
                        }
                    }
                }
                other => sealed_effects.push(other),
            }
        }
        self.inner.dispatch(sealed_effects, now_ms).await;
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Some(ev);
        }
        let ev = self.inner.next_event().await?;
        match ev {
            CoordinatorEvent::Connected {
                device_id,
                route_id,
                handle,
                generation,
            } => {
                self.session = None;
                let Some(key) = self.key else {
                    return Some(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle,
                        generation,
                    });
                };

                struct HandshakeLink<'a, T> {
                    inner: &'a mut T,
                    device_id: crate::coordinator::types::DeviceId,
                    handle: crate::coordinator::types::ConnectionHandle,
                    generation: crate::coordinator::types::ConnectionGeneration,
                    next_wid: WriteId,
                    internal_wids: Vec<WriteId>,
                    deferred: VecDeque<CoordinatorEvent>,
                }

                impl<T: AsyncTransport> Sec2FrameLink for HandshakeLink<'_, T> {
                    async fn send_frame(&mut self, frag: &[u8]) -> Result<(), String> {
                        let wid = self.next_wid;
                        self.next_wid = WriteId(self.next_wid.0.saturating_sub(1));
                        self.internal_wids.push(wid);
                        self.inner
                            .dispatch(
                                vec![CoordinatorEffect::Transmit {
                                    device_id: self.device_id,
                                    handle: self.handle,
                                    generation: self.generation,
                                    write_id: wid,
                                    frame: frag.to_vec(),
                                }],
                                0,
                            )
                            .await;
                        Ok(())
                    }

                    async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
                        loop {
                            match self.inner.next_event().await {
                                Some(CoordinatorEvent::Notification { frame, .. }) => {
                                    return Ok(frame);
                                }
                                Some(CoordinatorEvent::WriteCompleted { write_id, .. })
                                    if self.internal_wids.contains(&write_id) =>
                                {
                                    continue;
                                }
                                Some(CoordinatorEvent::WriteFailed {
                                    write_id, reason, ..
                                }) if self.internal_wids.contains(&write_id) => {
                                    return Err(format!("SEC2 write failed: {reason}"));
                                }
                                Some(CoordinatorEvent::Disconnected { .. }) => {
                                    return Err("disconnected during SEC2 handshake".into());
                                }
                                Some(other) => self.deferred.push_back(other),
                                None => {
                                    return Err("transport closed during SEC2 handshake".into());
                                }
                            }
                        }
                    }
                }

                let next_wid = self.alloc_internal_write_id();
                let frag_max = self.frag_max;
                let mut hlink = HandshakeLink {
                    inner: &mut self.inner,
                    device_id,
                    handle,
                    generation,
                    next_wid,
                    internal_wids: Vec::new(),
                    deferred: VecDeque::new(),
                };
                let auth_res = sec2_authenticate_async(&key, frag_max, &mut hlink).await;
                let next_wid_after = hlink.next_wid.0;
                let deferred = hlink.deferred;
                self.next_internal_write_id = next_wid_after;
                match auth_res {
                    Ok(maybe_sess) => {
                        self.session = maybe_sess;
                        self.pending_events.extend(deferred);
                        Some(CoordinatorEvent::Connected {
                            device_id,
                            route_id,
                            handle,
                            generation,
                        })
                    }
                    Err(reason) => {
                        self.inner
                            .dispatch(
                                vec![CoordinatorEffect::Disconnect {
                                    device_id,
                                    handle,
                                    generation,
                                }],
                                0,
                            )
                            .await;
                        Some(CoordinatorEvent::ConnectFailed {
                            device_id,
                            route_id,
                            generation,
                            kind: ConnectFailureKind::AuthFailed,
                            reason,
                        })
                    }
                }
            }
            CoordinatorEvent::Notification {
                device_id,
                handle,
                generation,
                frame,
            } => {
                if let Some(sess) = self.session.as_mut() {
                    match sess.open_d2h(&frame) {
                        Ok(plain) => Some(CoordinatorEvent::Notification {
                            device_id,
                            handle,
                            generation,
                            frame: plain,
                        }),
                        Err(_) => {
                            self.session = None;
                            self.inner
                                .dispatch(
                                    vec![CoordinatorEffect::Disconnect {
                                        device_id,
                                        handle,
                                        generation,
                                    }],
                                    0,
                                )
                                .await;
                            Some(CoordinatorEvent::Disconnected {
                                device_id,
                                handle,
                                generation,
                            })
                        }
                    }
                } else {
                    Some(CoordinatorEvent::Notification {
                        device_id,
                        handle,
                        generation,
                        frame,
                    })
                }
            }
            CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            } => {
                self.session = None;
                Some(CoordinatorEvent::Disconnected {
                    device_id,
                    handle,
                    generation,
                })
            }
            other => Some(other),
        }
    }
}

#[cfg(test)]
mod regression;
