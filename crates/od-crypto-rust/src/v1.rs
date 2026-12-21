//! Legacy OpenDisplay v1 (`0x0050` two-step auth) KDF helpers.
//!
//! Matches `Firmware/src/encryption.cpp` and `py-opendisplay/src/opendisplay/crypto.py`:
//! AES-128-CMAC + single-block AES-128-ECB finalization (used strictly for v1 session-key
//! derivation, never for payload encryption).

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use od_proto::crypto::CRYPTO_KEY_LEN;
use zeroize::Zeroize;

use crate::sec2::aes128_cmac;

/// Default firmware placeholder device ID used by v1 `0x0050` auth.
pub const V1_DEFAULT_DEVICE_ID: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

const V1_SESSION_LABEL: &[u8] = b"OpenDisplay session";

/// Encrypts a single 16-byte block with AES-128-ECB (v1 KDF finalization step only).
pub fn aes128_ecb_block(key: &[u8; CRYPTO_KEY_LEN], block: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(key.into());
    let mut out = *block;
    cipher.encrypt_block((&mut out).into());
    out
}

/// Derives the per-session AES-128 key for v1 `0x0050` auth:
/// 1. `intermediate = CMAC(master_key, "OpenDisplay session" || 0x00 || device_id || client_nonce || server_nonce || 0x00 0x80)`
/// 2. `session_key = AES-ECB(master_key, 1u64.to_be_bytes() || intermediate[0..8])`
pub fn derive_session_key(
    master_key: &[u8; CRYPTO_KEY_LEN],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    device_id: &[u8; 4],
) -> [u8; CRYPTO_KEY_LEN] {
    let mut cmac_in = [0u8; V1_SESSION_LABEL.len() + 1 + 4 + 16 + 16 + 2];
    let mut n = 0usize;
    cmac_in[n..n + V1_SESSION_LABEL.len()].copy_from_slice(V1_SESSION_LABEL);
    n += V1_SESSION_LABEL.len();
    cmac_in[n] = 0x00;
    n += 1;
    cmac_in[n..n + 4].copy_from_slice(device_id);
    n += 4;
    cmac_in[n..n + 16].copy_from_slice(client_nonce);
    n += 16;
    cmac_in[n..n + 16].copy_from_slice(server_nonce);
    n += 16;
    cmac_in[n] = 0x00;
    cmac_in[n + 1] = 0x80;

    let mut intermediate = aes128_cmac(master_key, &cmac_in);
    cmac_in.zeroize();

    let mut final_in = [0u8; 16];
    final_in[0..8].copy_from_slice(&1u64.to_be_bytes());
    final_in[8..16].copy_from_slice(&intermediate[..8]);
    intermediate.zeroize();

    let out = aes128_ecb_block(master_key, &final_in);
    final_in.zeroize();
    out
}

/// Derives the 8-byte v1 session ID: `CMAC(session_key, client_nonce || server_nonce)[0..8]`.
pub fn derive_session_id(
    session_key: &[u8; CRYPTO_KEY_LEN],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 8] {
    let mut buf = [0u8; 32];
    buf[0..16].copy_from_slice(client_nonce);
    buf[16..32].copy_from_slice(server_nonce);
    let mac = aes128_cmac(session_key, &buf);
    let mut sid = [0u8; 8];
    sid.copy_from_slice(&mac[..8]);
    sid
}

/// Computes the client challenge response for v1 `0x0050` step 2:
/// `CMAC(master_key, server_nonce || client_nonce || device_id)`.
pub fn challenge_response(
    master_key: &[u8; CRYPTO_KEY_LEN],
    server_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    device_id: &[u8; 4],
) -> [u8; 16] {
    let mut buf = [0u8; 36];
    buf[0..16].copy_from_slice(server_nonce);
    buf[16..32].copy_from_slice(client_nonce);
    buf[32..36].copy_from_slice(device_id);
    aes128_cmac(master_key, &buf)
}

/// Computes the device mutual-auth proof for v1 `0x0050` step 2:
/// `CMAC(session_key, server_nonce || client_nonce || device_id)`.
pub fn server_proof(
    session_key: &[u8; CRYPTO_KEY_LEN],
    server_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    device_id: &[u8; 4],
) -> [u8; 16] {
    challenge_response(session_key, server_nonce, client_nonce, device_id)
}
