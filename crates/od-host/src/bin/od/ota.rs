//! `od ota`: Unified Compressed OTA uploader (`0x00A0`–`0x00A3`) over BLE GATT
//! (`0x2446`) or framed LAN/Thread/Wi-Fi TCP (`u16` LE length-prefixed).

use std::io::Write;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use od_crypto_rust::sha256::Sha256;
use od_host::lan::{encode_lan_frame, LanTargetResolveError, LAN_HEADER_LEN, LAN_MAX_PAYLOAD};
use od_host::sec2_client::{
    parse_encryption_key_hex, sec2_authenticate_async, Sec2ClientSession, Sec2FrameLink,
    SEC2_H2D_OVERHEAD,
};
use od_host::zlib::ZlibRsEncoder;
use od_ota::family::{
    classify_device_family_from_version, classify_ota_image, validate_ota_compatibility,
    validate_rodie_target_architecture, FirmwareFamily, OtaChannel, OtaCompatibilityError,
    OtaCompatibilityPermit, OtaImageFormat,
};
use od_ota::wire::{
    decode_reply, encode_abort, encode_data, encode_finish, encode_start, is_ota_reply_frame,
    OtaReply, OtaStartRequest, OtaTarget, OTA_FLAG_ZLIB,
};
use od_proto::compress::{EncodeStatus, ZlibEncoder};
use od_proto::generated::wire_constants::CMD_FIRMWARE_VERSION;
use od_proto::identity::FirmwareVersion;

use super::{
    interrupt, lan_target, resolve_encryption_key, EXIT_CANCELLED, EXIT_OK, EXIT_RUNTIME,
    EXIT_UNSUPPORTED, EXIT_USAGE,
};

#[cfg(feature = "ble-btleplug")]
const DEFAULT_OTA_TIMEOUT_MS: u64 = 60_000;
#[cfg(feature = "ble-btleplug")]
const BLE_ACK_TIMEOUT_MS: u64 = 3_000;
const TCP_ACK_TIMEOUT_MS: u64 = 10_000;
const OTA_MAX_RETRIES: u32 = 8;

pub(super) fn usage() -> &'static str {
    "  od ota --device <MAC|INSTANCE|HOST[:PORT]> --target nrf52840|esp32c3 <IMAGE.bin> [--transport ble|tcp|auto] [--no-compress] [--adapter <ID>] [--timeout-ms <N>] [--encryption-key <HEX32>]"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OtaTransportKind {
    Ble,
    Tcp,
    Auto,
}

struct OtaArgs {
    device: String,
    transport: OtaTransportKind,
    target: OtaTarget,
    image_path: String,
    compress: bool,
    #[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
    adapter: Option<String>,
    timeout_ms: u64,
    encryption_key: Option<[u8; 16]>,
}

fn parse_target(val: &str) -> Result<OtaTarget, String> {
    match val {
        "nrf52840" | "nrf52" => Ok(OtaTarget::Nrf52840),
        "esp32c3" | "x4" => Ok(OtaTarget::Esp32C3),
        "esp32s3" => Ok(OtaTarget::Esp32S3),
        "esp32c6" => Ok(OtaTarget::Esp32C6),
        "nrf54l15" => Ok(OtaTarget::Nrf54L15),
        other => Err(format!(
            "unknown --target '{other}' (expected nrf52840, esp32c3, esp32s3, esp32c6, nrf54l15)"
        )),
    }
}

fn parse_transport(val: &str) -> Result<OtaTransportKind, String> {
    match val {
        "ble" => Ok(OtaTransportKind::Ble),
        "tcp" => Ok(OtaTransportKind::Tcp),
        "auto" => Ok(OtaTransportKind::Auto),
        other => Err(format!(
            "unknown --transport '{other}' (expected ble, tcp, or auto)"
        )),
    }
}

fn parse_args(args: &[String]) -> Result<OtaArgs, String> {
    let mut device = String::new();
    let mut transport = OtaTransportKind::Ble;
    let mut target: Option<OtaTarget> = None;
    let mut image_path = String::new();
    let mut compress = true;
    let mut adapter: Option<String> = None;
    let mut timeout_ms = 60_000u64;
    let mut encryption_key: Option<[u8; 16]> = None;
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut next_val = || -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "--device" => device = next_val()?,
            "--transport" => transport = parse_transport(&next_val()?)?,
            "--target" => target = Some(parse_target(&next_val()?)?),
            "--adapter" => adapter = Some(next_val()?),
            "--timeout-ms" => {
                let v = next_val()?;
                timeout_ms = v
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| *ms > 0)
                    .ok_or_else(|| format!("invalid --timeout-ms '{v}'"))?;
            }
            "--encryption-key" => encryption_key = Some(parse_encryption_key_hex(&next_val()?)?),
            "--no-compress" => compress = false,
            other if other.starts_with("--") => return Err(format!("unknown option '{other}'")),
            other => {
                if !image_path.is_empty() {
                    return Err(format!("unexpected extra argument '{other}'"));
                }
                image_path = other.to_string();
            }
        }
        i += 1;
    }
    if device.is_empty() {
        return Err("--device <MAC|HOST[:PORT]> is required".into());
    }
    let target = target.ok_or("--target nrf52840|esp32c3 is required")?;
    if image_path.is_empty() {
        return Err("<IMAGE.bin> path is required".into());
    }
    if encryption_key.is_none() {
        encryption_key = resolve_encryption_key(None)?;
    }
    if encryption_key.is_none() {
        if let Some(vault) = super::open_cli_vault() {
            encryption_key =
                od_host::auth::VaultAuthenticator::lookup_sec2_key_for_target(&vault, &device)
                    .map(|k| *k.expose_bytes());
        }
    }
    Ok(OtaArgs {
        device,
        transport,
        target,
        image_path,
        compress,
        adapter,
        timeout_ms,
        encryption_key,
    })
}

fn compress_512b_zlib(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = ZlibRsEncoder::new();
    let mut out = Vec::with_capacity(raw.len().max(64));
    let mut consumed = 0usize;
    let mut scratch = [0u8; 4096];
    loop {
        let p = enc
            .encode(&raw[consumed..], &mut scratch, true)
            .map_err(|e| format!("zlib encode: {e:?}"))?;
        consumed += p.consumed;
        out.extend_from_slice(&scratch[..p.written]);
        if p.status == EncodeStatus::Finished {
            break;
        }
        if p.consumed == 0 && p.written == 0 {
            return Err("zlib encoder stalled without progress".into());
        }
    }
    Ok(out)
}

/// Typed read error so timeout retries never swallow framing/EOF/I/O failures (R3).
#[derive(Debug)]
enum OtaReadError {
    Timeout,
    Interrupted,
    Terminal(String),
}

impl From<OtaReadError> for (u8, String) {
    fn from(e: OtaReadError) -> Self {
        match e {
            OtaReadError::Timeout => (EXIT_RUNTIME, "OTA reply timed out".into()),
            OtaReadError::Interrupted => (EXIT_CANCELLED, "OTA cancelled by SIGINT".into()),
            OtaReadError::Terminal(msg) => (EXIT_RUNTIME, msg),
        }
    }
}

/// Transport-neutral frame link for Unified Compressed OTA (`BLE` or `TCP`).
#[allow(async_fn_in_trait)]
trait OtaLink {
    fn ack_timeout_ms(&self) -> u64;
    fn frame_overhead(&self) -> usize {
        0
    }
    async fn write_frame(&mut self, frame: &[u8], reliable: bool) -> Result<(), String>;
    async fn read_raw_frame(&mut self, timeout_ms: u64) -> Result<Vec<u8>, OtaReadError>;
    async fn read_reply(&mut self, timeout_ms: u64) -> Result<OtaReply, OtaReadError>;
    async fn close(&mut self);
}

/// Checked OTA chunk payload length derived from `ready.max_frame` and the
/// link's negotiated `frame_overhead()` (`OD-165`).
///
/// Note on units: `ready.max_frame` is the device's advertised max OTA chunk
/// payload (capped at 240 B per `od-ota`); `od_ota::wire::encode_data` adds a
/// 3-byte header (`CMD_OTA_DATA` u16 BE + `seq` u8). Subtracting
/// `frame_overhead()` avoids inflating small SEC2 frames back up to 20 B.
pub(crate) fn ota_chunk_len(max_frame: u16, frame_overhead: usize) -> Result<usize, String> {
    od_proto::budget::effective_plaintext_budget(usize::from(max_frame), frame_overhead, 1)
        .map(|cap| cap.0.min(240))
        .map_err(|err| {
            format!("OTA frame budget too small (max_frame={max_frame}, overhead={frame_overhead}): {err:?}")
        })
}

/// Optional SEC2 wrapper over any [`OtaLink`] (authenticates once on connect,
/// then seals outgoing OTA commands and opens sealed D->H OTA replies).
struct Sec2OtaLink<L> {
    inner: L,
    session: Option<Sec2ClientSession>,
}

impl<L: OtaLink> Sec2OtaLink<L> {
    async fn connect(mut inner: L, key: Option<[u8; 16]>, frag_max: usize) -> Result<Self, String> {
        struct OtaFrameLink<'a, L>(&'a mut L);
        impl<L: OtaLink> Sec2FrameLink for OtaFrameLink<'_, L> {
            async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
                self.0.write_frame(frame, true).await
            }
            async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
                self.0
                    .read_raw_frame(10_000)
                    .await
                    .map_err(|e| <(u8, String)>::from(e).1)
            }
        }
        let session = if let Some(k) = key {
            let mut adapter = OtaFrameLink(&mut inner);
            sec2_authenticate_async(&k, frag_max, &mut adapter).await?
        } else {
            None
        };
        Ok(Self { inner, session })
    }
}

impl<L: OtaLink> OtaLink for Sec2OtaLink<L> {
    fn ack_timeout_ms(&self) -> u64 {
        self.inner.ack_timeout_ms()
    }

    fn frame_overhead(&self) -> usize {
        if self.session.is_some() {
            SEC2_H2D_OVERHEAD
        } else {
            0
        }
    }

    async fn write_frame(&mut self, frame: &[u8], reliable: bool) -> Result<(), String> {
        if let Some(sess) = self.session.as_mut() {
            let sealed = sess.seal_h2d(frame)?;
            self.inner.write_frame(&sealed, reliable).await
        } else {
            self.inner.write_frame(frame, reliable).await
        }
    }

    async fn read_raw_frame(&mut self, timeout_ms: u64) -> Result<Vec<u8>, OtaReadError> {
        let raw = self.inner.read_raw_frame(timeout_ms).await?;
        if let Some(sess) = self.session.as_mut() {
            sess.open_d2h(&raw).map_err(OtaReadError::Terminal)
        } else {
            Ok(raw)
        }
    }

    async fn read_reply(&mut self, timeout_ms: u64) -> Result<OtaReply, OtaReadError> {
        if self.session.is_none() {
            return self.inner.read_reply(timeout_ms).await;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            if rem == 0 {
                return Err(OtaReadError::Timeout);
            }
            let plain = self.read_raw_frame(rem).await?;
            if is_ota_reply_frame(&plain) {
                return decode_reply(&plain).map_err(|e| {
                    OtaReadError::Terminal(format!("invalid OTA reply {plain:02x?}: {e:?}"))
                });
            }
        }
    }

    async fn close(&mut self) {
        self.inner.close().await;
    }
}

async fn abort_and_close<L: OtaLink>(link: &mut L) {
    let mut abort_buf = [0u8; 16];
    if let Ok(n) = encode_abort(&mut abort_buf) {
        let _ = link.write_frame(&abort_buf[..n], true).await;
    }
    link.close().await;
}

const FW_VERSION_PROBE_TIMEOUT_MS: u64 = 5_000;

/// Handler for validated Stock OpenDisplay OTA channels (`Stock -> Stock`).
#[allow(async_fn_in_trait)]
trait StockOtaChannelHandler {
    async fn run_stock_ota(
        &mut self,
        permit: OtaCompatibilityPermit,
        raw_image: &[u8],
    ) -> Result<(), (u8, String)>;
}

struct CliStockOtaHandler;

impl StockOtaChannelHandler for CliStockOtaHandler {
    async fn run_stock_ota(
        &mut self,
        permit: OtaCompatibilityPermit,
        _raw_image: &[u8],
    ) -> Result<(), (u8, String)> {
        Err((
            EXIT_UNSUPPORTED,
            format!(
                "validated Stock OpenDisplay target + {:?} image -> {:?} channel; stock OTA transport upload is not yet wired in `od ota` (refusing to fall back to Rodie 0x00A0 OTA)",
                permit.image_format(),
                permit.channel()
            ),
        ))
    }
}

/// Probes the connected target via `CMD_FIRMWARE_VERSION` (`0x0043`) and classifies
/// its [`FirmwareFamily`]. Fails closed on timeout, transport error, invalid frame,
/// or missing version tag.
async fn probe_target_firmware_family<L: OtaLink>(
    link: &mut L,
) -> Result<FirmwareFamily, (u8, String)> {
    if interrupt::is_interrupted() {
        link.close().await;
        return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
    }
    let fw_cmd = (CMD_FIRMWARE_VERSION as u16).to_be_bytes();
    link.write_frame(&fw_cmd, true).await.map_err(|e| {
        (
            EXIT_RUNTIME,
            format!("failed to probe CMD_FIRMWARE_VERSION (0x0043): {e}"),
        )
    })?;

    let deadline = Instant::now() + Duration::from_millis(FW_VERSION_PROBE_TIMEOUT_MS);
    loop {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if rem == 0 {
            link.close().await;
            return Err((
                EXIT_RUNTIME,
                "target firmware family probe (CMD_FIRMWARE_VERSION 0x0043) timed out; refusing to flash unverified target".into(),
            ));
        }
        let raw = match link.read_raw_frame(rem).await {
            Ok(frame) => frame,
            Err(err) => {
                link.close().await;
                let (code, msg) = <(u8, String)>::from(err);
                return Err((code, format!("target firmware family probe failed: {msg}")));
            }
        };
        if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == CMD_FIRMWARE_VERSION as u8 {
            link.close().await;
            return Err((
                EXIT_RUNTIME,
                format!("device rejected CMD_FIRMWARE_VERSION (0x0043): {raw:02x?}"),
            ));
        }
        if raw.len() >= 2 && raw[0] == 0x00 && raw[1] == CMD_FIRMWARE_VERSION as u8 {
            let fw = FirmwareVersion::decode(&raw).map_err(|e| {
                (
                    EXIT_RUNTIME,
                    format!("invalid CMD_FIRMWARE_VERSION reply {raw:02x?}: {e:?}"),
                )
            })?;
            let family = classify_device_family_from_version(&fw).map_err(|e| {
                (
                    EXIT_RUNTIME,
                    format!(
                        "cannot verify target firmware family from version {}.{}.{} (commit='{}'): {e:?}",
                        fw.major, fw.minor, fw.patch, fw.commit
                    ),
                )
            })?;
            return Ok(family);
        }
    }
}

/// Fail-closed dual-channel OTA dispatcher:
/// 1. Probes target [`FirmwareFamily`] via `CMD_FIRMWARE_VERSION` (`0x0043`).
/// 2. Validates `(target_family, image_format)` via [`validate_ota_compatibility`].
/// 3. Routes exclusively to the matching channel (`RodieUnified` vs Stock channels),
///    never cross-flashing and never falling back across families.
async fn run_dual_channel_ota_session<L: OtaLink, S: StockOtaChannelHandler>(
    link: &mut L,
    image_format: OtaImageFormat,
    req: &OtaStartRequest,
    payload: &[u8],
    stock_handler: &mut S,
) -> Result<(), (u8, String)> {
    let target_family = probe_target_firmware_family(link).await?;
    let permit = match validate_ota_compatibility(target_family, image_format) {
        Ok(permit) => permit,
        Err(OtaCompatibilityError::StockImageForRodieDevice { image_format }) => {
            link.close().await;
            return Err((
                EXIT_USAGE,
                format!(
                    "refusing cross-flash: Stock OpenDisplay image ({image_format:?}) cannot be flashed onto a Rodie device"
                ),
            ));
        }
        Err(OtaCompatibilityError::RodieImageForStockDevice { image_format }) => {
            link.close().await;
            return Err((
                EXIT_USAGE,
                format!(
                    "refusing cross-flash: Rodie image ({image_format:?}) cannot be flashed onto a Stock OpenDisplay device"
                ),
            ));
        }
    };

    match permit.channel() {
        OtaChannel::RodieUnified => run_rodie_ota_session(link, &permit, req, payload).await,
        OtaChannel::StockMcubootSmp
        | OtaChannel::StockSilabsAppLoader
        | OtaChannel::StockNordicLegacyDfu
        | OtaChannel::StockEsp32Ota => {
            link.close().await;
            stock_handler.run_stock_ota(permit, payload).await
        }
    }
}

/// Single-source-of-truth Rodie Unified Compressed OTA uploader state machine
/// shared across BLE and TCP. Requires a validated [`OtaCompatibilityPermit`].
async fn run_rodie_ota_session<L: OtaLink>(
    link: &mut L,
    permit: &OtaCompatibilityPermit,
    req: &OtaStartRequest,
    payload: &[u8],
) -> Result<(), (u8, String)> {
    if permit.target_family() != FirmwareFamily::Rodie {
        link.close().await;
        return Err((
            EXIT_USAGE,
            "internal invariant violation: Rodie OTA session requires a Rodie compatibility permit"
                .into(),
        ));
    }
    if let Err(err) = validate_rodie_target_architecture(req.target, permit.image_format()) {
        link.close().await;
        return Err((
            EXIT_USAGE,
            format!("refusing cross-architecture Rodie flash: {err:?}"),
        ));
    }
    if interrupt::is_interrupted() {
        link.close().await;
        return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
    }
    // 1. Send CMD_OTA_START
    let mut frame = [0u8; 256];
    let n = encode_start(req, &mut frame)
        .map_err(|e| (EXIT_RUNTIME, format!("encode start: {e:?}")))?;
    link.write_frame(&frame[..n], true)
        .await
        .map_err(|e| (EXIT_RUNTIME, e))?;

    let ready = match link.read_reply(10_000).await {
        Ok(OtaReply::Ready(r)) => r,
        Ok(OtaReply::Error { op_lo, code }) => {
            link.close().await;
            return Err((
                EXIT_RUNTIME,
                format!("device rejected OTA_START (op={op_lo:#04x}): {code:?}"),
            ));
        }
        Ok(other) => {
            link.close().await;
            return Err((
                EXIT_RUNTIME,
                format!("unexpected OTA_START reply: {other:?}"),
            ));
        }
        Err(OtaReadError::Interrupted) => {
            abort_and_close(link).await;
            return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
        }
        Err(err) => {
            link.close().await;
            return Err(err.into());
        }
    };

    let chunk_len =
        ota_chunk_len(ready.max_frame, link.frame_overhead()).map_err(|e| (EXIT_RUNTIME, e))?;
    let ack_every = usize::from(ready.max_ack_every).max(1);
    let ack_timeout_ms = link.ack_timeout_ms();
    let chunks: Vec<&[u8]> = payload.chunks(chunk_len).collect();
    eprintln!(
        "OTA ready: slot={} B, window={}, ack_every={}, max_frame={} B ({} frames)",
        ready.slot_size,
        ready.max_window,
        ack_every,
        chunk_len,
        chunks.len()
    );

    // 2. Stream CMD_OTA_DATA with SACK recovery
    let t0 = Instant::now();
    let mut base = 0usize;
    let mut retries = 0u32;
    while base < chunks.len() {
        if interrupt::is_interrupted() {
            abort_and_close(link).await;
            return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
        }
        let batch_end = (base + ack_every).min(chunks.len());
        for (idx, data) in chunks[base..batch_end].iter().enumerate() {
            if interrupt::is_interrupted() {
                abort_and_close(link).await;
                return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
            }
            let seq = ((base + idx) & 0xFF) as u8;
            let n = encode_data(seq, data, &mut frame)
                .map_err(|e| (EXIT_RUNTIME, format!("encode data: {e:?}")))?;
            link.write_frame(&frame[..n], false)
                .await
                .map_err(|e| (EXIT_RUNTIME, e))?;
        }

        // On the final partial batch (< ack_every frames), proceed directly to
        // CMD_OTA_FINISH; otherwise wait for the SACK.
        if batch_end - base < ack_every && batch_end == chunks.len() {
            break;
        }

        match link.read_reply(ack_timeout_ms).await {
            Ok(OtaReply::DataAck(ack)) => {
                let expected_last = ((batch_end - 1) & 0xFF) as u8;
                if ack.highest_seq == expected_last {
                    base = batch_end;
                    retries = 0;
                    let sent_bytes = (base * chunk_len).min(payload.len());
                    let elapsed = t0.elapsed().as_secs_f64().max(0.001);
                    eprint!(
                        "\rOTA {}/{} B ({:.1}%) — {:.1} KB/s   ",
                        sent_bytes,
                        payload.len(),
                        (sent_bytes as f64 * 100.0) / (payload.len() as f64),
                        (sent_bytes as f64 / 1024.0) / elapsed
                    );
                } else {
                    // Advance `base` only when `next_seq` lands inside `(base..=batch_end]`
                    // (`C5`). A delayed/duplicate SACK from an earlier window wraps `u8`
                    // subtraction near 255 and must NOT jump `base` forward past unacked chunks.
                    let next_seq = ack.highest_seq.wrapping_add(1);
                    let delta = usize::from(next_seq.wrapping_sub((base & 0xFF) as u8));
                    if delta <= batch_end - base {
                        base += delta;
                    }
                    retries += 1;
                    if retries > OTA_MAX_RETRIES {
                        link.close().await;
                        return Err((
                            EXIT_RUNTIME,
                            "OTA_DATA exceeded max SACK retransmit retries".into(),
                        ));
                    }
                }
            }
            Ok(OtaReply::Error { op_lo, code }) => {
                link.close().await;
                return Err((
                    EXIT_RUNTIME,
                    format!("device error during OTA_DATA (op={op_lo:#04x}): {code:?}"),
                ));
            }
            Ok(other) => {
                link.close().await;
                return Err((
                    EXIT_RUNTIME,
                    format!("unexpected OTA_DATA reply: {other:?}"),
                ));
            }
            Err(OtaReadError::Timeout) => {
                retries += 1;
                if retries > OTA_MAX_RETRIES {
                    link.close().await;
                    return Err((EXIT_RUNTIME, "OTA_DATA timed out after max retries".into()));
                }
            }
            Err(OtaReadError::Interrupted) => {
                abort_and_close(link).await;
                return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
            }
            Err(OtaReadError::Terminal(msg)) => {
                link.close().await;
                return Err((EXIT_RUNTIME, msg));
            }
        }
    }
    eprintln!();

    if interrupt::is_interrupted() {
        abort_and_close(link).await;
        return Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()));
    }

    // 3. Send CMD_OTA_FINISH
    let n =
        encode_finish(&mut frame).map_err(|e| (EXIT_RUNTIME, format!("encode finish: {e:?}")))?;
    link.write_frame(&frame[..n], true)
        .await
        .map_err(|e| (EXIT_RUNTIME, e))?;

    match link.read_reply(15_000).await {
        Ok(OtaReply::FinishOk) => {
            let elapsed = t0.elapsed().as_secs_f64().max(0.001);
            eprintln!(
                "OTA complete in {:.2}s ({:.1} KB/s wire, {:.1} KB/s raw); device rebooting!",
                elapsed,
                (payload.len() as f64 / 1024.0) / elapsed,
                (req.total_len as f64 / 1024.0) / elapsed,
            );
            link.close().await;
            Ok(())
        }
        Ok(OtaReply::Error { op_lo, code }) => {
            link.close().await;
            Err((
                EXIT_RUNTIME,
                format!("device rejected OTA_FINISH (op={op_lo:#04x}): {code:?}"),
            ))
        }
        Ok(other) => {
            link.close().await;
            Err((
                EXIT_RUNTIME,
                format!("unexpected OTA_FINISH reply: {other:?}"),
            ))
        }
        Err(OtaReadError::Interrupted) => {
            link.close().await;
            Err((EXIT_CANCELLED, "OTA cancelled by SIGINT".into()))
        }
        Err(err) => {
            link.close().await;
            Err(err.into())
        }
    }
}

pub(super) fn run(args: &[String]) -> u8 {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}\nusage:\n{}", usage());
            return EXIT_USAGE;
        }
    };
    let raw = match std::fs::read(&parsed.image_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: read {}: {e}", parsed.image_path);
            return EXIT_RUNTIME;
        }
    };
    let image_format = match classify_ota_image(&raw) {
        Ok(fmt) => fmt,
        Err(err) => {
            eprintln!(
                "error: rejecting OTA image '{}': {err:?} (expected valid Rodie or Stock OpenDisplay firmware image)",
                parsed.image_path
            );
            return EXIT_USAGE;
        }
    };
    if image_format.family() == FirmwareFamily::Rodie {
        if let Err(err) = validate_rodie_target_architecture(parsed.target, image_format) {
            eprintln!(
                "error: refusing cross-architecture Rodie flash for '{}': {err:?}",
                parsed.image_path
            );
            return EXIT_USAGE;
        }
    }
    let Ok(total_len) = u32::try_from(raw.len()) else {
        eprintln!("error: image exceeds 4 GiB");
        return EXIT_USAGE;
    };
    let mut hasher = Sha256::new();
    hasher.update(&raw);
    let digest = hasher.finalize();

    let (payload, flags) = if parsed.compress && image_format.family() == FirmwareFamily::Rodie {
        match compress_512b_zlib(&raw) {
            Ok(z) if z.len() < raw.len() => {
                eprintln!(
                    "compressed {} B -> {} B ({:.1}%) with 512B-window zlib",
                    raw.len(),
                    z.len(),
                    (z.len() as f64 * 100.0) / (raw.len() as f64)
                );
                (z, OTA_FLAG_ZLIB)
            }
            Ok(_) => {
                eprintln!("zlib did not shrink {} B image; sending raw", raw.len());
                (raw, 0)
            }
            Err(e) => {
                eprintln!("error: {e}");
                return EXIT_RUNTIME;
            }
        }
    } else {
        (raw, 0)
    };

    let req = OtaStartRequest {
        total_len,
        sha256: digest,
        flags,
        target: parsed.target,
    };
    let res = match parsed.transport {
        OtaTransportKind::Ble => run_ble_ota(&parsed, image_format, &req, &payload),
        OtaTransportKind::Tcp => run_tcp_ota(&parsed, None, image_format, &req, &payload),
        OtaTransportKind::Auto => {
            match lan_target::resolve_cli_lan_target(&parsed.device, Some(parsed.timeout_ms)) {
                Ok(lan) => run_tcp_ota(&parsed, Some(lan), image_format, &req, &payload),
                Err(err)
                    if matches!(
                        err.kind,
                        LanTargetResolveError::Ambiguous(_)
                            | LanTargetResolveError::UnsupportedTransport(_)
                            | LanTargetResolveError::InvalidQuery(_)
                    ) =>
                {
                    Err((err.exit_code, err.message))
                }
                Err(err) => {
                    if cfg!(feature = "ble-btleplug") {
                        run_ble_ota(&parsed, image_format, &req, &payload)
                    } else {
                        Err((err.exit_code, err.message))
                    }
                }
            }
        }
    };
    match res {
        Ok(()) => EXIT_OK,
        Err((code, e)) => {
            eprintln!("error: {e}");
            code
        }
    }
}

struct TcpOtaLink {
    stream: TcpStream,
    /// Preserved partial LAN header across timeouts so frame alignment is never lost (R3).
    hdr_buf: [u8; LAN_HEADER_LEN],
    hdr_pos: usize,
    body_buf: Vec<u8>,
    body_len: Option<usize>,
    body_pos: usize,
}

impl TcpOtaLink {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            hdr_buf: [0u8; LAN_HEADER_LEN],
            hdr_pos: 0,
            body_buf: Vec::new(),
            body_len: None,
            body_pos: 0,
        }
    }

    fn read_some_until(
        stream: &mut TcpStream,
        buf: &mut [u8],
        deadline: Instant,
        ctx: &str,
    ) -> Result<usize, OtaReadError> {
        loop {
            if interrupt::is_interrupted() {
                return Err(OtaReadError::Interrupted);
            }
            let rem = deadline
                .checked_duration_since(Instant::now())
                .ok_or(OtaReadError::Timeout)?;
            let slice = rem
                .min(Duration::from_millis(100))
                .max(Duration::from_millis(1));
            stream
                .set_read_timeout(Some(slice))
                .map_err(|e| OtaReadError::Terminal(format!("TCP set_read_timeout: {e}")))?;
            match std::io::Read::read(stream, buf) {
                Ok(0) => {
                    return Err(OtaReadError::Terminal(format!(
                        "TCP EOF while reading {ctx}"
                    )))
                }
                Ok(n) => return Ok(n),
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::Interrupted =>
                {
                    if interrupt::is_interrupted() {
                        return Err(OtaReadError::Interrupted);
                    }
                    if Instant::now() >= deadline {
                        return Err(OtaReadError::Timeout);
                    }
                }
                Err(e) => return Err(OtaReadError::Terminal(format!("TCP read {ctx}: {e}"))),
            }
        }
    }
}

impl OtaLink for TcpOtaLink {
    fn ack_timeout_ms(&self) -> u64 {
        TCP_ACK_TIMEOUT_MS
    }

    async fn write_frame(&mut self, frame: &[u8], _reliable: bool) -> Result<(), String> {
        let encoded = encode_lan_frame(frame).map_err(|e| format!("LAN frame encode: {e}"))?;
        self.stream
            .write_all(&encoded)
            .map_err(|e| format!("TCP write: {e}"))
    }

    async fn read_raw_frame(&mut self, timeout_ms: u64) -> Result<Vec<u8>, OtaReadError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while self.hdr_pos < LAN_HEADER_LEN {
            let n = Self::read_some_until(
                &mut self.stream,
                &mut self.hdr_buf[self.hdr_pos..],
                deadline,
                "header",
            )?;
            self.hdr_pos += n;
        }
        let expected_len = match self.body_len {
            Some(len) => len,
            None => {
                let len = usize::from(u16::from_le_bytes(self.hdr_buf));
                if len == 0 || len > LAN_MAX_PAYLOAD {
                    return Err(OtaReadError::Terminal(format!(
                        "invalid LAN reply length {len}"
                    )));
                }
                self.body_buf.resize(len, 0);
                self.body_pos = 0;
                self.body_len = Some(len);
                len
            }
        };
        while self.body_pos < expected_len {
            let n = Self::read_some_until(
                &mut self.stream,
                &mut self.body_buf[self.body_pos..expected_len],
                deadline,
                "payload",
            )?;
            self.body_pos += n;
        }
        self.hdr_pos = 0;
        self.body_len = None;
        self.body_pos = 0;
        Ok(self.body_buf[..expected_len].to_vec())
    }

    async fn read_reply(&mut self, timeout_ms: u64) -> Result<OtaReply, OtaReadError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            if rem == 0 {
                return Err(OtaReadError::Timeout);
            }
            let raw = self.read_raw_frame(rem).await?;
            if is_ota_reply_frame(&raw) {
                return decode_reply(&raw).map_err(|e| {
                    OtaReadError::Terminal(format!("invalid OTA reply {raw:02x?}: {e:?}"))
                });
            }
        }
    }

    async fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn run_tcp_ota(
    args: &OtaArgs,
    pre_resolved: Option<lan_target::CliResolvedLanTarget>,
    image_format: OtaImageFormat,
    req: &OtaStartRequest,
    payload: &[u8],
) -> Result<(), (u8, String)> {
    let lan = match pre_resolved {
        Some(l) => l,
        None => lan_target::resolve_cli_lan_target(&args.device, Some(args.timeout_ms))
            .map_err(|e| (e.exit_code, e.message))?,
    };
    let host = lan.resolved.unbracketed_host().to_string();
    let port = lan.resolved.port();
    let mut encryption_key = args.encryption_key;
    if encryption_key.is_none() {
        if let Some(vault) = super::open_cli_vault() {
            for candidate in lan.vault_lookup_keys(&args.device) {
                if let Some(k) = od_host::auth::VaultAuthenticator::lookup_sec2_key_for_target(
                    &vault, &candidate,
                ) {
                    encryption_key = Some(*k.expose_bytes());
                    break;
                }
            }
        }
    }
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| (EXIT_RUNTIME, format!("resolve {host}:{port}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err((
            EXIT_RUNTIME,
            format!("no addresses resolved for {host}:{port}"),
        ));
    }
    let connect_timeout = Duration::from_millis(args.timeout_ms.min(15_000));
    eprintln!("connecting to {host}:{port} over TCP...");
    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        if interrupt::is_interrupted() {
            return Err((EXIT_CANCELLED, "OTA connect cancelled by SIGINT".into()));
        }
        match od_host::lan::tcp::connect_tcp_with_retry(addr, connect_timeout) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = connected.ok_or_else(|| {
        (
            EXIT_RUNTIME,
            format!(
                "TCP connect to {host}:{port} failed: {}",
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown error".into())
            ),
        )
    })?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(args.timeout_ms)));
    let raw_link = TcpOtaLink::new(stream);
    super::block_on_single(async move {
        let mut link = Sec2OtaLink::connect(raw_link, encryption_key, 100)
            .await
            .map_err(|e| (EXIT_RUNTIME, e))?;
        let mut stock_handler = CliStockOtaHandler;
        run_dual_channel_ota_session(&mut link, image_format, req, payload, &mut stock_handler)
            .await
    })
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_ble_ota(
    _args: &OtaArgs,
    _image_format: OtaImageFormat,
    _req: &OtaStartRequest,
    _payload: &[u8],
) -> Result<(), (u8, String)> {
    Err((
        EXIT_UNSUPPORTED,
        "BLE OTA requires building od with --features ble-btleplug".into(),
    ))
}

#[cfg(feature = "ble-btleplug")]
fn run_ble_ota(
    args: &OtaArgs,
    image_format: OtaImageFormat,
    req: &OtaStartRequest,
    payload: &[u8],
) -> Result<(), (u8, String)> {
    use btleplug::api::{
        Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
    };
    use btleplug::platform::{Manager, Peripheral};
    use od_host::ble::{OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16};

    struct BleOtaLink {
        peripheral: Peripheral,
        ch: Characteristic,
        rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    }

    impl OtaLink for BleOtaLink {
        fn ack_timeout_ms(&self) -> u64 {
            BLE_ACK_TIMEOUT_MS
        }

        async fn write_frame(&mut self, frame: &[u8], reliable: bool) -> Result<(), String> {
            let kind = if reliable {
                WriteType::WithResponse
            } else {
                WriteType::WithoutResponse
            };
            self.peripheral
                .write(&self.ch, frame, kind)
                .await
                .map_err(|e| format!("BLE write: {e}"))
        }

        async fn read_raw_frame(&mut self, timeout_ms: u64) -> Result<Vec<u8>, OtaReadError> {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                if interrupt::is_interrupted() {
                    return Err(OtaReadError::Interrupted);
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(OtaReadError::Timeout);
                }
                let slice = rem.min(Duration::from_millis(100));
                match tokio::time::timeout(slice, self.rx.recv()).await {
                    Ok(Some(v)) => return Ok(v),
                    Ok(None) => {
                        return Err(OtaReadError::Terminal(
                            "BLE notification stream closed".into(),
                        ))
                    }
                    Err(_) => {
                        if Instant::now() >= deadline {
                            return Err(OtaReadError::Timeout);
                        }
                    }
                }
            }
        }

        async fn read_reply(&mut self, timeout_ms: u64) -> Result<OtaReply, OtaReadError> {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64;
                if rem == 0 {
                    return Err(OtaReadError::Timeout);
                }
                let raw = self.read_raw_frame(rem).await?;
                if is_ota_reply_frame(&raw) {
                    return decode_reply(&raw).map_err(|e| {
                        OtaReadError::Terminal(format!("invalid OTA reply {raw:02x?}: {e:?}"))
                    });
                }
            }
        }

        async fn close(&mut self) {
            let _ = self.peripheral.disconnect().await;
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (EXIT_RUNTIME, format!("tokio runtime: {e}")))?;

    rt.block_on(async move {
        let manager = Manager::new()
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("ble manager: {e}")))?;
        let adapters = manager
            .adapters()
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("ble adapters: {e}")))?;
        let adapter = match &args.adapter {
            Some(want) => adapters
                .into_iter()
                .find(|a| format!("{a:?}").contains(want))
                .ok_or_else(|| (EXIT_RUNTIME, format!("adapter '{want}' not found")))?,
            None => adapters
                .into_iter()
                .next()
                .ok_or_else(|| (EXIT_RUNTIME, "no BLE adapter found".to_string()))?,
        };

        let target_mac = args.device.to_ascii_uppercase();
        adapter
            .start_scan(ScanFilter::default())
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("ble scan: {e}")))?;

        let deadline =
            Instant::now() + Duration::from_millis(args.timeout_ms.max(DEFAULT_OTA_TIMEOUT_MS));
        let peripheral = loop {
            if interrupt::is_interrupted() {
                let _ = adapter.stop_scan().await;
                return Err((EXIT_CANCELLED, "BLE OTA scan cancelled by SIGINT".into()));
            }
            let peripherals = adapter
                .peripherals()
                .await
                .map_err(|e| (EXIT_RUNTIME, format!("peripherals: {e}")))?;
            let mut found = None;
            for p in peripherals {
                if let Ok(Some(props)) = p.properties().await {
                    let addr = props.address.to_string().to_ascii_uppercase();
                    let name = props.local_name.unwrap_or_default();
                    if addr == target_mac || name.eq_ignore_ascii_case(&args.device) {
                        found = Some(p);
                        break;
                    }
                }
            }
            if let Some(p) = found {
                break p;
            }
            if Instant::now() >= deadline {
                let _ = adapter.stop_scan().await;
                return Err((
                    EXIT_RUNTIME,
                    format!("timed out scanning for {}", args.device),
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let _ = adapter.stop_scan().await;

        eprintln!("connecting to {}...", args.device);
        tokio::time::timeout(Duration::from_millis(args.timeout_ms), peripheral.connect())
            .await
            .map_err(|_| (EXIT_RUNTIME, "BLE connect timed out".to_string()))?
            .map_err(|e| (EXIT_RUNTIME, format!("BLE connect: {e}")))?;

        peripheral
            .discover_services()
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("discover services: {e}")))?;

        let uuid_to_16 = |bytes: &[u8; 16]| -> Option<u16> {
            const BASE_TAIL: [u8; 12] = [
                0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB,
            ];
            if bytes[0..2] == [0, 0] && bytes[4..16] == BASE_TAIL {
                Some(u16::from_be_bytes([bytes[2], bytes[3]]))
            } else {
                None
            }
        };

        let ch = peripheral
            .characteristics()
            .into_iter()
            .find(|c| {
                uuid_to_16(c.service_uuid.as_bytes()) == Some(OPENDISPLAY_SERVICE_UUID_16)
                    && uuid_to_16(c.uuid.as_bytes()) == Some(OPENDISPLAY_CHAR_UUID_16)
            })
            .ok_or_else(|| {
                (
                    EXIT_RUNTIME,
                    "device missing OpenDisplay 0x2446 characteristic".to_string(),
                )
            })?;

        peripheral
            .subscribe(&ch)
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("subscribe 0x2446: {e}")))?;
        let mut stream = peripheral
            .notifications()
            .await
            .map_err(|e| (EXIT_RUNTIME, format!("notifications: {e}")))?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(n) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                if tx.send(n.value).is_err() {
                    break;
                }
            }
        });

        let raw_link = BleOtaLink { peripheral, ch, rx };
        let mut link = Sec2OtaLink::connect(raw_link, args.encryption_key, 100)
            .await
            .map_err(|e| (EXIT_RUNTIME, e))?;
        let mut stock_handler = CliStockOtaHandler;
        run_dual_channel_ota_session(&mut link, image_format, req, payload, &mut stock_handler)
            .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_ota::wire::{OtaDataAck, OtaReadyReply};
    use std::collections::VecDeque;

    struct ScriptedOtaLink {
        sent_data_seqs: Vec<u8>,
        replies: VecDeque<OtaReply>,
    }

    impl OtaLink for ScriptedOtaLink {
        fn ack_timeout_ms(&self) -> u64 {
            50
        }

        async fn write_frame(&mut self, frame: &[u8], _reliable: bool) -> Result<(), String> {
            if frame.len() >= 3 && frame[0] == 0x00 && frame[1] == 0xA1 {
                self.sent_data_seqs.push(frame[2]);
            }
            Ok(())
        }

        async fn read_raw_frame(&mut self, _timeout_ms: u64) -> Result<Vec<u8>, OtaReadError> {
            Err(OtaReadError::Terminal("unused in scripted test".into()))
        }

        async fn read_reply(&mut self, _timeout_ms: u64) -> Result<OtaReply, OtaReadError> {
            self.replies
                .pop_front()
                .ok_or_else(|| OtaReadError::Terminal("scripted replies exhausted".into()))
        }

        async fn close(&mut self) {}
    }

    #[test]
    fn stale_duplicate_sack_does_not_skip_unacknowledged_batch() {
        // 8 frames of 20 B each (`ack_every = 4`):
        // Batch 1 (`0..4`) ACKs `highest_seq = 3` -> `base = 4`.
        // Batch 2 (`4..8`) first receives a stale duplicate SACK `highest_seq = 2`
        // (`next_seq = 3`, `3u8.wrapping_sub(4u8) == 255`), which MUST NOT advance
        // `base` to `8`; instead frames `4..8` must be retransmitted and ACKed (`7`).
        let payload = [0x5Au8; 160];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x11; 32],
            target: OtaTarget::Esp32C3,
            flags: 0,
        };
        let mut link = ScriptedOtaLink {
            sent_data_seqs: Vec::new(),
            replies: VecDeque::from([
                OtaReply::Ready(OtaReadyReply {
                    version: 1,
                    flags: 0,
                    slot_size: 4096,
                    max_window: 8,
                    max_ack_every: 4,
                    max_frame: 20,
                }),
                OtaReply::DataAck(OtaDataAck {
                    highest_seq: 3,
                    ack_mask: 0x0F,
                }),
                // Stale SACK from before `base = 4`:
                OtaReply::DataAck(OtaDataAck {
                    highest_seq: 2,
                    ack_mask: 0x07,
                }),
                // Real SACK after retransmit of `4..8`:
                OtaReply::DataAck(OtaDataAck {
                    highest_seq: 7,
                    ack_mask: 0xFF,
                }),
                OtaReply::FinishOk,
            ]),
        };

        let permit =
            validate_ota_compatibility(FirmwareFamily::Rodie, OtaImageFormat::RodieEsp32App)
                .expect("Rodie -> Rodie permit");
        {
            let mut fut = std::pin::pin!(run_rodie_ota_session(&mut link, &permit, &req, &payload));
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            match std::future::Future::poll(fut.as_mut(), &mut cx) {
                std::task::Poll::Ready(res) => {
                    res.expect("session should recover cleanly after stale SACK");
                }
                std::task::Poll::Pending => panic!("scripted session unexpectedly suspended"),
            }
        }
        assert_eq!(
            link.sent_data_seqs,
            vec![0, 1, 2, 3, 4, 5, 6, 7, 4, 5, 6, 7]
        );
    }

    #[test]
    fn tcp_ota_link_preserves_frame_alignment_across_partial_read_timeouts() {
        use std::net::TcpListener;

        let mut raw_ack = [0u8; 16];
        let ack_len = od_ota::wire::encode_data_ack(
            &OtaDataAck {
                highest_seq: 42,
                ack_mask: 0xFFFF,
            },
            &mut raw_ack,
        )
        .unwrap();
        let framed = encode_lan_frame(&raw_ack[..ack_len]).unwrap();

        for prefix_len in [0usize, 1, 3] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            let mut link = TcpOtaLink::new(client);

            if prefix_len > 0 {
                server.write_all(&framed[..prefix_len]).unwrap();
                server.flush().unwrap();
            }
            let err = super::super::block_on_single(link.read_reply(40)).unwrap_err();
            assert!(
                matches!(err, OtaReadError::Timeout),
                "prefix={prefix_len} expected Timeout, got {err:?}"
            );

            server.write_all(&framed[prefix_len..]).unwrap();
            server.flush().unwrap();
            let reply = super::super::block_on_single(link.read_reply(100)).unwrap();
            match reply {
                OtaReply::DataAck(ack) => assert_eq!(ack.highest_seq, 42),
                other => panic!("prefix={prefix_len} expected DataAck(42), got {other:?}"),
            }
        }
    }

    struct DualChannelScriptedLink {
        sent_frames: Vec<Vec<u8>>,
        raw_replies: VecDeque<Vec<u8>>,
        ota_replies: VecDeque<OtaReply>,
        closed: bool,
    }

    impl DualChannelScriptedLink {
        fn with_fw_version(commit: &str, ota_replies: Vec<OtaReply>) -> Self {
            let mut fw_reply = vec![0x00, CMD_FIRMWARE_VERSION as u8, 1, 0, commit.len() as u8];
            fw_reply.extend_from_slice(commit.as_bytes());
            Self {
                sent_frames: Vec::new(),
                raw_replies: VecDeque::from([fw_reply]),
                ota_replies: VecDeque::from(ota_replies),
                closed: false,
            }
        }

        fn sent_ota_start(&self) -> bool {
            self.sent_frames
                .iter()
                .any(|f| f.len() >= 2 && f[0] == 0x00 && f[1] == 0xA0)
        }
    }

    impl OtaLink for DualChannelScriptedLink {
        fn ack_timeout_ms(&self) -> u64 {
            50
        }

        async fn write_frame(&mut self, frame: &[u8], _reliable: bool) -> Result<(), String> {
            self.sent_frames.push(frame.to_vec());
            Ok(())
        }

        async fn read_raw_frame(&mut self, _timeout_ms: u64) -> Result<Vec<u8>, OtaReadError> {
            self.raw_replies
                .pop_front()
                .ok_or_else(|| OtaReadError::Terminal("raw replies exhausted".into()))
        }

        async fn read_reply(&mut self, _timeout_ms: u64) -> Result<OtaReply, OtaReadError> {
            self.ota_replies
                .pop_front()
                .ok_or_else(|| OtaReadError::Terminal("ota replies exhausted".into()))
        }

        async fn close(&mut self) {
            self.closed = true;
        }
    }

    struct RecordingStockHandler {
        dispatched: Vec<(FirmwareFamily, OtaImageFormat, OtaChannel, usize)>,
    }

    impl StockOtaChannelHandler for RecordingStockHandler {
        async fn run_stock_ota(
            &mut self,
            permit: OtaCompatibilityPermit,
            raw_image: &[u8],
        ) -> Result<(), (u8, String)> {
            self.dispatched.push((
                permit.target_family(),
                permit.image_format(),
                permit.channel(),
                raw_image.len(),
            ));
            Ok(())
        }
    }

    fn poll_ready<F: std::future::Future>(fut: F) -> F::Output {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        match std::future::Future::poll(fut.as_mut(), &mut cx) {
            std::task::Poll::Ready(out) => out,
            std::task::Poll::Pending => panic!("scripted dual-channel future suspended"),
        }
    }

    #[test]
    fn dual_channel_rodie_to_rodie_succeeds() {
        let payload = [0x22u8; 64];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x33; 32],
            target: OtaTarget::Nrf52840,
            flags: 0,
        };
        let mut link = DualChannelScriptedLink::with_fw_version(
            "rodie-0.1.0",
            vec![
                OtaReply::Ready(OtaReadyReply {
                    version: 1,
                    flags: 0,
                    slot_size: 4096,
                    max_window: 8,
                    max_ack_every: 4,
                    max_frame: 64,
                }),
                OtaReply::FinishOk,
            ],
        );
        let mut stock = RecordingStockHandler {
            dispatched: Vec::new(),
        };

        let res = poll_ready(run_dual_channel_ota_session(
            &mut link,
            OtaImageFormat::RodieNrfRawApp,
            &req,
            &payload,
            &mut stock,
        ));
        assert!(res.is_ok(), "Rodie -> Rodie must succeed: {res:?}");
        assert!(link.sent_ota_start());
        assert!(stock.dispatched.is_empty());
    }

    #[test]
    fn dual_channel_stock_to_stock_routes_without_sending_rodie_start() {
        let payload = [0x44u8; 64];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x55; 32],
            target: OtaTarget::Nrf52840,
            flags: 0,
        };
        for (fmt, expected_channel) in [
            (OtaImageFormat::StockMcuboot, OtaChannel::StockMcubootSmp),
            (
                OtaImageFormat::StockSilabsGbl,
                OtaChannel::StockSilabsAppLoader,
            ),
            (
                OtaImageFormat::StockNordicLegacyDfuZip,
                OtaChannel::StockNordicLegacyDfu,
            ),
            (OtaImageFormat::StockEsp32App, OtaChannel::StockEsp32Ota),
        ] {
            let mut link = DualChannelScriptedLink::with_fw_version("a1b2c3d4", vec![]);
            let mut stock = RecordingStockHandler {
                dispatched: Vec::new(),
            };
            let res = poll_ready(run_dual_channel_ota_session(
                &mut link, fmt, &req, &payload, &mut stock,
            ));
            assert!(
                res.is_ok(),
                "Stock -> Stock ({fmt:?}) must succeed: {res:?}"
            );
            assert!(
                !link.sent_ota_start(),
                "Stock -> Stock must never emit Rodie CMD_OTA_START"
            );
            assert!(link.closed);
            assert_eq!(
                stock.dispatched,
                vec![(
                    FirmwareFamily::StockOpenDisplay,
                    fmt,
                    expected_channel,
                    payload.len()
                )]
            );
        }
    }

    #[test]
    fn dual_channel_stock_to_rodie_rejected_before_ota_start() {
        let payload = [0x44u8; 64];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x55; 32],
            target: OtaTarget::Nrf52840,
            flags: 0,
        };
        for fmt in [
            OtaImageFormat::StockMcuboot,
            OtaImageFormat::StockSilabsGbl,
            OtaImageFormat::StockNordicLegacyDfuZip,
            OtaImageFormat::StockEsp32App,
        ] {
            let mut link = DualChannelScriptedLink::with_fw_version("rodie-0.1.0", vec![]);
            let mut stock = RecordingStockHandler {
                dispatched: Vec::new(),
            };
            let err = poll_ready(run_dual_channel_ota_session(
                &mut link, fmt, &req, &payload, &mut stock,
            ))
            .expect_err("Stock image -> Rodie device must fail closed");
            assert_eq!(err.0, EXIT_USAGE);
            assert!(err.1.contains("refusing cross-flash"), "msg: {}", err.1);
            assert!(!link.sent_ota_start());
            assert!(link.closed);
            assert!(stock.dispatched.is_empty());
        }
    }

    #[test]
    fn dual_channel_rodie_to_stock_rejected_before_ota_start() {
        let payload = [0x22u8; 64];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x33; 32],
            target: OtaTarget::Nrf52840,
            flags: 0,
        };
        for fmt in [
            OtaImageFormat::RodieNrfRawApp,
            OtaImageFormat::RodieEsp32App,
        ] {
            let mut link = DualChannelScriptedLink::with_fw_version("a1b2c3d4", vec![]);
            let mut stock = RecordingStockHandler {
                dispatched: Vec::new(),
            };
            let err = poll_ready(run_dual_channel_ota_session(
                &mut link, fmt, &req, &payload, &mut stock,
            ))
            .expect_err("Rodie image -> Stock device must fail closed");
            assert_eq!(err.0, EXIT_USAGE);
            assert!(err.1.contains("refusing cross-flash"), "msg: {}", err.1);
            assert!(!link.sent_ota_start());
            assert!(link.closed);
            assert!(stock.dispatched.is_empty());
        }
    }

    #[test]
    fn dual_channel_missing_version_tag_fails_closed_before_ota_start() {
        let payload = [0x22u8; 64];
        let req = OtaStartRequest {
            total_len: payload.len() as u32,
            sha256: [0x33; 32],
            target: OtaTarget::Nrf52840,
            flags: 0,
        };
        let mut link = DualChannelScriptedLink::with_fw_version("", vec![]);
        let mut stock = RecordingStockHandler {
            dispatched: Vec::new(),
        };
        let err = poll_ready(run_dual_channel_ota_session(
            &mut link,
            OtaImageFormat::RodieNrfRawApp,
            &req,
            &payload,
            &mut stock,
        ))
        .expect_err("missing commit tag must fail closed");
        assert_eq!(err.0, EXIT_RUNTIME);
        assert!(err.1.contains("MissingVersionTag"), "msg: {}", err.1);
        assert!(!link.sent_ota_start());
        assert!(stock.dispatched.is_empty());

        let mut bad_link = DualChannelScriptedLink::with_fw_version("custom-fw", vec![]);
        let bad_err = poll_ready(run_dual_channel_ota_session(
            &mut bad_link,
            OtaImageFormat::RodieNrfRawApp,
            &req,
            &payload,
            &mut stock,
        ))
        .expect_err("unrecognized commit tag must fail closed");
        assert_eq!(bad_err.0, EXIT_RUNTIME);
        assert!(
            bad_err.1.contains("UnrecognizedVersionTag"),
            "msg: {}",
            bad_err.1
        );
        assert!(!bad_link.sent_ota_start());
        assert!(stock.dispatched.is_empty());
    }

    #[test]
    fn dual_channel_rodie_cross_architecture_rejected_before_ota_start() {
        let payload = [0x22u8; 64];
        for (target, image_format) in [
            (OtaTarget::Nrf52840, OtaImageFormat::RodieEsp32App),
            (OtaTarget::Esp32C3, OtaImageFormat::RodieNrfRawApp),
        ] {
            let req = OtaStartRequest {
                total_len: payload.len() as u32,
                sha256: [0x33; 32],
                target,
                flags: 0,
            };
            let mut link = DualChannelScriptedLink::with_fw_version("rodie-0.1.0", vec![]);
            let mut stock = RecordingStockHandler {
                dispatched: Vec::new(),
            };
            let err = poll_ready(run_dual_channel_ota_session(
                &mut link,
                image_format,
                &req,
                &payload,
                &mut stock,
            ))
            .expect_err("Rodie cross-architecture flash must fail closed");
            assert_eq!(err.0, EXIT_USAGE);
            assert!(
                err.1.contains("refusing cross-architecture Rodie flash"),
                "msg: {}",
                err.1
            );
            assert!(!link.sent_ota_start());
            assert!(link.closed);
            assert!(stock.dispatched.is_empty());
        }
    }
}

#[cfg(test)]
mod od165_ota_budget_tests {
    use super::ota_chunk_len;
    use od_proto::budget::ProtectionOverhead;

    #[test]
    fn od165_ota_chunk_len_never_clamps_up_to_twenty_and_caps_at_240() {
        let h2d = ProtectionOverhead::Sec2H2d.bytes();
        // 20 B - 16 B SEC2 overhead = 4 B (NOT 20 B).
        assert_eq!(ota_chunk_len(20, h2d), Ok(20 - h2d));
        // Exact 1 B minimum succeeds; 0 B available rejects.
        assert_eq!(ota_chunk_len((h2d + 1) as u16, h2d), Ok(1));
        assert!(ota_chunk_len(h2d as u16, h2d).is_err());
        // Larger LAN frame caps at 240 B with or without SEC2 overhead.
        assert_eq!(ota_chunk_len(1024, 0), Ok(240));
        assert_eq!(ota_chunk_len(1024, h2d), Ok(240));
        // Exact 240 B plaintext route without overhead yields 240 B.
        assert_eq!(ota_chunk_len(240, 0), Ok(240));
    }
}
