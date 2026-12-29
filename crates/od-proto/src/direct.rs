//! Direct (`0x0070`–`0x0072`) and 1-bpp partial (`0x0076`) fallback transfers.

use core::num::{NonZeroU16, NonZeroU32};

use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireWriter;

const OPCODE_LEN: usize = size_of::<u16>();
const COMPRESSED_START_PREFIX_LEN: usize = size_of::<u32>();
const PARTIAL_START_PREFIX_LEN: usize =
    size_of::<u8>() + 2 * size_of::<u32>() + 4 * size_of::<u16>();
const DRIVE_START_BASE_LEN: usize = 5;
const DRIVE_START_ETAG_LEN: usize = size_of::<u32>();
const DRIVE_START_RECT_LEN: usize = 4 * size_of::<u16>();
const DRIVE_START_COMPRESSED_LEN: usize = size_of::<u32>();
const MAX_START_ENCRYPTED: usize = 154;
const LEGACY_COMPRESSION_REFUSAL: [u8; 2] = [0xff, 0xff];
// Pinned protocol header CMD_DIRECT_WRITE_DATA payload ceilings.
// Plaintext direct data fits any framed LAN/TCP payload (`OD_LAN_MAX_PAYLOAD - 2 = 4092`);
// BLE routes clamp further to their negotiated GATT `max_payload`.
const MAX_DIRECT_DATA_UNENCRYPTED: usize = (wire::OD_LAN_MAX_PAYLOAD as usize) - OPCODE_LEN;
const MAX_DIRECT_DATA_ENCRYPTED: usize = 154;
pub const PARTIAL_PIXEL_ALIGNMENT: u16 = 8;
/// `CMD_PARTIAL_WRITE_START` (`0x0076`) flag bit 0: payload stream is zlib-compressed
/// (`OD_PARTIAL_FLAG_COMPRESSED` / `OD_PARTIAL_ALLOWED_FLAGS` in `od_xfer_partial.c`).
pub const PARTIAL_FLAG_COMPRESSED: u8 = 0x01;
pub(crate) const PARTIAL_ALLOWED_FLAGS: u8 = PARTIAL_FLAG_COMPRESSED;

pub(crate) const fn partial_flags_valid(flags: u8) -> bool {
    (flags & !PARTIAL_ALLOWED_FLAGS) == 0
}

/// Device capabilities used to route an image transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferCapabilities {
    pub supports_pipe: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub is_1bpp: bool,
}

/// Selected transfer path for an image update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferRoute {
    Pipe,
    DirectCompressed,
    DirectUncompressed,
    Partial1bpp,
}

/// Security envelope used by the transport for direct DATA frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectSecurity {
    Plaintext,
    Encrypted,
}

impl DirectSecurity {
    pub const fn max_start_payload(self) -> usize {
        match self {
            Self::Plaintext => wire::CONFIG_CHUNK_SIZE as usize,
            Self::Encrypted => MAX_START_ENCRYPTED,
        }
    }

    pub const fn max_data_payload(self) -> usize {
        match self {
            Self::Plaintext => MAX_DIRECT_DATA_UNENCRYPTED,
            Self::Encrypted => MAX_DIRECT_DATA_ENCRYPTED,
        }
    }
}

/// Selects the transfer route from device capabilities and update kind.
pub const fn select_transfer_route(
    caps: &TransferCapabilities,
    want_partial: bool,
) -> TransferRoute {
    if caps.supports_pipe {
        TransferRoute::Pipe
    } else if want_partial && caps.supports_partial && caps.is_1bpp {
        TransferRoute::Partial1bpp
    } else if caps.supports_compression {
        TransferRoute::DirectCompressed
    } else {
        TransferRoute::DirectUncompressed
    }
}

/// Refresh mode encoded in `CMD_DIRECT_WRITE_END` (`0x0072`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DirectRefreshMode {
    Full = 0,
    Fast = 1,
    Partial = 2,
}

/// Parameters for `CMD_PARTIAL_WRITE_START` (`0x0076`, all fields big-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialStartConfig {
    pub flags: u8,
    pub old_etag: u32,
    pub new_etag: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub is_1bpp: bool,
}

/// `CMD_DRIVE_WRITE_START` (`0x0085`) flag bit 2 (`INLINE_LUT`): per-update
/// host-built inline waveform table prefix (`reserved` LE byte length).
pub const DRIVE_WRITE_FLAG_INLINE_LUT: u8 = 0x04;

/// Single authoritative 4-quadrant preflight for `CMD_DRIVE_WRITE_START` (`0x0085`)
/// `INLINE_LUT` (`0x04`) and `reserved` (`inline_len`) wire fields, matching upstream
/// `Firmware_Unified/shared/core/od_cmd_drive.c`:
/// - `INLINE_LUT && reserved == 0` -> `Some(OD_ERR_DRIVE_BAD_ARGS)`
/// - `INLINE_LUT && reserved != 0` -> `Some(OD_ERR_DRIVE_UNSUPPORTED)`
/// - `!INLINE_LUT && reserved != 0` -> `Some(OD_ERR_DRIVE_BAD_ARGS)`
/// - `!INLINE_LUT && reserved == 0` -> `None`
pub const fn preflight_inline_lut_flags(flags: u8, reserved: u16) -> Option<u32> {
    if (flags & DRIVE_WRITE_FLAG_INLINE_LUT) != 0 {
        if reserved == 0 {
            Some(wire::OD_ERR_DRIVE_BAD_ARGS)
        } else {
            Some(wire::OD_ERR_DRIVE_UNSUPPORTED)
        }
    } else if reserved != 0 {
        Some(wire::OD_ERR_DRIVE_BAD_ARGS)
    } else {
        None
    }
}

/// Unforgeable proof that a peer's nonzero baseline ETag claim matched the
/// authoritative [`DisplayedBaselineState::Known`] identity (`OD-203` `R03`).
///
/// The private field prevents callers outside `od-proto` from forging a witness:
///
/// ```compile_fail
/// use core::num::NonZeroU32;
/// use od_proto::direct::VerifiedBaselineClaim;
///
/// let _forged = VerifiedBaselineClaim {
///     matched_etag: NonZeroU32::new(1).unwrap(),
/// };
/// ```
///
/// Compiling twin (minted exclusively via [`DisplayedBaselineState::verify_claim`]):
///
/// ```
/// use core::num::NonZeroU32;
/// use od_proto::direct::DisplayedBaselineState;
///
/// let etag = NonZeroU32::new(0x1234_5678).unwrap();
/// let state = DisplayedBaselineState::Known(etag);
/// let verified = state.verify_claim(etag).expect("matching claim");
/// assert_eq!(verified.etag(), etag);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedBaselineClaim {
    matched_etag: NonZeroU32,
}

impl VerifiedBaselineClaim {
    pub const fn etag(self) -> NonZeroU32 {
        self.matched_etag
    }
}

/// Authoritative displayed-image baseline lifecycle (`OD-203` `R02`).
///
/// Replaces universal `committed_etag` retention across failures/aborts with
/// conservative physical-panel invalidation:
/// - Side-effect-free preflight NACKs keep `Known(E)`.
/// - Admitting any potentially destructive `START` immediately transitions to `Updating`.
/// - Confirmed refresh completion transitions `Updating -> Known(E')` (or `Unknown` if `None`).
/// - Refresh failure, timeout, abort, or disconnect transitions `Updating -> Unknown`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayedBaselineState {
    #[default]
    Unknown,
    Known(NonZeroU32),
    Updating,
}

impl DisplayedBaselineState {
    pub const fn from_option(etag: Option<u32>) -> Self {
        match etag {
            Some(v) => match NonZeroU32::new(v) {
                Some(nz) => Self::Known(nz),
                None => Self::Unknown,
            },
            None => Self::Unknown,
        }
    }

    pub const fn known_etag(self) -> Option<NonZeroU32> {
        match self {
            Self::Known(e) => Some(e),
            Self::Unknown | Self::Updating => None,
        }
    }

    pub const fn known_u32(self) -> Option<u32> {
        match self {
            Self::Known(e) => Some(e.get()),
            Self::Unknown | Self::Updating => None,
        }
    }

    pub const fn verify_claim(self, claim: NonZeroU32) -> Option<VerifiedBaselineClaim> {
        match self {
            Self::Known(current) if current.get() == claim.get() => Some(VerifiedBaselineClaim {
                matched_etag: claim,
            }),
            Self::Known(_) | Self::Unknown | Self::Updating => None,
        }
    }

    /// Transition to `Updating` when a potentially destructive `START` is admitted.
    pub fn begin_update(&mut self) {
        *self = Self::Updating;
    }

    /// Commit a confirmed refresh outcome (`Updating -> Known(E') | Unknown`).
    pub fn commit_refresh(&mut self, new_etag: Option<NonZeroU32>) {
        *self = match new_etag {
            Some(e) => Self::Known(e),
            None => Self::Unknown,
        };
    }

    /// Invalidate an in-flight update on failure, timeout, abort, or disconnect.
    /// Leaves an already-confirmed `Known(E)` untouched (e.g., idle `reset()` after `Complete`).
    pub fn fail_or_abort(&mut self) {
        if matches!(*self, Self::Updating) {
            *self = Self::Unknown;
        }
    }
}

/// Validated `0x0085` target region (`OD-203` `R03`).
///
/// Makes unclaimed or zero-ETag rectangles unrepresentable after header validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveRegion {
    Full {
        prior_claim: Option<NonZeroU32>,
    },
    Rectangle {
        prior_claim: NonZeroU32,
        rect: PartialRect,
    },
}

/// Typed `0x0085` payload encoding (`OD-203` `R15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveEncoding {
    Raw,
    Zlib { uncompressed_size: NonZeroU32 },
}

/// Typed `0x0085` waveform source (`OD-203` `R15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveformSource {
    Configured,
    Inline { length: NonZeroU16 },
}

/// Typed `0x0085` delivery transport (`OD-203` `R15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveDelivery {
    Direct,
    Pipelined,
}

/// Single typed `CMD_DRIVE_WRITE_START` (`0x0085`) request & checked wire codec (`OD-203` `R15`).
///
/// Terminates raw `flags: u8` construction and eliminates duplicate `0x0085`
/// serialization across Direct and Pipe senders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveRequest {
    pub mode: u8,
    pub refresh: DirectRefreshMode,
    pub region: DriveRegion,
    pub encoding: DriveEncoding,
    pub delivery: DriveDelivery,
    pub waveform: WaveformSource,
}

impl DriveRequest {
    /// Converts a wire [`DriveStartConfig`] into a validated [`DriveRequest`],
    /// enforcing `expect_pipelined`, nonzero `RECT` claims (`R03`), `RECT + PIPELINED`
    /// prohibition (`R08`), and `INLINE_LUT` / reserved bits.
    pub const fn try_from_config(
        cfg: DriveStartConfig,
        expect_pipelined: bool,
    ) -> Result<Self, u8> {
        if let Err(code) = cfg.preflight_wire_flags(expect_pipelined) {
            return Err(code);
        }
        let region = match cfg.validated_region() {
            Ok(r) => r,
            Err(code) => return Err(code),
        };
        let encoding = match cfg.uncompressed_size {
            Some(sz) => match NonZeroU32::new(sz) {
                Some(nz) => DriveEncoding::Zlib {
                    uncompressed_size: nz,
                },
                None => return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8),
            },
            None => DriveEncoding::Raw,
        };
        let delivery = if expect_pipelined {
            DriveDelivery::Pipelined
        } else {
            DriveDelivery::Direct
        };
        Ok(Self {
            mode: cfg.mode,
            refresh: cfg.refresh,
            region,
            encoding,
            delivery,
            waveform: WaveformSource::Configured,
        })
    }

    /// Converts this typed [`DriveRequest`] into its canonical [`DriveStartConfig`],
    /// rejecting illegal `RECT + PIPELINED` (`R08`) and `Inline` LUT (`OD_ERR_DRIVE_UNSUPPORTED`).
    pub const fn to_config(self) -> Result<DriveStartConfig, u8> {
        if matches!(
            (self.region, self.delivery),
            (DriveRegion::Rectangle { .. }, DriveDelivery::Pipelined)
        ) {
            return Err(wire::OD_ERR_DRIVE_UNSUPPORTED as u8);
        }
        let mut flags = match self.delivery {
            DriveDelivery::Direct => 0u8,
            DriveDelivery::Pipelined => wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        };
        let (old_etag, rect) = match self.region {
            DriveRegion::Full { prior_claim } => {
                if let Some(claim) = prior_claim {
                    flags |= wire::DRIVE_WRITE_FLAG_ETAG as u8;
                    (Some(claim.get()), None)
                } else {
                    (None, None)
                }
            }
            DriveRegion::Rectangle { prior_claim, rect } => {
                flags |= (wire::DRIVE_WRITE_FLAG_ETAG | wire::DRIVE_WRITE_FLAG_RECT) as u8;
                (Some(prior_claim.get()), Some(rect))
            }
        };
        let uncompressed_size = match self.encoding {
            DriveEncoding::Raw => None,
            DriveEncoding::Zlib { uncompressed_size } => {
                flags |= wire::DRIVE_WRITE_FLAG_COMPRESSED as u8;
                Some(uncompressed_size.get())
            }
        };
        let reserved = match self.waveform {
            WaveformSource::Configured => 0u16,
            WaveformSource::Inline { length } => {
                flags |= DRIVE_WRITE_FLAG_INLINE_LUT;
                length.get()
            }
        };
        Ok(DriveStartConfig {
            mode: self.mode,
            refresh: self.refresh,
            flags,
            reserved,
            old_etag,
            rect,
            uncompressed_size,
        })
    }

    /// Single checked `0x0085` frame encoder shared by Direct and Pipe senders (`OD-203` `R15`).
    pub(crate) fn encode_frame(
        self,
        initial_data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, crate::wire::BufferTooShort> {
        let Ok(cfg) = self.to_config() else {
            return Err(crate::wire::BufferTooShort);
        };
        let needed = OPCODE_LEN
            .checked_add(cfg.header_len())
            .and_then(|n| n.checked_add(initial_data.len()))
            .ok_or(crate::wire::BufferTooShort)?;
        let slot = out.get_mut(..needed).ok_or(crate::wire::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DRIVE_WRITE_START as u16)?;
        w.u8(cfg.mode)?;
        w.u8(cfg.refresh as u8)?;
        w.u8(cfg.flags)?;
        w.u16_le(cfg.reserved)?;
        if let Some(old_etag) = cfg.old_etag {
            w.u32_be(old_etag)?;
        }
        if let Some(rect) = cfg.rect {
            w.u16_le(rect.x)?;
            w.u16_le(rect.y)?;
            w.u16_le(rect.w)?;
            w.u16_le(rect.h)?;
        }
        if let Some(size) = cfg.uncompressed_size {
            w.u32_le(size)?;
        }
        w.write(initial_data)?;
        Ok(needed)
    }
}

/// Parameters for `CMD_DRIVE_WRITE_START` (`0x0085`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveStartConfig {
    pub mode: u8,
    pub refresh: DirectRefreshMode,
    pub flags: u8,
    pub reserved: u16,
    pub old_etag: Option<u32>,
    pub rect: Option<PartialRect>,
    pub uncompressed_size: Option<u32>,
}

impl DriveStartConfig {
    /// Returns the fixed + optional header byte length (excluding the 2-byte opcode and `initial_data`).
    pub fn header_len(&self) -> usize {
        DRIVE_START_BASE_LEN
            + if self.old_etag.is_some() {
                DRIVE_START_ETAG_LEN
            } else {
                0
            }
            + if self.rect.is_some() {
                DRIVE_START_RECT_LEN
            } else {
                0
            }
            + if self.uncompressed_size.is_some() {
                DRIVE_START_COMPRESSED_LEN
            } else {
                0
            }
    }

    /// Validates rectangle baseline claim rules (`OD-203` `R03`):
    /// - `RECT` without `ETAG` (`G05`) -> `Err(OD_ERR_DRIVE_BAD_ARGS)`
    /// - `RECT` with `ETAG == 0` (`G06`) -> `Err(OD_ERR_DRIVE_BAD_ARGS)`
    pub const fn validated_region(&self) -> Result<DriveRegion, u8> {
        match self.rect {
            Some(rect) => {
                let Some(raw_etag) = self.old_etag else {
                    return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
                };
                let Some(prior_claim) = NonZeroU32::new(raw_etag) else {
                    return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
                };
                Ok(DriveRegion::Rectangle { prior_claim, rect })
            }
            None => {
                let prior_claim = match self.old_etag {
                    Some(v) => NonZeroU32::new(v),
                    None => None,
                };
                Ok(DriveRegion::Full { prior_claim })
            }
        }
    }

    /// Validates flag-bit consistency, nonzero uncompressed size, nonzero RECT claim (`R03`),
    /// and forbids `RECT + PIPELINED` (`R08`).
    pub fn is_valid(&self) -> bool {
        if (self.flags & (wire::DRIVE_WRITE_FLAG_RESERVED as u8)) != 0 {
            return false;
        }
        if self.uncompressed_size == Some(0) {
            return false;
        }
        let has_etag = (self.flags & (wire::DRIVE_WRITE_FLAG_ETAG as u8)) != 0;
        let has_rect = (self.flags & (wire::DRIVE_WRITE_FLAG_RECT as u8)) != 0;
        let has_comp = (self.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        let is_pipelined = (self.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8)) != 0;
        if self.old_etag.is_some() != has_etag
            || self.rect.is_some() != has_rect
            || self.uncompressed_size.is_some() != has_comp
        {
            return false;
        }
        if has_rect && is_pipelined {
            return false;
        }
        self.validated_region().is_ok()
    }

    /// Single authoritative preflight for `CMD_DRIVE_WRITE_START` (`0x0085`) wire flags,
    /// `reserved` (`inline_len`), nonzero `RECT` baseline claim (`R03`), and `RECT + PIPELINED`
    /// prohibition (`R08`), shared by `DirectReceiver`, `PipeReceiver`, and
    /// `od-device::drive_admission`.
    pub const fn preflight_wire_flags(&self, expect_pipelined: bool) -> Result<(), u8> {
        if (self.flags & (wire::DRIVE_WRITE_FLAG_RESERVED as u8)) != 0 {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if matches!(self.uncompressed_size, Some(0)) {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        let has_etag = (self.flags & (wire::DRIVE_WRITE_FLAG_ETAG as u8)) != 0;
        let has_rect = (self.flags & (wire::DRIVE_WRITE_FLAG_RECT as u8)) != 0;
        let has_comp = (self.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        if self.old_etag.is_some() != has_etag
            || self.rect.is_some() != has_rect
            || self.uncompressed_size.is_some() != has_comp
        {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if let Some(err) = preflight_inline_lut_flags(self.flags, self.reserved) {
            return Err(err as u8);
        }
        if self.validated_region().is_err() {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        let is_pipelined = (self.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8)) != 0;
        if has_rect && is_pipelined {
            return Err(wire::OD_ERR_DRIVE_UNSUPPORTED as u8);
        }
        if expect_pipelined && !is_pipelined {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if !expect_pipelined && is_pipelined {
            return Err(wire::OD_ERR_DRIVE_UNSUPPORTED as u8);
        }
        Ok(())
    }
}

/// Decoded `CMD_DRIVE_WRITE_START` (`0x0085`) acceptance payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveStartAck {
    pub mode: u8,
    pub passes: u8,
    pub temp_c: i8,
}

/// Validated `CMD_DRIVE_WRITE_START` (`0x0085`) acceptance witness (`OD-203` `R04`).
///
/// The private field prevents callers from bypassing [`validate_drive_acceptance`]:
///
/// ```compile_fail
/// use od_proto::direct::{AcceptedDriveMode, DriveStartAck};
///
/// let _forged = AcceptedDriveMode {
///     ack: DriveStartAck { mode: 1, passes: 1, temp_c: 20 },
/// };
/// ```
///
/// Compiling twin:
///
/// ```
/// use od_proto::direct::{validate_drive_acceptance, DriveStartAck};
///
/// let ack = DriveStartAck { mode: 1, passes: 1, temp_c: 20 };
/// let accepted = validate_drive_acceptance(1, 1, ack).expect("matching ack");
/// assert_eq!(accepted.mode(), 1);
/// assert_eq!(accepted.passes(), 1);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcceptedDriveMode {
    ack: DriveStartAck,
}

impl AcceptedDriveMode {
    pub const fn ack(self) -> DriveStartAck {
        self.ack
    }

    pub const fn mode(self) -> u8 {
        self.ack.mode
    }

    pub const fn passes(self) -> u8 {
        self.ack.passes
    }

    pub const fn temp_c(self) -> i8 {
        self.ack.temp_c
    }
}

/// Failure when firmware's `CMD_DRIVE_WRITE_START` (`0x0085`) ACK disagrees with the
/// host's planned drive mode or pass count (`OD-203` `R04`, `G15`/`G16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveAcceptanceMismatch {
    /// Firmware substituted a different drive mode (e.g. `DriveTempPolicy::Substitute`).
    ModeSubstituted {
        planned_mode: u8,
        accepted_mode: u8,
        accepted_passes: u8,
        temp_c: i8,
    },
    /// Firmware returned a pass count different from the planned payload geometry.
    PassCountMismatch {
        mode: u8,
        planned_passes: u8,
        accepted_passes: u8,
        temp_c: i8,
    },
}

/// Shared validator gating `AwaitDriveAcceptance -> SendingData` across both
/// Direct (`0x0085`) and Pipe (`0x0085` + `PIPELINED`) senders (`OD-203` `R04`).
pub const fn validate_drive_acceptance(
    planned_mode: u8,
    planned_passes: u8,
    ack: DriveStartAck,
) -> Result<AcceptedDriveMode, DriveAcceptanceMismatch> {
    if ack.mode != planned_mode {
        return Err(DriveAcceptanceMismatch::ModeSubstituted {
            planned_mode,
            accepted_mode: ack.mode,
            accepted_passes: ack.passes,
            temp_c: ack.temp_c,
        });
    }
    if ack.passes != planned_passes {
        return Err(DriveAcceptanceMismatch::PassCountMismatch {
            mode: ack.mode,
            planned_passes,
            accepted_passes: ack.passes,
            temp_c: ack.temp_c,
        });
    }
    Ok(AcceptedDriveMode { ack })
}

/// Scoped `0x0076` partial-write NACK codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialNack {
    EtagMismatch,
    RectOob,
    RectAlign,
    Flags,
    Stream,
    Unsupported,
    Other(u8),
}

impl PartialNack {
    pub const fn from_wire(code: u8) -> Self {
        match code as u32 {
            wire::OD_ERR_PARTIAL_ETAG_MISMATCH => Self::EtagMismatch,
            wire::OD_ERR_PARTIAL_RECT_OOB => Self::RectOob,
            wire::OD_ERR_PARTIAL_RECT_ALIGN => Self::RectAlign,
            wire::OD_ERR_PARTIAL_FLAGS => Self::Flags,
            wire::OD_ERR_PARTIAL_STREAM => Self::Stream,
            wire::OD_ERR_PARTIAL_UNSUPPORTED => Self::Unsupported,
            other => Self::Other(other as u8),
        }
    }

    pub const fn to_wire(self) -> u8 {
        match self {
            Self::EtagMismatch => wire::OD_ERR_PARTIAL_ETAG_MISMATCH as u8,
            Self::RectOob => wire::OD_ERR_PARTIAL_RECT_OOB as u8,
            Self::RectAlign => wire::OD_ERR_PARTIAL_RECT_ALIGN as u8,
            Self::Flags => wire::OD_ERR_PARTIAL_FLAGS as u8,
            Self::Stream => wire::OD_ERR_PARTIAL_STREAM as u8,
            Self::Unsupported => wire::OD_ERR_PARTIAL_UNSUPPORTED as u8,
            Self::Other(code) => code,
        }
    }
}

/// Events produced by `DirectTransfer::handle_frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectEvent {
    Started,
    DriveStartAccepted(DriveStartAck),
    CompressionRefused,
    DataAcked,
    EndAcked,
    Complete { new_etag: Option<u32> },
}

/// Errors returned by `DirectTransfer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectError {
    InvalidPartial,
    InvalidDriveArgs,
    InvalidSize,
    StartTooLarge,
    DataTooLarge,
    BufferTooShort,
    WrongPhase,
    Decode(DecodeError),
    StartRejected,
    PartialRejected(PartialNack),
    DriveRejected { err: u8, mode: u8 },
    DriveAcceptanceMismatch(DriveAcceptanceMismatch),
    DataFailed,
    EndIncomplete,
    RefreshTimeout,
    AuthRequired,
    IntegrityFailure,
    UnexpectedResponse,
}

#[derive(Clone, Copy)]
pub(crate) enum StartFormat {
    Bare,
    Compressed,
    Partial,
    Drive(usize),
}

pub(crate) struct StartLengths {
    pub payload: usize,
    pub frame: usize,
}

impl StartFormat {
    pub(crate) fn lengths(self, stream_len: usize) -> Result<StartLengths, DirectError> {
        let payload = match self {
            Self::Bare => 0,
            Self::Compressed => COMPRESSED_START_PREFIX_LEN
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
            Self::Partial => PARTIAL_START_PREFIX_LEN
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
            Self::Drive(header_len) => header_len
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
        };
        let frame = OPCODE_LEN
            .checked_add(payload)
            .ok_or(DirectError::StartTooLarge)?;
        Ok(StartLengths { payload, frame })
    }
}

#[cfg(test)]
mod start_length_tests {
    use super::{DirectError, StartFormat};

    #[test]
    fn overflowing_start_lengths_are_rejected() {
        for format in [StartFormat::Compressed, StartFormat::Partial] {
            assert!(matches!(
                format.lengths(usize::MAX),
                Err(DirectError::StartTooLarge)
            ));
        }
        const COMPRESSED_WIRE_PREFIX_BYTES: usize = 4;
        const PARTIAL_WIRE_PREFIX_BYTES: usize = 17;
        assert!(matches!(
            StartFormat::Compressed.lengths(usize::MAX - COMPRESSED_WIRE_PREFIX_BYTES),
            Err(DirectError::StartTooLarge)
        ));
        assert!(matches!(
            StartFormat::Partial.lengths(usize::MAX - PARTIAL_WIRE_PREFIX_BYTES),
            Err(DirectError::StartTooLarge)
        ));
    }
}

impl From<DecodeError> for DirectError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    WaitStart,
    Sending,
    WaitEnd,
    WaitRefresh,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartKind {
    Direct,
    Partial,
    Drive,
}

/// Stateful driver for `0x0070`–`0x0072` direct write, `0x0076` 1-bpp partial write,
/// and `0x0085` drive-mode write.
#[derive(Debug)]
pub struct DirectTransfer {
    phase: Phase,
    start_kind: StartKind,
    compressed_start: bool,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
}

impl DirectTransfer {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            start_kind: StartKind::Direct,
            compressed_start: false,
            pending_etag: None,
            committed_etag: None,
        }
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    /// Encodes `CMD_DIRECT_WRITE_START` (`0x0070`).
    ///
    /// When `uncompressed_size` is `Some(size)`, encodes `[0x00][0x70][size:4 LE][initial_zlib...]`.
    /// When `None`, encodes bare `[0x00][0x70]` (all uncompressed bytes follow via `0x0071`).
    pub fn start_direct(
        &mut self,
        uncompressed_size: Option<u32>,
        initial_zlib: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if uncompressed_size == Some(0) {
            return Err(DirectError::InvalidSize);
        }
        let format = if uncompressed_size.is_some() {
            StartFormat::Compressed
        } else {
            StartFormat::Bare
        };
        let lengths = format.lengths(initial_zlib.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = lengths.frame;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_START as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        if let Some(size) = uncompressed_size {
            w.u32_le(size).map_err(|_| DirectError::BufferTooShort)?;
            w.write(initial_zlib)
                .map_err(|_| DirectError::BufferTooShort)?;
        }
        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Direct;
        self.compressed_start = uncompressed_size.is_some();
        self.pending_etag = None;
        Ok(needed)
    }

    /// Encodes `CMD_DRIVE_WRITE_START` (`0x0085`) for Direct delivery (`PIPELINED` rejected).
    pub fn start_drive(
        &mut self,
        cfg: DriveStartConfig,
        initial_data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        let req =
            DriveRequest::try_from_config(cfg, false).map_err(|_| DirectError::InvalidDriveArgs)?;
        let lengths = StartFormat::Drive(cfg.header_len()).lengths(initial_data.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = req
            .encode_frame(initial_data, out)
            .map_err(|_| DirectError::BufferTooShort)?;

        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Drive;
        self.compressed_start = cfg.uncompressed_size.is_some();
        self.pending_etag = None;
        Ok(needed)
    }

    /// Encodes `CMD_PARTIAL_WRITE_START` (`0x0076`) with big-endian geometry and ETags.
    pub fn start_partial(
        &mut self,
        partial: PartialStartConfig,
        initial_stream: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if !partial.is_1bpp
            || !partial_flags_valid(partial.flags)
            || partial.old_etag == 0
            || partial.new_etag == 0
            || partial.w == 0
            || partial.h == 0
            || !partial.x.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT)
            || !partial.w.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT)
            || u32::from(partial.x) + u32::from(partial.w) > u32::from(u16::MAX)
            || u32::from(partial.y) + u32::from(partial.h) > u32::from(u16::MAX)
        {
            return Err(DirectError::InvalidPartial);
        }
        let lengths = StartFormat::Partial.lengths(initial_stream.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = lengths.frame;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_PARTIAL_WRITE_START as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(partial.flags)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u32_be(partial.old_etag)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u32_be(partial.new_etag)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.x)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.y)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.w)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.h)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.write(initial_stream)
            .map_err(|_| DirectError::BufferTooShort)?;

        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Partial;
        self.compressed_start = false;
        self.pending_etag = Some(partial.new_etag);
        Ok(needed)
    }

    /// Encodes `CMD_DIRECT_WRITE_DATA` (`0x0071`).
    pub fn encode_data(&self, chunk: &[u8], out: &mut [u8]) -> Result<usize, DirectError> {
        self.encode_data_with_security(chunk, DirectSecurity::Plaintext, out)
    }

    /// Encodes DATA while enforcing the pinned plaintext or encrypted payload limit.
    pub fn encode_data_with_security(
        &self,
        chunk: &[u8],
        security: DirectSecurity,
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        if chunk.is_empty() || chunk.len() > security.max_data_payload() {
            return Err(DirectError::DataTooLarge);
        }
        let needed = chunk
            .len()
            .checked_add(2)
            .ok_or(DirectError::BufferTooShort)?;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_DATA as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.write(chunk).map_err(|_| DirectError::BufferTooShort)?;
        Ok(needed)
    }

    /// Encodes `CMD_DIRECT_WRITE_END` (`0x0072`) with refresh mode and optional BE ETag.
    pub fn encode_end(
        &mut self,
        refresh: DirectRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        let needed = if new_etag.is_some() { 7 } else { 3 };
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_END as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(refresh as u8)
            .map_err(|_| DirectError::BufferTooShort)?;
        if let Some(etag) = new_etag {
            w.u32_be(etag).map_err(|_| DirectError::BufferTooShort)?;
        }
        if new_etag.is_some() {
            self.pending_etag = new_etag;
        }
        self.phase = Phase::WaitEnd;
        Ok(needed)
    }

    /// Encodes the protocol's bare two-byte END, which means full refresh.
    pub fn encode_bare_end(&mut self, out: &mut [u8]) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        let slot = out.get_mut(..2).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_END as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        self.phase = Phase::WaitEnd;
        Ok(2)
    }

    /// Processes an incoming plaintext response frame.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        match self.phase {
            Phase::WaitStart => self.handle_start_reply(frame),
            Phase::Sending => self.handle_data_reply(frame),
            Phase::WaitEnd => self.handle_end_reply(frame),
            Phase::WaitRefresh => self.handle_refresh_reply(frame),
            Phase::Idle | Phase::Complete | Phase::Failed => Err(DirectError::WrongPhase),
        }
    }

    fn handle_start_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        if self.start_kind == StartKind::Direct
            && self.compressed_start
            && frame == LEGACY_COMPRESSION_REFUSAL
        {
            self.phase = Phase::Failed;
            return Ok(DirectEvent::CompressionRefused);
        }
        let expected = match self.start_kind {
            StartKind::Direct => wire::CMD_DIRECT_WRITE_START as u16,
            StartKind::Partial => wire::CMD_PARTIAL_WRITE_START as u16,
            StartKind::Drive => wire::CMD_DRIVE_WRITE_START as u16,
        };
        let resp =
            ResponseDecoder::decode(wire::CommandOpcode(expected), SessionPhase::Reply, frame)?;
        match resp {
            Response::Ack { data, .. } => {
                if self.start_kind == StartKind::Drive {
                    if data.len() < 3 {
                        self.phase = Phase::Failed;
                        return Err(DirectError::UnexpectedResponse);
                    }
                    self.phase = Phase::Sending;
                    return Ok(DirectEvent::DriveStartAccepted(DriveStartAck {
                        mode: data[0],
                        passes: data[1],
                        temp_c: data[2] as i8,
                    }));
                }
                self.phase = Phase::Sending;
                Ok(DirectEvent::Started)
            }
            Response::IntegrityFailure { .. }
                if self.start_kind == StartKind::Direct && self.compressed_start =>
            {
                self.phase = Phase::Failed;
                Ok(DirectEvent::CompressionRefused)
            }
            Response::Nack { data, .. } => {
                self.phase = Phase::Failed;
                match self.start_kind {
                    StartKind::Partial => {
                        let code = data.first().copied().unwrap_or(0);
                        Err(DirectError::PartialRejected(PartialNack::from_wire(code)))
                    }
                    StartKind::Drive => {
                        let err = data.first().copied().unwrap_or(0);
                        let mode = data.get(1).copied().unwrap_or(0);
                        Err(DirectError::DriveRejected { err, mode })
                    }
                    StartKind::Direct if self.compressed_start => {
                        let reason = data.first().copied().unwrap_or(0);
                        if matches!(
                            u32::from(reason),
                            wire::OD_GATE_CLAIM_MODE
                                | wire::OD_ERR_NEEDS_MIGRATION
                                | wire::OD_ERR_PANEL_BUSY
                        ) {
                            Err(DirectError::StartRejected)
                        } else {
                            Ok(DirectEvent::CompressionRefused)
                        }
                    }
                    StartKind::Direct => Err(DirectError::StartRejected),
                }
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }

    fn handle_data_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_DATA as u16),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::Ack { .. } => Ok(DirectEvent::DataAcked),
            Response::Nack { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::DataFailed)
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => Err(DirectError::UnexpectedResponse),
        }
    }

    fn handle_end_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::Ack { .. } => {
                self.phase = Phase::WaitRefresh;
                Ok(DirectEvent::EndAcked)
            }
            Response::Nack { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::EndIncomplete)
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }

    fn handle_refresh_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
            SessionPhase::Refresh,
            frame,
        )?;
        match resp {
            Response::RefreshSuccess => {
                if let Some(etag) = self.pending_etag {
                    self.committed_etag = Some(etag);
                }
                self.phase = Phase::Complete;
                Ok(DirectEvent::Complete {
                    new_etag: self.committed_etag,
                })
            }
            Response::RefreshTimeout => {
                self.phase = Phase::Failed;
                Err(DirectError::RefreshTimeout)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }
}

impl Default for DirectTransfer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove the 4-quadrant `(INLINE_LUT, reserved)` + `RECT` claim (`R03`) +
    /// `RECT + PIPELINED` (`R08`) + `RESERVED_0xE0` preflight table on
    /// [`DriveStartConfig::preflight_wire_flags`].
    #[kani::proof]
    fn proof_drive_start_preflight_wire_flags_four_quadrant() {
        let flags: u8 = kani::any();
        let reserved: u16 = kani::any();
        let expect_pipelined: bool = kani::any();
        let etag_raw: u32 = kani::any();
        let has_comp = (flags & 0x01) != 0;
        let pipelined = (flags & 0x02) != 0;
        let inline_lut = (flags & 0x04) != 0;
        let has_etag = (flags & 0x08) != 0;
        let has_rect = (flags & 0x10) != 0;

        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Full,
            flags,
            reserved,
            old_etag: has_etag.then_some(etag_raw),
            rect: has_rect.then_some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 4,
            }),
            uncompressed_size: has_comp.then_some(16),
        };

        let res = cfg.preflight_wire_flags(expect_pipelined);
        let reserved_bits = (flags & 0xE0) != 0;
        let rect_missing_or_zero_etag = has_rect && (!has_etag || etag_raw == 0);

        let expected: Result<(), u8> = if reserved_bits {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if inline_lut && reserved == 0 {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if inline_lut && reserved != 0 {
            Err(0x05) // OD_ERR_DRIVE_UNSUPPORTED
        } else if !inline_lut && reserved != 0 {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if rect_missing_or_zero_etag {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS (R03: G05/G06)
        } else if has_rect && pipelined {
            Err(0x05) // OD_ERR_DRIVE_UNSUPPORTED (R08: G11)
        } else if expect_pipelined && !pipelined {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if !expect_pipelined && pipelined {
            Err(0x05) // OD_ERR_DRIVE_UNSUPPORTED
        } else {
            Ok(())
        };

        assert!(res == expected);
        kani::cover!(res.is_ok());
        kani::cover!(res == Err(0x01));
        kani::cover!(res == Err(0x05));
        kani::cover!(inline_lut && reserved == 0 && res == Err(0x01));
        kani::cover!(inline_lut && reserved != 0 && res == Err(0x05));
        kani::cover!(!inline_lut && reserved != 0 && res == Err(0x01));
        kani::cover!(
            has_rect
                && !has_etag
                && !reserved_bits
                && !inline_lut
                && reserved == 0
                && res == Err(0x01)
        );
        kani::cover!(
            has_rect
                && has_etag
                && etag_raw == 0
                && !reserved_bits
                && !inline_lut
                && reserved == 0
                && res == Err(0x01)
        );
        kani::cover!(
            has_rect
                && pipelined
                && has_etag
                && etag_raw != 0
                && !reserved_bits
                && !inline_lut
                && reserved == 0
                && res == Err(0x05)
        );
    }

    #[kani::proof]
    fn proof_validate_drive_acceptance_gates_mode_and_passes() {
        let planned_mode: u8 = kani::any();
        let planned_passes: u8 = kani::any();
        let ack = DriveStartAck {
            mode: kani::any(),
            passes: kani::any(),
            temp_c: kani::any(),
        };

        let res = validate_drive_acceptance(planned_mode, planned_passes, ack);
        if ack.mode != planned_mode {
            assert!(matches!(
                res,
                Err(DriveAcceptanceMismatch::ModeSubstituted { .. })
            ));
        } else if ack.passes != planned_passes {
            assert!(matches!(
                res,
                Err(DriveAcceptanceMismatch::PassCountMismatch { .. })
            ));
        } else {
            let Ok(accepted) = res else {
                panic!("matching mode and passes must be accepted");
            };
            assert!(accepted.mode() == planned_mode);
            assert!(accepted.passes() == planned_passes);
            assert!(accepted.temp_c() == ack.temp_c);
        }

        kani::cover!(res.is_ok());
        kani::cover!(matches!(
            res,
            Err(DriveAcceptanceMismatch::ModeSubstituted { .. })
        ));
        kani::cover!(matches!(
            res,
            Err(DriveAcceptanceMismatch::PassCountMismatch { .. })
        ));
    }
}
