//! Transport-neutral OpenDisplay device control protocol helpers shared across
//! BLE (`od-device-ble`) and IP/Thread/Wi-Fi (`od-device-net`).
//!
//! Covers `CMD_READ_IDENT` (`0x0046`), `CMD_FIRMWARE_VERSION` (`0x0043`),
//! `CMD_CONFIG_READ` (`0x0040`), `CMD_CONFIG_WRITE`/`CMD_CONFIG_CHUNK`
//! (`0x0041`/`0x0042`), `CMD_READ_MSD` (`0x0044`), `CMD_POWER_OFF` (`0x000E`),
//! and `CMD_REBOOT` (`0x000F`).

use od_proto::config_read::{FIRST_DATA_LEN, NEXT_DATA_LEN};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::{DeviceIdentity, DisplayIdentity, FirmwareTarget, IdentityTail};
use od_proto::response::{ConfigReadChunk, EncodeError, ResponseEncoder};

pub use od_crypto_rust::sec2::ecdh::P256Provider;
pub use od_crypto_rust::BlockCipher128;

use crate::security::{ClaimGeneration, ClaimToken};

/// Narrow board-level cryptography and identity capability trait shared across
/// BLE (`ConfigPersistence`) and IP (`DeviceControl`) adapters so each board
/// wires its initialized platform crypto singleton (TRNG, AES-128, P-256 ECC)
/// and SEC2 identity in one place (`OD-193`).
pub trait BoardCrypto {
    /// Fill `dest` with cryptographically strong random bytes (`A1`).
    fn fill_auth_random(&mut self, _dest: &mut [u8]) -> bool {
        false
    }

    /// Returns the board's AES-128 block cipher engine.
    fn aes_engine(&self) -> &dyn BlockCipher128;

    /// Returns the board's NIST P-256 ECDH provider.
    fn p256_engine(&self) -> &dyn P256Provider;
    /// 8-byte SEC2 device identifier (`UID`).
    fn sec2_uid(&self) -> [u8; 8] {
        [0; 8]
    }
    /// SEC2 device flags advertised during handshakes.
    fn sec2_dflags(&self) -> u8 {
        0
    }
    /// Optional shared physical claim-window handle (`OD-181`).
    ///
    /// When provided, the default `sec2_claim_*` and `*_sec2_claim_reservation`
    /// methods delegate directly to it so board crates do not repeat claim-window
    /// boilerplate.
    fn claim_window(&self) -> Option<&crate::security::BoardClaimWindow> {
        None
    }
    /// Returns `true` when physical/gesture claim mode (`0x0055`) is active.
    fn sec2_claim_mode(&self) -> bool {
        self.sec2_claim_window_s() > 0
    }
    /// Remaining seconds in the active physical claim window (`0` when closed).
    fn sec2_claim_window_s(&self) -> u16 {
        self.claim_window().map_or(0, |w| w.remaining_s())
    }
    /// Active physical claim window generation (`None` when closed/expired, `A14`).
    fn sec2_claim_generation(&self) -> Option<ClaimGeneration> {
        if let Some(w) = self.claim_window() {
            w.active_generation()
        } else {
            self.sec2_claim_mode()
                .then(|| ClaimGeneration::new(1).expect("1 is non-zero"))
        }
    }
    /// Reserves `generation` exclusively before starting durable claim persistence,
    /// returning a move-only [`ClaimToken`] on success.
    fn try_reserve_sec2_claim(&mut self, generation: ClaimGeneration) -> Option<ClaimToken> {
        if let Some(w) = self.claim_window() {
            w.try_reserve(generation)
        } else {
            (self.sec2_claim_generation() == Some(generation)).then(|| {
                ClaimToken::from_non_zero(
                    core::num::NonZeroU32::new(generation.get()).expect("generation is non-zero"),
                )
            })
        }
    }
    /// Releases `token` reservation on failed claim persistence.
    fn release_sec2_claim_reservation(&mut self, token: ClaimToken) {
        if let Some(w) = self.claim_window() {
            w.release_reservation(token);
        }
    }
    /// Consumes `token` reservation after durable claim commit succeeds.
    fn consume_sec2_claim_reservation(&mut self, token: ClaimToken) {
        if let Some(w) = self.claim_window() {
            w.consume_reservation(token);
        } else {
            self.consume_sec2_claim_mode();
        }
    }
    /// Consumes/closes the active physical claim window after durable claim commit.
    fn consume_sec2_claim_mode(&mut self) {}
}

/// Fail-closed default [`BoardCrypto`] for tests and bring-up stubs without
/// hardware crypto or a physical claim window.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopBoardCrypto;

struct FailClosedNoopAes;

impl BlockCipher128 for FailClosedNoopAes {
    fn encrypt_block(&self, _key: &[u8; 16], _block: &mut [u8; 16]) {
        panic!("NoopBoardCrypto cannot encrypt without a configured BoardCrypto::aes_engine");
    }
}

struct FailClosedNoopP256;

impl P256Provider for FailClosedNoopP256 {
    fn is_valid_point(&self, _pub_xy: &[u8; 64]) -> bool {
        false
    }

    fn public_from_scalar(
        &self,
        _scalar: &[u8; 32],
    ) -> Result<[u8; 64], od_crypto_rust::sec2::ecdh::EcdhError> {
        Err(od_crypto_rust::sec2::ecdh::EcdhError::InvalidScalar)
    }

    fn agree_with_scalar(
        &self,
        _scalar: &[u8; 32],
        _peer_xy: &[u8; 64],
    ) -> Result<[u8; 32], od_crypto_rust::sec2::ecdh::EcdhError> {
        Err(od_crypto_rust::sec2::ecdh::EcdhError::BadPoint)
    }
}

impl BoardCrypto for NoopBoardCrypto {
    fn aes_engine(&self) -> &dyn BlockCipher128 {
        &FailClosedNoopAes
    }

    fn p256_engine(&self) -> &dyn P256Provider {
        &FailClosedNoopP256
    }
}

impl<B: BoardCrypto + ?Sized> BoardCrypto for &mut B {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        (**self).fill_auth_random(dest)
    }

    fn aes_engine(&self) -> &dyn BlockCipher128 {
        (**self).aes_engine()
    }

    fn p256_engine(&self) -> &dyn P256Provider {
        (**self).p256_engine()
    }

    fn sec2_uid(&self) -> [u8; 8] {
        (**self).sec2_uid()
    }

    fn sec2_dflags(&self) -> u8 {
        (**self).sec2_dflags()
    }

    fn claim_window(&self) -> Option<&crate::security::BoardClaimWindow> {
        (**self).claim_window()
    }

    fn sec2_claim_mode(&self) -> bool {
        (**self).sec2_claim_mode()
    }

    fn sec2_claim_window_s(&self) -> u16 {
        (**self).sec2_claim_window_s()
    }

    fn sec2_claim_generation(&self) -> Option<ClaimGeneration> {
        (**self).sec2_claim_generation()
    }

    fn try_reserve_sec2_claim(&mut self, generation: ClaimGeneration) -> Option<ClaimToken> {
        (**self).try_reserve_sec2_claim(generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: ClaimToken) {
        (**self).release_sec2_claim_reservation(token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: ClaimToken) {
        (**self).consume_sec2_claim_reservation(token);
    }

    fn consume_sec2_claim_mode(&mut self) {
        (**self).consume_sec2_claim_mode();
    }
}

use crate::command_dispatch::{
    finalize_config_commit, CommandOutcome, ConfigReadCursor, RebootObligation, RebootReason,
    TransferScratch,
};
use crate::storage::{ConfigWriteReassembler, ConfigWriteStep};
use crate::DisplayConfiguration;

pub const FW_VERSION_MAJOR: u8 = 3;
pub const FW_VERSION_MINOR: u8 = 0;
pub const FW_VERSION_STR: &str = "3.0";
pub const FW_VERSION_SHA: &[u8] = b"rodie-0.1.0";

pub const MAX_PROBE_REPLY_LEN: usize = 128;
pub const MAX_CONFIG_CHUNK_FRAME_LEN: usize = 6 + NEXT_DATA_LEN;

/// OpenDisplay v1 Manufacturer Specific Data (MSD) payload length (excluding 2-byte company ID).
pub const MSD_PAYLOAD_LEN: usize = 14;
/// Byte index of the encoded chip temperature within the 14-byte v1 MSD payload.
pub const MSD_CHIP_TEMPERATURE_INDEX: usize = 11;
/// Number of dynamic sensor/button bytes between `button_data` (byte 0) and chip temperature.
pub const MSD_EXTRA_DYNAMIC_LEN: usize = MSD_CHIP_TEMPERATURE_INDEX - 1;
/// Byte index of the status/reboot/loop-counter byte within the 14-byte v1 MSD payload.
pub const MSD_STATUS_BYTE_INDEX: usize = 13;

/// Live telemetry encoded into OpenDisplay v1 Manufacturer Specific Data (MSD),
/// shared across BLE advertising, `CMD_READ_MSD`, and DNS-SD/SRP `msd=` TXT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MsdTelemetry {
    pub battery_mv: u16,
    /// Signed temperature in 0.5 °C units (`0` = 0.0 °C).
    pub temperature_half_c: i16,
    pub button_data: u8,
    pub extra_dynamic_data: [u8; MSD_EXTRA_DYNAMIC_LEN],
    pub loop_counter: u8,
    pub reboot_flag: bool,
}

/// Encode [`MsdTelemetry`] into the 14-byte OpenDisplay v1 MSD payload.
pub fn build_msd_payload_from(telemetry: MsdTelemetry) -> [u8; MSD_PAYLOAD_LEN] {
    let mut payload = [0u8; MSD_PAYLOAD_LEN];
    payload[0] = telemetry.button_data;
    payload[1..MSD_CHIP_TEMPERATURE_INDEX].copy_from_slice(&telemetry.extra_dynamic_data);
    payload[MSD_CHIP_TEMPERATURE_INDEX] = (telemetry.temperature_half_c + 80).clamp(0, 255) as u8;
    let batt_10mv = (telemetry.battery_mv / 10).min(0x1FF);
    payload[12] = (batt_10mv & 0xFF) as u8;
    let mut status = ((batt_10mv >> 8) & 1) as u8;
    if telemetry.reboot_flag {
        status |= wire::OD_MSD_STATUS_REBOOT_FLAG as u8;
    }
    status |= (telemetry.loop_counter & 0x0F) << 4;
    payload[MSD_STATUS_BYTE_INDEX] = status;
    payload
}

/// Encode a default [`MsdTelemetry`] payload with only `reboot_flag` set.
pub fn build_msd_payload(reboot_flag: bool) -> [u8; MSD_PAYLOAD_LEN] {
    build_msd_payload_from(MsdTelemetry {
        reboot_flag,
        ..Default::default()
    })
}

/// Static device identity metadata used to encode `CMD_READ_IDENT` (`0x0046`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceIdentConfig {
    pub display: DisplayConfiguration,
    pub target: FirmwareTarget,
    pub panel_ic_type: u16,
    pub board: Option<&'static str>,
}

/// Encode `CMD_READ_IDENT` (`0x0046`) reply for the configured device with extra
/// dynamic identity tail flags (`OD_IDENT_FLAG_SEC_V2`, `OD_IDENT_FLAG_CLAIMED`,
/// `OD_IDENT_FLAG_CLAIM_MODE`).
pub fn encode_ident_reply_with_flags(
    config: &DeviceIdentConfig,
    extra_flags: u8,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let displays = [DisplayIdentity {
        panel_ic_type: config.panel_ic_type,
        pixel_width: config.display.width,
        pixel_height: config.display.height,
        color_scheme: config.display.color_scheme,
    }];
    let ident = DeviceIdentity::new(
        wire::OD_PROTOCOL_VERSION_MINOR as u8,
        config.target,
        &displays,
        Some(IdentityTail {
            flags: (wire::OD_IDENT_FLAG_CONFIG_DRIVEN as u8) | extra_flags,
            max_config: 4096,
            max_seq_steps: 255,
            escapes: (wire::OD_IDENT_ESC_WINDOW | wire::OD_IDENT_ESC_FILL) as u8,
            board: config.board,
            extra: &[],
        }),
    )
    .map_err(|_| EncodeError::InvalidParameter)?;
    ResponseEncoder::encode_read_ident(&ident, out)
}

/// Encode `CMD_READ_IDENT` (`0x0046`) reply for the configured device.
pub fn encode_ident_reply(
    config: &DeviceIdentConfig,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    encode_ident_reply_with_flags(config, 0, out)
}

/// Computes dynamic security flags for `CMD_READ_IDENT` (`0x0046`) from `control`.
pub fn ident_security_flags<C: DeviceControl>(control: &C) -> u8 {
    let mut flags = 0u8;
    if cfg!(feature = "sec2-ecdh") {
        flags |= wire::OD_IDENT_FLAG_SEC_V2 as u8;
    }
    let sec_cfg = crate::security::DeviceSecurityConfig::from_blob(control.current_config());
    if sec_cfg.is_locked() {
        flags |= wire::OD_IDENT_FLAG_CLAIMED as u8;
    }
    if control.board_crypto().sec2_claim_mode() {
        flags |= wire::OD_IDENT_FLAG_CLAIM_MODE as u8;
    }
    flags
}

/// Encode `CMD_READ_MSD` (`0x0044`) reply (`[0x00, 0x44, mfr_le[2], msd[14]]`, 18 bytes).
pub fn encode_msd_reply(msd: &[u8; MSD_PAYLOAD_LEN], out: &mut [u8]) -> Result<usize, EncodeError> {
    const REPLY_LEN: usize = 4 + MSD_PAYLOAD_LEN;
    let slot = out
        .get_mut(..REPLY_LEN)
        .ok_or(EncodeError::BufferTooShort)?;
    slot[0] = wire::RESP_ACK as u8;
    slot[1] = wire::CMD_READ_MSD as u8;
    slot[2..4].copy_from_slice(&od_proto::identity::MANUFACTURER_ID.to_le_bytes());
    slot[4..REPLY_LEN].copy_from_slice(msd);
    Ok(REPLY_LEN)
}

/// Encode `CMD_FIRMWARE_VERSION` (`0x0043`) reply.
pub fn encode_fw_version_reply(out: &mut [u8]) -> Result<usize, EncodeError> {
    let needed = 5 + FW_VERSION_SHA.len();
    let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
    slot[0] = wire::RESP_ACK as u8;
    slot[1] = wire::CMD_FIRMWARE_VERSION as u8;
    slot[2] = FW_VERSION_MAJOR;
    slot[3] = FW_VERSION_MINOR;
    slot[4] = FW_VERSION_SHA.len() as u8;
    slot[5..needed].copy_from_slice(FW_VERSION_SHA);
    Ok(needed)
}

/// Number of `CMD_CONFIG_READ` (`0x0040`) chunks required for `blob_len`.
pub const fn config_read_chunk_count(blob_len: usize) -> u16 {
    if blob_len <= FIRST_DATA_LEN {
        return 1;
    }
    1 + (blob_len - FIRST_DATA_LEN).div_ceil(NEXT_DATA_LEN) as u16
}

/// Encode one `CMD_CONFIG_READ` (`0x0040`) chunk from `blob`.
pub fn encode_config_chunk(
    blob: &[u8],
    chunk_index: u16,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    if chunk_index == 0 {
        let total = u16::try_from(blob.len()).map_err(|_| EncodeError::InvalidParameter)?;
        let end = blob.len().min(FIRST_DATA_LEN);
        return ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 0,
                total_len: Some(total),
                data: &blob[..end],
            },
            out,
        );
    }
    let start = FIRST_DATA_LEN + usize::from(chunk_index - 1) * NEXT_DATA_LEN;
    if start >= blob.len() {
        return Err(EncodeError::InvalidParameter);
    }
    let end = (start + NEXT_DATA_LEN).min(blob.len());
    ResponseEncoder::encode_config_read_chunk(
        ConfigReadChunk {
            chunk_index,
            total_len: None,
            data: &blob[start..end],
        },
        out,
    )
}

/// Transport over which a display image transfer arrived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferTransport {
    #[default]
    Ble,
    Tcp,
}

impl TransferTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ble => "ble",
            Self::Tcp => "tcp",
        }
    }
}

/// Zero-allocation, RAM-only per-upload timing accumulators shared across BLE
/// and Thread/Wi-Fi TCP transports.
///
/// All microsecond accumulators use `u32` (max ~71.5 minutes per transfer,
/// saturating) to avoid 64-bit struct bloat and 64-bit divisions on 32-bit MCUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferTimings {
    pub frames_rx: u32,
    pub bytes_rx: u32,
    pub sacks_tx: u32,
    pub ooo_frames: u32,
    pub dup_frames: u32,
    pub begin_frame_us: u32,
    pub ble_dispatch_us: u32,
    pub spi_write_us: u32,
    pub inflate_us: u32,
    pub proto_us: u32,
    pub inflate_and_proto_us: u32,
    pub pkt_to_spi_min_us: u32,
    pub pkt_to_spi_max_us: u32,
    pub pkt_to_spi_sum_us: u32,
    pub pkt_to_spi_count: u32,
    pub refresh_us: u32,
    pub transfer_us: u32,
    pub total_us: u32,
    pub idle_wait_us: u32,
    pub start_conn_interval_us: u32,
    pub conn_interval_us: u32,
    pub transport: TransferTransport,
    pub rssi_dbm: i8,
    pub tx_phy: u8,
    pub rx_phy: u8,
    pub completed: bool,
}

impl TransferTimings {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub const fn avg_pkt_to_spi_us(&self) -> u32 {
        match self.pkt_to_spi_sum_us.checked_div(self.pkt_to_spi_count) {
            Some(avg) => avg,
            None => 0,
        }
    }

    pub fn record_pkt_to_spi(&mut self, us: u32) {
        if self.pkt_to_spi_count == 0 || us < self.pkt_to_spi_min_us {
            self.pkt_to_spi_min_us = us;
        }
        if us > self.pkt_to_spi_max_us {
            self.pkt_to_spi_max_us = us;
        }
        self.pkt_to_spi_sum_us = self.pkt_to_spi_sum_us.saturating_add(us);
        self.pkt_to_spi_count = self.pkt_to_spi_count.saturating_add(1);
    }

    pub const fn has_activity(&self) -> bool {
        self.frames_rx > 0 || self.begin_frame_us > 0
    }

    /// Effective receive throughput in bytes per second (`0` when `transfer_us == 0`,
    /// saturating at `u32::MAX`). Avoids 64-bit division (`__aeabi_uldivmod` /
    /// `__udivdi3`) on 32-bit MCUs via 32-bit fast path + exact restoring division.
    pub const fn rate_bps(&self) -> u32 {
        if self.transfer_us == 0 {
            return 0;
        }
        let num = (self.bytes_rx as u64) * 1_000_000;
        if num <= u32::MAX as u64 {
            return (num as u32) / self.transfer_us;
        }
        let den = self.transfer_us as u64;
        if (num >> 32) >= den {
            return u32::MAX;
        }
        let mut rem = num;
        let mut q: u32 = 0;
        let mut bit: u32 = 1 << 31;
        let mut d = den << 31;
        while bit != 0 {
            if rem >= d {
                rem -= d;
                q |= bit;
            }
            d >>= 1;
            bit >>= 1;
        }
        q
    }
}

impl core::fmt::Display for TransferTimings {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "xfer tx={} ok={} ci={}->{}us phy={}M/{}M rssi={}dBm frames={} rx={} rate={}B/s sacks={} ooo={} dup={} init={}us dispatch={}us (inflate={}us proto={}us spi={}us) pkt2spi={}/{}/{}us xfer={}us refresh={}us total={}us idle={}us",
            self.transport.as_str(),
            self.completed,
            self.start_conn_interval_us,
            self.conn_interval_us,
            self.tx_phy,
            self.rx_phy,
            self.rssi_dbm,
            self.frames_rx,
            self.bytes_rx,
            self.rate_bps(),
            self.sacks_tx,
            self.ooo_frames,
            self.dup_frames,
            self.begin_frame_us,
            self.ble_dispatch_us,
            self.inflate_us,
            self.proto_us,
            self.spi_write_us,
            self.pkt_to_spi_min_us,
            self.avg_pkt_to_spi_us(),
            self.pkt_to_spi_max_us,
            self.transfer_us,
            self.refresh_us,
            self.total_us,
            self.idle_wait_us,
        )
    }
}

/// Result of committing a new Flex configuration blob to persistent storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlCommitError {
    Busy,
    Failed,
}

/// Transport-neutral platform control hook shared by BLE, Thread, and Wi-Fi.
#[allow(async_fn_in_trait)]
pub trait DeviceControl {
    /// Explicit board cryptography, SEC2 identity, and physical claim-window provider.
    type Crypto: BoardCrypto + ?Sized;

    fn board_crypto(&self) -> &Self::Crypto;
    fn board_crypto_mut(&mut self) -> &mut Self::Crypto;

    fn ident(&self) -> DeviceIdentConfig;
    fn current_config(&self) -> &[u8];
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError>;
    fn allow_write(&self) -> bool {
        true
    }
    fn clear_reboot_flag(&mut self) {}
    fn msd_payload(&self) -> Option<[u8; 14]> {
        None
    }
    fn temperature_c(&self) -> i8 {
        0x7f
    }
    fn power_off(&mut self) -> bool {
        false
    }
    fn on_transfer_timings(&mut self, _timings: &TransferTimings) {}
    fn reboot(&mut self) -> !;
}

/// Single-source-of-truth dispatcher for transport-neutral control opcodes:
/// `CMD_READ_IDENT`, `CMD_FIRMWARE_VERSION`, `CMD_CONFIG_READ`, `CMD_CONFIG_WRITE`,
/// `CMD_CONFIG_CHUNK`, `CMD_READ_MSD`, `CMD_POWER_OFF`, and `CMD_REBOOT`.
///
/// Returns an exhaustive [`CommandOutcome`], preserving [`RebootObligation`]
/// across final-reply send errors once a durable config commit or `CMD_REBOOT`
/// has succeeded (`OD-169`).
pub async fn dispatch_control_frame<C, E, SendFn>(
    frame: &[u8],
    busy_for_config_write: bool,
    control: &mut C,
    config_writer: &mut ConfigWriteReassembler,
    scratch: &mut TransferScratch<'_>,
    mut send_reply: SendFn,
) -> Result<CommandOutcome, E>
where
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
{
    if frame.len() < 2 || frame[0] != 0x00 {
        return Ok(CommandOutcome::Unhandled);
    }
    let cmd_lo = u32::from(frame[1]);

    let op = wire::CommandOpcode(u16::from(frame[1]));
    let mut status_buf = [0u8; 3];

    if frame.len() == 2 && cmd_lo == wire::CMD_READ_IDENT {
        let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
        let send = match encode_ident_reply_with_flags(
            &control.ident(),
            ident_security_flags(control),
            &mut reply_buf,
        ) {
            Ok(n) => &reply_buf[..n],
            Err(_) => {
                let n = ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0);
                &status_buf[..n]
            }
        };
        send_reply(send).await?;
        return Ok(CommandOutcome::SingleReply { len: send.len() });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_FIRMWARE_VERSION {
        let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
        let send = match encode_fw_version_reply(&mut reply_buf) {
            Ok(n) => &reply_buf[..n],
            Err(_) => {
                let n = ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0);
                &status_buf[..n]
            }
        };
        send_reply(send).await?;
        return Ok(CommandOutcome::SingleReply { len: send.len() });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_READ_MSD {
        let mut reply_buf = [0u8; 4 + MSD_PAYLOAD_LEN];
        let send = match control.msd_payload() {
            Some(msd) => match encode_msd_reply(&msd, &mut reply_buf) {
                Ok(n) => &reply_buf[..n],
                Err(_) => {
                    let n = ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0);
                    &status_buf[..n]
                }
            },
            None => {
                let n = ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0);
                &status_buf[..n]
            }
        };
        send_reply(send).await?;
        return Ok(CommandOutcome::SingleReply { len: send.len() });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_CONFIG_READ {
        let blob = control.current_config();
        let mut cursor = ConfigReadCursor::new(config_read_chunk_count(blob.len()));
        while let Some(idx) = cursor.next_chunk_index() {
            let mut cbuf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
            let send = match encode_config_chunk(blob, idx, &mut cbuf) {
                Ok(n) => &cbuf[..n],
                Err(_) => {
                    let n = ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0);
                    &status_buf[..n]
                }
            };
            send_reply(send).await?;
            cursor.on_chunk_accepted();
        }
        if cursor.should_clear_reboot_flag() {
            control.clear_reboot_flag();
        }
        return Ok(CommandOutcome::StreamedConfigRead {
            chunks_sent: cursor.chunks_sent(),
        });
    }
    if cmd_lo == wire::CMD_CONFIG_WRITE || cmd_lo == wire::CMD_CONFIG_CHUNK {
        let mut committed: Option<Result<(), ControlCommitError>> = None;
        let reply_len = if busy_for_config_write {
            ResponseEncoder::encode_nack(
                op,
                &[wire::OD_ERR_CONFIG_WRITE_BUSY as u8],
                &mut status_buf,
            )
            .unwrap_or(0)
        } else {
            match config_writer.push(frame, scratch.as_mut_slice()) {
                ConfigWriteStep::PendingAck => {
                    ResponseEncoder::encode_ack(op, &[], &mut status_buf).unwrap_or(0)
                }
                ConfigWriteStep::Complete(blob) => {
                    if !control.allow_write() {
                        ResponseEncoder::encode_nack(
                            op,
                            &[wire::OD_ERR_CONFIG_WRITE_FAILED as u8],
                            &mut status_buf,
                        )
                        .unwrap_or(0)
                    } else {
                        let res = control.commit_config(blob).await;
                        committed = Some(res);
                        match res {
                            Ok(()) => {
                                ResponseEncoder::encode_ack(op, &[], &mut status_buf).unwrap_or(0)
                            }
                            Err(ControlCommitError::Busy) => ResponseEncoder::encode_nack(
                                op,
                                &[wire::OD_ERR_CONFIG_WRITE_BUSY as u8],
                                &mut status_buf,
                            )
                            .unwrap_or(0),
                            Err(ControlCommitError::Failed) => ResponseEncoder::encode_nack(
                                op,
                                &[wire::OD_ERR_CONFIG_WRITE_FAILED as u8],
                                &mut status_buf,
                            )
                            .unwrap_or(0),
                        }
                    }
                }
                ConfigWriteStep::Nack(code) => {
                    ResponseEncoder::encode_nack(op, &[code], &mut status_buf).unwrap_or(0)
                }
            }
        };
        let send_res = send_reply(&status_buf[..reply_len]).await;
        if let Some(commit_res) = committed {
            return finalize_config_commit(commit_res, reply_len, send_res);
        }
        send_res?;
        return Ok(CommandOutcome::SingleReply { len: reply_len });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_POWER_OFF {
        let accepted = control.power_off();
        let n = if accepted {
            ResponseEncoder::encode_ack(op, &[], &mut status_buf).unwrap_or(0)
        } else {
            ResponseEncoder::encode_nack(op, &[], &mut status_buf).unwrap_or(0)
        };
        send_reply(&status_buf[..n]).await?;
        return Ok(if accepted {
            CommandOutcome::Close
        } else {
            CommandOutcome::SingleReply { len: n }
        });
    }
    if frame.len() == 2 && cmd_lo == wire::CMD_REBOOT {
        let n = ResponseEncoder::encode_ack(op, &[], &mut status_buf).unwrap_or(0);
        let _ = send_reply(&status_buf[..n]).await;
        return Ok(CommandOutcome::CommittedReboot(RebootObligation::new(
            RebootReason::ExplicitCommand,
        )));
    }

    Ok(CommandOutcome::Unhandled)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use od_proto::identity::{ManufacturerData, MsdFormat};

    #[test]
    fn encode_msd_reply_round_trips_with_od_proto_decoder() {
        let telemetry = MsdTelemetry {
            battery_mv: 3850,
            temperature_half_c: 47,
            button_data: 0x05,
            extra_dynamic_data: [0x11; MSD_EXTRA_DYNAMIC_LEN],
            loop_counter: 9,
            reboot_flag: true,
        };
        let payload = build_msd_payload_from(telemetry);
        let mut reply = [0u8; 4 + MSD_PAYLOAD_LEN];
        let len = encode_msd_reply(&payload, &mut reply).expect("encode_msd_reply");
        assert_eq!(len, 18);
        assert_eq!(reply[0], wire::RESP_ACK as u8);
        assert_eq!(reply[1], wire::CMD_READ_MSD as u8);

        let decoded = ManufacturerData::decode_read_msd(&reply[..len]).expect("decode_read_msd");
        assert_eq!(decoded.battery_mv, 3850);
        assert_eq!(decoded.temperature_half_c, 47);
        assert_eq!(decoded.loop_counter, 9);
        match decoded.format {
            MsdFormat::V1 {
                dynamic_data,
                flags,
            } => {
                assert_eq!(dynamic_data[0], 0x05);
                assert_eq!(dynamic_data[1..], [0x11; MSD_EXTRA_DYNAMIC_LEN]);
                assert!(flags.reboot_flag());
            }
            other => panic!("unexpected format: {other:?}"),
        }
    }

    #[test]
    fn board_crypto_delegates_claim_window_methods() {
        use crate::security::{BoardClaimWindow, ClaimWindow};
        use core::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Mutex;

        static WIN: Mutex<ClaimWindow> = Mutex::new(ClaimWindow::new());
        static NOW: AtomicU32 = AtomicU32::new(10);
        fn with_win(f: &mut dyn FnMut(&ClaimWindow)) {
            let g = WIN.lock().expect("lock");
            f(&g);
        }
        fn now() -> u32 {
            NOW.load(Ordering::Relaxed)
        }
        static HANDLE: BoardClaimWindow = BoardClaimWindow::new(with_win, now);

        struct DummyCrypto;
        impl BoardCrypto for DummyCrypto {
            fn aes_engine(&self) -> &dyn BlockCipher128 {
                NoopBoardCrypto.aes_engine()
            }
            fn p256_engine(&self) -> &dyn P256Provider {
                NoopBoardCrypto.p256_engine()
            }
            fn claim_window(&self) -> Option<&BoardClaimWindow> {
                Some(&HANDLE)
            }
        }

        let mut crypto = DummyCrypto;
        assert!(!crypto.sec2_claim_mode());
        assert_eq!(crypto.sec2_claim_window_s(), 0);
        assert_eq!(crypto.sec2_claim_generation(), None);

        let g = HANDLE.open_for(60).expect("open 60s");
        assert!(crypto.sec2_claim_mode());
        assert_eq!(crypto.sec2_claim_window_s(), 60);
        assert_eq!(crypto.sec2_claim_generation(), Some(g));

        let tok = crypto.try_reserve_sec2_claim(g).expect("reserve");
        assert_eq!(crypto.try_reserve_sec2_claim(g), None);
        crypto.release_sec2_claim_reservation(tok);
        let tok2 = crypto.try_reserve_sec2_claim(g).expect("re-reserve");
        crypto.consume_sec2_claim_reservation(tok2);
        assert!(!crypto.sec2_claim_mode());
        assert_eq!(crypto.sec2_claim_window_s(), 0);
    }

    #[test]
    fn transfer_timings_rate_and_display_formatting() {
        let mut t = TransferTimings {
            transport: TransferTransport::Ble,
            completed: true,
            frames_rx: 20,
            bytes_rx: 4800,
            transfer_us: 200_000,
            begin_frame_us: 1000,
            refresh_us: 500_000,
            total_us: 701_000,
            tx_phy: 2,
            rx_phy: 2,
            ..Default::default()
        };
        t.record_pkt_to_spi(100);
        t.record_pkt_to_spi(300);
        assert_eq!(t.rate_bps(), 24_000);
        let s = std::format!("{t}");
        assert!(s.contains("xfer tx=ble ok=true"));
        assert!(s.contains("rate=24000B/s"));
        assert!(s.contains("pkt2spi=100/200/300us"));

        t.transfer_us = 0;
        assert_eq!(t.rate_bps(), 0);

        // Large payload (> 4294 B) exercises restoring division slow path.
        t.bytes_rx = 480_000;
        t.transfer_us = 3_750_000;
        assert_eq!(t.rate_bps(), 128_000);

        // Saturates cleanly when rate exceeds u32::MAX.
        t.bytes_rx = 10_000;
        t.transfer_us = 1;
        assert_eq!(t.rate_bps(), u32::MAX);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_transfer_timings_rate_bps_exact_cross_mult() {
        // Bounded symbolic domain covering all 4 regimes (zero, fast 32-bit path
        // `<= 4294 B`, 32-step restoring-div path `> 4294 B`, and `u32::MAX` saturation)
        // so CBMC verifies exact cross-multiplication in < 3 s.
        let b: u8 = kani::any();
        kani::assume(b < 16);
        let bytes_rx = u32::from(b) * 1_000;
        let u: u8 = kani::any();
        kani::assume(u < 16);
        let transfer_us = match u {
            0 => 0,
            1 => 1,
            _ => u32::from(u) * 50_000,
        };
        let t = TransferTimings {
            bytes_rx,
            transfer_us,
            ..TransferTimings::default()
        };
        let rate = t.rate_bps();

        if transfer_us == 0 {
            assert!(rate == 0);
            kani::cover!(true, "zero_transfer_us");
            return;
        }

        let num = u64::from(bytes_rx) * 1_000_000;
        let den = u64::from(transfer_us);
        if (num >> 32) >= den {
            assert!(rate == u32::MAX);
            kani::cover!(true, "saturated_u32_max");
        } else {
            let q = u64::from(rate);
            assert!(q * den <= num);
            assert!(num < (q + 1) * den);
            kani::cover!(num <= u64::from(u32::MAX), "fast_32bit_path");
            kani::cover!(num > u64::from(u32::MAX), "restoring_32bit_path");
        }
    }
}
