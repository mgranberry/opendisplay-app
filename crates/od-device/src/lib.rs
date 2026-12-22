#![no_std]

//! Shared allocation-free device application core. Platform crates provide
//! controller bring-up, BLE event delivery, logging, interrupts and a display
//! configuration; this crate owns the application state for a Direct upload.

#[cfg(feature = "zlib-rs")]
extern crate alloc;

pub mod board_config;
pub mod boot_screen;
pub mod command_dispatch;
pub mod config;
pub mod control;
#[cfg(feature = "epd")]
pub mod epd;
#[cfg(feature = "epd")]
pub mod flex_epd;
pub mod generated;
pub mod lease;
pub mod ota;
pub mod power;
pub mod rtc_margin;
pub mod security;
pub mod storage;
pub mod wake_hooks;

use od_proto::direct::DirectRefreshMode;
use od_proto::direct_receiver::DirectInflater;
#[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
use od_proto::direct_receiver::NoInflater;
use od_proto::direct_receiver::{
    DirectReceiveError, DirectReceiveEvent, DirectReceivePhase, DirectReceiver,
    DirectReceiverConfig,
};
#[cfg(feature = "zlib-rs")]
use od_proto::direct_receiver::{InflateChunkResult, InflateError};
pub use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
#[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe::PipeRefreshMode;
pub use od_proto::pipe_receiver::PipeLimits;
use od_proto::pipe_receiver::{
    PipeReceiveError, PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
};
use od_proto::response::ResponseEncoder;

/// Current client command frames carry a zero-valued leading envelope byte.
/// This is the command envelope prefix, not the protocol major version.
const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0;

/// Device-specific display configuration injected by the board application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayConfiguration {
    pub width: u16,
    pub height: u16,
    /// DisplayConfig color scheme wire value.
    pub color_scheme: u8,
    pub supports_partial: bool,
}

/// Physical panel refresh waveform mode requested by `CMD_DIRECT_WRITE_END` or `CMD_PIPE_WRITE_END`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefreshMode {
    #[default]
    Full,
    Fast,
    Partial,
}

impl From<DirectRefreshMode> for RefreshMode {
    fn from(mode: DirectRefreshMode) -> Self {
        match mode {
            DirectRefreshMode::Full => Self::Full,
            DirectRefreshMode::Fast => Self::Fast,
            DirectRefreshMode::Partial => Self::Partial,
        }
    }
}

impl From<PipeRefreshMode> for RefreshMode {
    fn from(mode: PipeRefreshMode) -> Self {
        match mode {
            PipeRefreshMode::Full => Self::Full,
            PipeRefreshMode::Fast => Self::Fast,
            PipeRefreshMode::Partial => Self::Partial,
        }
    }
}

impl DisplayConfiguration {
    /// Select the boot screen display configuration: upgrade a `Mono` default
    /// to native `Gray4` when the panel's Flex config provides a `Gray4` mode,
    /// leaving all other color schemes unchanged.
    pub const fn for_boot_screen(self, has_gray4_mode: bool) -> Self {
        if self.color_scheme == wire::ColorScheme::Mono as u8 && has_gray4_mode {
            Self {
                color_scheme: wire::ColorScheme::Gray4 as u8,
                ..self
            }
        } else {
            self
        }
    }

    /// Expected packed frame length in bytes for the configured `width`, `height`, and `color_scheme`.
    pub fn frame_len(self) -> Option<usize> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let scheme = wire::ColorScheme::from_wire(u32::from(self.color_scheme))?;
        let (bits_per_cell, planes): (usize, usize) = match scheme {
            wire::ColorScheme::Mono => (1, 1),
            wire::ColorScheme::Bwr | wire::ColorScheme::Bwy | wire::ColorScheme::Gray4 => (1, 2),
            wire::ColorScheme::Bwry | wire::ColorScheme::Bwry16 => (2, 1),
            wire::ColorScheme::Bwgbry
            | wire::ColorScheme::BwgbrySplit
            | wire::ColorScheme::Gray16
            | wire::ColorScheme::SevenColor => (4, 1),
            wire::ColorScheme::Rgb565 => (16, 1),
            wire::ColorScheme::Rgb888 => (24, 1),
            wire::ColorScheme::Rgb16bpc => (48, 1),
        };
        let row_bytes = usize::from(self.width)
            .checked_mul(bits_per_cell)?
            .checked_add(7)?
            / 8;
        row_bytes
            .checked_mul(usize::from(self.height))?
            .checked_mul(planes)
    }

    /// Parses `DisplayConfig` (`0x20`) from a Flex config blob, falling back to
    /// `fallback` when the blob is invalid, omits the TLV, or specifies an
    /// unsupported/zero-dimension display.
    pub fn from_blob_or(blob: &[u8], fallback: Self) -> Self {
        DisplayProfile::from_blob(blob).map_or(fallback, |profile| profile.display)
    }
}

/// Keep identity and geometry together when accepting or rejecting a stored panel.
pub struct DisplayProfile {
    pub panel_ic_type: u16,
    pub display: DisplayConfiguration,
}

impl DisplayProfile {
    fn from_envelope(env: od_proto::config::FlexEnvelope<'_>) -> Option<Self> {
        let disp = env
            .tlvs()
            .get::<od_proto::generated::tlv_schema::DisplayConfig>()
            .ok()??;
        let display = DisplayConfiguration {
            width: disp.pixel_width(),
            height: disp.pixel_height(),
            color_scheme: disp.color_scheme(),
            supports_partial: matches!(
                wire::PartialUpdateSupport::from_wire(u32::from(disp.partial_update_support())),
                Some(wire::PartialUpdateSupport::Supported | wire::PartialUpdateSupport::FullFrame)
            ),
        };
        display.frame_len()?;
        Some(Self {
            panel_ic_type: disp.panel_ic_type(),
            display,
        })
    }

    pub fn from_blob(blob: &[u8]) -> Option<Self> {
        let env = od_proto::config::FlexEnvelope::parse(blob).ok()?;
        Self::from_envelope(env)
    }

    /// Strict validation gate for `CMD_CONFIG_WRITE` commits (`OD-97`):
    /// requires valid outer FlexTLV framing/CRC + packet multiplicity (`FlexEnvelope::parse_validated`),
    /// a usable display geometry/color scheme (excluding retired `BwgbrySplit` and mode-only `Bwry16`),
    /// and a packed frame size within the board's `max_frame_bytes` capacity.
    pub fn validate_for_commit(blob: &[u8], max_frame_bytes: usize) -> Option<Self> {
        let env = od_proto::config::FlexEnvelope::parse_validated(blob).ok()?;
        let profile = Self::from_envelope(env)?;
        let scheme = wire::ColorScheme::from_wire(u32::from(profile.display.color_scheme))?;
        if matches!(
            scheme,
            wire::ColorScheme::BwgbrySplit | wire::ColorScheme::Bwry16
        ) {
            return None;
        }
        let frame_len = profile.display.frame_len()?;
        if frame_len > max_frame_bytes {
            return None;
        }
        Some(profile)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    UnsupportedDisplay,
    FrameTooLarge,
    PacketTooLarge,
    InvalidRequest,
    ConnectionCapacity,
    GenerationExhausted,
    RetiredConnection,
}

/// Maximum byte length of a synchronous device-to-host reply frame
/// (Pipe `START_ACK` = 10 B, Pipe `SACK` = 11 B).
pub const MAX_DEVICE_REPLY_LEN: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceReply {
    response: [u8; MAX_DEVICE_REPLY_LEN],
    response_len: u8,
    pub begin_frame_pending: bool,
    pub refresh_pending: bool,
    pub refresh_mode: RefreshMode,
    pub partial_rect: Option<PartialRect>,
    pub abort_pending: bool,
    pub image_complete: bool,
    /// Offset of accepted DATA within the packed frame.
    pub data_offset: Option<usize>,
    pub pipe_ooo: bool,
    pub pipe_dup: bool,
    pub drive_mode: Option<u8>,
    pub active_display: Option<DisplayConfiguration>,
    /// When `true`, a 1-plane `CMD_DRIVE_WRITE_START` (`0x0085`) was accepted for a
    /// 2-plane differential partial bytecode (`0x26` OLD + `0x24` NEW); the sink skips
    /// `0x26` OLD and writes the single incoming plane into `0x24` NEW.
    pub skip_old_plane: bool,
}

impl DeviceReply {
    pub fn from_slice(
        bytes: &[u8],
        refresh_pending: bool,
        image_complete: bool,
        data_offset: Option<usize>,
    ) -> Result<Self, DeviceError> {
        Self::with_lifecycle(
            bytes,
            false,
            refresh_pending,
            false,
            image_complete,
            data_offset,
        )
    }

    pub fn with_lifecycle(
        bytes: &[u8],
        begin_frame_pending: bool,
        refresh_pending: bool,
        abort_pending: bool,
        image_complete: bool,
        data_offset: Option<usize>,
    ) -> Result<Self, DeviceError> {
        if bytes.len() > MAX_DEVICE_REPLY_LEN {
            return Err(DeviceError::InvalidRequest);
        }
        let mut response = [0u8; MAX_DEVICE_REPLY_LEN];
        response[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            response,
            response_len: bytes.len() as u8,
            begin_frame_pending,
            refresh_pending,
            refresh_mode: RefreshMode::Full,
            partial_rect: None,
            abort_pending,
            image_complete,
            data_offset,
            pipe_ooo: false,
            pipe_dup: false,
            drive_mode: None,
            active_display: None,
            skip_old_plane: false,
        })
    }

    pub fn response(&self) -> &[u8] {
        &self.response[..usize::from(self.response_len)]
    }

    pub fn is_ack(&self) -> bool {
        self.response().first() == Some(&(wire::RESP_ACK as u8))
    }
}

/// Receives accepted packed DATA in wire order, in bounded transport chunks.
/// Chunk boundaries can cross scanlines, controller parts, or plane boundaries.
/// The demo logs bytes. A hardware sink needs fallible, backpressured begin,
/// write, commit and abort operations with panel-specific addressing.
pub trait DeviceLogger: Clone {
    fn image_chunk(&mut self, offset: usize, packed: &[u8], display: DisplayConfiguration);
    fn image_complete(&mut self, display: DisplayConfiguration);
}

/// Fallible async display sink owned by the device application.
#[allow(async_fn_in_trait)]
pub trait DisplaySink {
    type Error;

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error>;
    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error>;
    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error>;
    async fn abort(&mut self);
    fn select_drive_mode(&mut self, _mode: Option<u8>) {}
    /// Hint that a 1-plane `0x0085` write targets a 2-plane partial bytecode (skip `0x26` OLD).
    fn set_skip_old_plane(&mut self, _skip: bool) {}
    /// Synchronous pre-flight validation before `begin_frame` so transports can
    /// ACK `START` immediately and overlap hardware panel wake with BLE RX.
    fn validate_begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Optional power-rail preheat invoked before ACKing `START` so rail settle
    /// finishes before the host starts its pipe retransmit timer, while the
    /// subsequent `begin_frame` reset+init still overlaps with incoming BLE RX.
    async fn preheat(&mut self) {}
    /// Keep the display rail awake across consecutive frames (e.g., multi-frame boot
    /// animation) so `refresh()` skips sleep and rail power-off until cleared.
    fn set_keep_awake(&mut self, _keep_awake: bool) {}
    /// Update the live panel temperature (°C) used by temperature-substituted
    /// Flex drive sequences (`DriveSeqEscape::Subst`).
    fn set_temperature_c(&mut self, _temp_c: i8) {}
    /// Validate that a candidate persisted config blob contains an executable
    /// default full-refresh drive mode for this sink's board capabilities
    /// (LUTs, stage capacity, CS count) without touching hardware.
    fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
        true
    }
}

/// Adapter wrapping a [`DeviceLogger`] as an infallible [`DisplaySink`].
#[derive(Clone, Copy)]
pub struct LoggingSink<L> {
    logger: L,
    display: Option<DisplayConfiguration>,
}

impl<L> LoggingSink<L> {
    pub const fn new(logger: L) -> Self {
        Self {
            logger,
            display: None,
        }
    }
}

impl<L: DeviceLogger> DisplaySink for LoggingSink<L> {
    type Error = core::convert::Infallible;

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.display = Some(display);
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        if let Some(display) = self.display {
            self.logger.image_chunk(offset, packed, display);
        }
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        if let Some(display) = self.display {
            self.logger.image_complete(display);
        }
        Ok(())
    }

    async fn abort(&mut self) {}
}

/// Maximum owned packet scratch allowed by the BLE frame format.
pub const MAX_DEVICE_PACKET_LEN: usize = wire::OD_BLE_MAX_FRAME as usize;

/// An owned bounded request packet. Passing this by value into a client future
/// detaches it from the transport event buffer; dropping that future releases
/// the packet storage with the rest of the client task.
pub struct DevicePacket {
    bytes: [u8; MAX_DEVICE_PACKET_LEN],
    len: usize,
}

impl DevicePacket {
    pub fn copy_from(packet: &[u8]) -> Result<Self, DeviceError> {
        if packet.len() > MAX_DEVICE_PACKET_LEN {
            return Err(DeviceError::PacketTooLarge);
        }
        let mut owned = Self {
            bytes: [0; MAX_DEVICE_PACKET_LEN],
            len: packet.len(),
        };
        owned.bytes[..packet.len()].copy_from_slice(packet);
        Ok(owned)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Async handoff from a transport event to one client's protocol state.
/// Implementations and their future are statically dispatched, allocation-free,
/// and may yield while performing protocol work. The future is local-executor
/// friendly and intentionally does not require `Send`.
#[allow(async_fn_in_trait)]
pub trait DeviceProtocol {
    type Error;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error>;
}

impl<const CAPACITY: usize> DeviceProtocol for DeviceCore<CAPACITY> {
    type Error = DeviceError;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error> {
        self.on_request(packet.as_slice())
    }
}

#[cfg(feature = "zlib-rs")]
#[derive(Default)]
struct ZlibRsInflater {
    state: Option<alloc::boxed::Box<zlib_rs::Inflate>>,
    expected: u32,
    emitted: u32,
    stream_end: bool,
}

#[cfg(feature = "zlib-rs")]
impl DirectInflater for ZlibRsInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.state = Some(alloc::boxed::Box::new(zlib_rs::Inflate::new(true, 15)));
        self.expected = expected_uncompressed;
        self.emitted = 0;
        self.stream_end = false;
        Ok(())
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if self.stream_end {
            return if compressed.is_empty() {
                Ok(0)
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        let mut input = compressed;
        let mut produced = 0u32;
        let mut out = [0u8; 256];
        loop {
            let before_in = inflater.total_in();
            let before_out = inflater.total_out();
            let status = inflater
                .decompress(input, &mut out, zlib_rs::InflateFlush::NoFlush)
                .map_err(|_| InflateError::CorruptStream)?;
            let consumed = (inflater.total_in() - before_in) as usize;
            let written = (inflater.total_out() - before_out) as usize;
            input = &input[consumed..];
            if written > 0 {
                let written_u32 =
                    u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
                let next_emitted = self
                    .emitted
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                if next_emitted > self.expected {
                    return Err(InflateError::OutputOverflow);
                }
                self.emitted = next_emitted;
                produced = produced
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                on_chunk(&out[..written])?;
            }
            if status == zlib_rs::Status::StreamEnd {
                self.stream_end = true;
                if !input.is_empty() {
                    return Err(InflateError::CorruptStream);
                }
                break;
            }
            if input.is_empty() && written < out.len() {
                break;
            }
            if consumed == 0 && written == 0 {
                break;
            }
        }
        Ok(produced)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if out.is_empty() {
            return Err(InflateError::OutputOverflow);
        }
        if self.stream_end {
            return if compressed.is_empty() {
                Ok(InflateChunkResult {
                    consumed: 0,
                    produced: 0,
                })
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        if compressed.is_empty() {
            return Ok(InflateChunkResult {
                consumed: 0,
                produced: 0,
            });
        }
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(compressed, out, zlib_rs::InflateFlush::NoFlush)
            .map_err(|_| InflateError::CorruptStream)?;
        let consumed = (inflater.total_in() - before_in) as usize;
        let produced = (inflater.total_out() - before_out) as usize;
        if produced > 0 {
            let written_u32 = u32::try_from(produced).map_err(|_| InflateError::OutputOverflow)?;
            let next_emitted = self
                .emitted
                .checked_add(written_u32)
                .ok_or(InflateError::OutputOverflow)?;
            if next_emitted > self.expected {
                return Err(InflateError::OutputOverflow);
            }
            self.emitted = next_emitted;
        }
        if status == zlib_rs::Status::StreamEnd {
            self.stream_end = true;
            if consumed < compressed.len() {
                return Err(InflateError::CorruptStream);
            }
        }
        Ok(InflateChunkResult { consumed, produced })
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        let mut produced = 0u32;
        if !self.stream_end {
            let mut out = [0u8; 256];
            loop {
                let before_out = inflater.total_out();
                let status = inflater
                    .decompress(&[], &mut out, zlib_rs::InflateFlush::Finish)
                    .map_err(|_| InflateError::CorruptStream)?;
                let written = (inflater.total_out() - before_out) as usize;
                if written > 0 {
                    let written_u32 =
                        u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
                    let next_emitted = self
                        .emitted
                        .checked_add(written_u32)
                        .ok_or(InflateError::OutputOverflow)?;
                    if next_emitted > self.expected {
                        return Err(InflateError::OutputOverflow);
                    }
                    self.emitted = next_emitted;
                    produced = produced
                        .checked_add(written_u32)
                        .ok_or(InflateError::OutputOverflow)?;
                    on_chunk(&out[..written])?;
                }
                if status == zlib_rs::Status::StreamEnd {
                    self.stream_end = true;
                    break;
                }
                if written == 0 {
                    return Err(InflateError::CorruptStream);
                }
            }
        }
        if !self.stream_end || self.emitted != self.expected {
            return Err(InflateError::CorruptStream);
        }
        Ok(produced)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if self.stream_end {
            return if self.emitted == self.expected {
                Ok(0)
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        if out.is_empty() {
            return Err(InflateError::OutputOverflow);
        }
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(&[], out, zlib_rs::InflateFlush::Finish)
            .map_err(|_| InflateError::CorruptStream)?;
        let written = (inflater.total_out() - before_out) as usize;
        if written > 0 {
            let written_u32 = u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
            let next_emitted = self
                .emitted
                .checked_add(written_u32)
                .ok_or(InflateError::OutputOverflow)?;
            if next_emitted > self.expected {
                return Err(InflateError::OutputOverflow);
            }
            self.emitted = next_emitted;
        }
        if status == zlib_rs::Status::StreamEnd {
            self.stream_end = true;
            if written == 0 && self.emitted != self.expected {
                return Err(InflateError::CorruptStream);
            }
        } else if written == 0 {
            return Err(InflateError::CorruptStream);
        }
        Ok(written)
    }

    fn reset(&mut self) {
        self.state = None;
        self.expected = 0;
        self.emitted = 0;
        self.stream_end = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveProtocol {
    None,
    Direct,
    Pipe,
}

/// Matches `trouble-host`'s `default-packet-pool-size-32` (`32 x 251 B` = ~8 KiB).
const BLE_PACKET_POOL_SIZE: u8 = 32;
/// Reserve 4 pool slots for TX SACK / GATT notifications and link-control PDUs.
const PIPE_TX_HEADROOM: u8 = 4;
const PIPE_MAX_WINDOW: u8 = BLE_PACKET_POOL_SIZE - PIPE_TX_HEADROOM;
const PIPE_MAX_ACK_EVERY: u8 = 8;

/// Default Pipe negotiation ceilings sized for BLE's 32-slot packet pool.
pub const PIPE_BLE_LIMITS: PipeLimits = PipeLimits {
    max_window: PIPE_MAX_WINDOW,
    max_ack_every: PIPE_MAX_ACK_EVERY,
    max_frame: wire::PIPE_MAX_FRAME as u16,
};

/// Direct and Pipe image receiver state shared by all platform applications.
#[cfg(feature = "zlib-rs")]
impl ZlibRsInflater {
    const fn is_active(&self) -> bool {
        self.expected > 0
    }
}

#[cfg(feature = "pipe-sr")]
const PIPE_SR_REORDER_LEN: usize = 8 * (od_proto::pipe::PIPE_MAX_FRAME_IP as usize);

pub struct DeviceCore<const CAPACITY: usize> {
    receiver: DirectReceiver,
    pipe_receiver: PipeReceiver,
    #[cfg(feature = "pipe-sr")]
    pipe_reorder: [u8; PIPE_SR_REORDER_LEN],
    active_protocol: ActiveProtocol,
    temperature_c: i8,
    #[cfg(feature = "zlib-rs")]
    inflater: ZlibRsInflater,
    #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
    inflater: BoundedZlibInflater,
    #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
    inflater: NoInflater,
}

/// Sentinel temperature (`0x7f` / `127 °C`) indicating no valid temperature reading
/// in OpenDisplay `CMD_DRIVE_WRITE_START` ACKs and temperature-policy checks.
pub const UNKNOWN_TEMPERATURE_C: i8 = 0x7f;

/// Convert a 0.5 °C telemetry reading (`i16`) to whole °C (`i8`), clamped to
/// `[-128, 126]` so a valid sensor reading never aliases [`UNKNOWN_TEMPERATURE_C`].
pub const fn temp_c_from_half_c(half_c: i16) -> i8 {
    let whole = half_c / 2;
    if whole < i8::MIN as i16 {
        i8::MIN
    } else if whole > (UNKNOWN_TEMPERATURE_C - 1) as i16 {
        UNKNOWN_TEMPERATURE_C - 1
    } else {
        whole as i8
    }
}

/// Returns `true` when `CMD_DRIVE_WRITE_START` (`0x0085`) must reject the write
/// with `OD_ERR_DRIVE_TEMP_RANGE` for the given live temperature and mode policy.
pub const fn is_drive_temp_rejected(temp_c: i8, policy: u8, min_c: i8, max_c: i8) -> bool {
    temp_c != UNKNOWN_TEMPERATURE_C
        && (policy as u32) == wire::DriveTempPolicy::Reject as u32
        && (min_c != 0 || max_c != 0)
        && (temp_c < min_c || temp_c > max_c)
}

impl<const CAPACITY: usize> DeviceCore<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        let expected = display.frame_len().ok_or(DeviceError::UnsupportedDisplay)?;
        if expected > CAPACITY {
            return Err(DeviceError::FrameTooLarge);
        }
        let is_1bpp = display.color_scheme == wire::ColorScheme::Mono as u8;
        let expected_u32 = u32::try_from(expected).map_err(|_| DeviceError::FrameTooLarge)?;
        let receiver = DirectReceiver::new(DirectReceiverConfig {
            panel_width: display.width,
            panel_height: display.height,
            expected_frame_bytes: expected_u32,
            supports_compression: cfg!(any(feature = "bounded-inflate", feature = "zlib-rs")),
            supports_partial: display.supports_partial,
            is_1bpp,
            initial_etag: None,
        })
        .map_err(|_| DeviceError::UnsupportedDisplay)?;
        let pipe_receiver = PipeReceiver::new(PipeReceiverConfig {
            panel_width: display.width,
            panel_height: display.height,
            expected_frame_bytes: expected_u32,
            max_window: PIPE_MAX_WINDOW,
            max_ack_every: PIPE_MAX_ACK_EVERY,
            max_frame: wire::PIPE_MAX_FRAME as u16,
            supports_selective_repeat: cfg!(feature = "pipe-sr"),
            supports_compression: cfg!(any(feature = "bounded-inflate", feature = "zlib-rs")),
            supports_partial: display.supports_partial,
            is_1bpp,
            initial_etag: None,
        })
        .map_err(|_| DeviceError::UnsupportedDisplay)?;
        Ok(Self {
            receiver,
            pipe_receiver,
            #[cfg(feature = "pipe-sr")]
            pipe_reorder: [0u8; PIPE_SR_REORDER_LEN],
            active_protocol: ActiveProtocol::None,
            temperature_c: 0x7f,
            #[cfg(feature = "zlib-rs")]
            inflater: ZlibRsInflater::default(),
            #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
            inflater: BoundedZlibInflater::new(),
            #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
            inflater: NoInflater,
        })
    }

    /// Update the live board temperature (°C) reported in `CMD_DRIVE_WRITE_START` ACKs.
    pub fn set_temperature_c(&mut self, temp_c: i8) {
        self.temperature_c = temp_c;
    }

    /// Update the transport-specific Pipe negotiation ceilings while idle.
    pub fn set_pipe_limits(&mut self, limits: PipeLimits) -> Result<(), DeviceError> {
        self.pipe_receiver
            .set_limits(limits)
            .map_err(|err| match err {
                PipeReceiveError::InvalidConfig | PipeReceiveError::WrongPhase => {
                    DeviceError::InvalidRequest
                }
                _ => DeviceError::InvalidRequest,
            })
    }

    fn is_active(&self) -> bool {
        self.active_protocol != ActiveProtocol::None
    }

    pub fn has_pending_sack(&self) -> bool {
        self.active_protocol == ActiveProtocol::Pipe && self.pipe_receiver.has_pending_sack()
    }

    pub fn encode_idle_sack(&mut self, out: &mut [u8]) -> Result<usize, DeviceError> {
        if self.active_protocol != ActiveProtocol::Pipe {
            return Ok(0);
        }
        self.pipe_receiver
            .encode_idle_sack(out)
            .map_err(|err| match err {
                PipeReceiveError::BufferTooShort => DeviceError::PacketTooLarge,
                _ => DeviceError::InvalidRequest,
            })
    }

    /// Processes `CMD_DRIVE_WRITE_START` (`0x0085`) against `config_blob`, returning
    fn drive_start_nack(
        code: u32,
        mode: u8,
        req_len: usize,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let len = ResponseEncoder::encode_drive_start_nack(code as u8, mode, &mut reply_buf)
            .map_err(|_| DeviceError::InvalidRequest)?;
        Ok((
            DeviceReply::from_slice(&reply_buf[..len], false, false, None)?,
            req_len,
        ))
    }

    /// `(reply, initial_data_offset)` where `initial_data_offset` is the byte offset
    /// within `request` where optional inline payload bytes begin.
    pub fn handle_drive_write_start(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.handle_drive_write_start_with_scratch(request, config_blob, None)
    }

    /// Variant of [`Self::handle_drive_write_start`] accepting optional caller scratch
    /// (at least `MODE_SEQUENCE_OUTPUT_MAX` = 1024 B) so compressed `DisplayMode`
    /// sequences can be inspected for `Window`/`RECT` capability without stack growth.
    pub fn handle_drive_write_start_with_scratch(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
        #[cfg_attr(not(feature = "bounded-inflate"), allow(unused_variables))]
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let was_active = self.active_protocol != ActiveProtocol::None;
        let cmd = od_proto::command::CommandDecoder::decode_direct(request)
            .map_err(|_| DeviceError::InvalidRequest)?;
        let od_proto::command::Command::DriveWriteStart {
            config,
            initial_data,
        } = cmd
        else {
            return Err(DeviceError::InvalidRequest);
        };
        let initial_offset = request.len().saturating_sub(initial_data.len());
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        let Ok(env) = od_proto::config::FlexEnvelope::parse(config_blob) else {
            return Self::drive_start_nack(
                wire::OD_ERR_DRIVE_NO_CONFIG,
                config.mode,
                request.len(),
            );
        };
        #[cfg(feature = "bounded-inflate")]
        let mode_meta_res = {
            if was_active {
                let mode_compressed = env
                    .tlvs()
                    .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
                    .any(|item| {
                        matches!(
                            item,
                            Ok((_, mode))
                                if mode.instance_number() == 0
                                    && mode.mode_index() == config.mode
                                    && od_proto::config::display_mode_sequence_is_compressed(
                                        mode.seq_len(),
                                    )
                        )
                    });
                if mode_compressed {
                    return Self::drive_start_nack(
                        wire::OD_ERR_DRIVE_PANEL_BUSY,
                        config.mode,
                        request.len(),
                    );
                }
            }
            let scratch = if was_active { None } else { sequence_scratch };
            od_proto::drive_modes::ConfiguredDriveMode::from_flex_with_decoder(
                &env,
                0,
                config.mode,
                &mut self.inflater,
                scratch,
            )
        };
        #[cfg(not(feature = "bounded-inflate"))]
        let mode_meta_res =
            od_proto::drive_modes::ConfiguredDriveMode::from_flex(&env, 0, config.mode);
        let Ok(Some(mode_meta)) = mode_meta_res else {
            return Self::drive_start_nack(wire::OD_ERR_DRIVE_BAD_MODE, config.mode, request.len());
        };

        if is_drive_temp_rejected(
            self.temperature_c,
            mode_meta.temp_policy(),
            mode_meta.temp_min_c(),
            mode_meta.temp_max_c(),
        ) {
            return Self::drive_start_nack(
                wire::OD_ERR_DRIVE_TEMP_RANGE,
                config.mode,
                request.len(),
            );
        }

        if let Some(r) = config.rect {
            let rect = od_proto::drive_modes::PartialRect {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            };
            let is_full_frame_diff = mode_meta.requires_old_and_new_planes()
                && rect.x == 0
                && rect.y == 0
                && rect.w == mode_meta.width()
                && rect.h == mode_meta.height();
            if !is_full_frame_diff {
                if let Err(err) = mode_meta.validate_rectangle(rect) {
                    let code = match err {
                        od_proto::drive_modes::DriveModeError::UnsupportedMode
                            if !mode_meta.supports_rectangle() =>
                        {
                            wire::OD_ERR_DRIVE_BAD_ARGS
                        }
                        od_proto::drive_modes::DriveModeError::EmptyRect => {
                            wire::OD_ERR_DRIVE_BAD_ARGS
                        }
                        od_proto::drive_modes::DriveModeError::UnsupportedMode
                        | od_proto::drive_modes::DriveModeError::RectOutOfBounds
                        | od_proto::drive_modes::DriveModeError::RectUnaligned => {
                            wire::OD_ERR_DRIVE_BAD_SIZE
                        }
                    };
                    return Self::drive_start_nack(code, config.mode, request.len());
                }
            }
        }

        let panel_display = DisplayConfiguration {
            width: mode_meta.width(),
            height: mode_meta.height(),
            color_scheme: mode_meta.color_scheme(),
            supports_partial: mode_meta.supports_rectangle(),
        };
        let (eff_w, eff_h) = match config.rect {
            Some(r) => (r.w, r.h),
            None => (mode_meta.width(), mode_meta.height()),
        };
        let expected_display = DisplayConfiguration {
            width: eff_w,
            height: eff_h,
            color_scheme: mode_meta.color_scheme(),
            supports_partial: mode_meta.supports_rectangle(),
        };
        let Some(base_bytes) = expected_display
            .frame_len()
            .and_then(|n| n.checked_mul(usize::from(mode_meta.passes())))
        else {
            return Self::drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request.len());
        };
        let (expected_bytes, skip_old_plane) = if mode_meta.requires_old_and_new_planes() {
            // Stock opendisplay.org web UI sends 1-plane (NEW only) full-frame 0x0085
            // for mode 1 (`partial`) — both compressed (`uncompressed_size == base_bytes`)
            // and uncompressed (`uncompressed_size == None && rect == None`) — relying on
            // controller 0x26 OLD RAM; windowed or 2-plane callers send `2 * base_bytes`
            // (OLD + NEW). Accept both cleanly.
            let is_single_plane_full = config.uncompressed_size == u32::try_from(base_bytes).ok()
                || (config.uncompressed_size.is_none()
                    && config.rect.is_none()
                    && config.old_etag.is_none());
            if is_single_plane_full {
                (base_bytes, true)
            } else {
                let Some(two_planes) = base_bytes.checked_mul(2) else {
                    return Self::drive_start_nack(
                        wire::OD_ERR_DRIVE_BAD_SIZE,
                        config.mode,
                        request.len(),
                    );
                };
                (two_planes, false)
            }
        } else {
            (base_bytes, false)
        };
        let Ok(expected_u32) = u32::try_from(expected_bytes) else {
            return Self::drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request.len());
        };
        if expected_bytes > CAPACITY {
            return Self::drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request.len());
        }

        if config.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0 {
            if !initial_data.is_empty() {
                return Self::drive_start_nack(
                    wire::OD_ERR_DRIVE_UNSUPPORTED,
                    config.mode,
                    request.len(),
                );
            }
            let outcome =
                self.pipe_receiver
                    .begin_drive_pipelined(
                        config,
                        mode_meta.passes(),
                        expected_u32,
                        self.temperature_c,
                        &mut self.inflater,
                        &mut reply_buf,
                    )
                    .map_err(|err| match err {
                        PipeReceiveError::InvalidFrame
                        | PipeReceiveError::InvalidConfig
                        | PipeReceiveError::WrongPhase => DeviceError::InvalidRequest,
                        PipeReceiveError::BufferTooShort
                        | PipeReceiveError::ReorderBufferTooShort => DeviceError::FrameTooLarge,
                    })?;

            let mut begin_frame_pending = false;
            let mut abort_pending = false;
            let mut drive_mode = None;
            let mut active_display = None;
            if let PipeReceiveEvent::Started { .. } = outcome.event {
                self.active_protocol = ActiveProtocol::Pipe;
                begin_frame_pending = true;
                drive_mode = Some(config.mode);
                active_display = Some(panel_display);
            }
            if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
                abort_pending = was_active;
                self.reset();
            }

            let mut reply = DeviceReply::with_lifecycle(
                &reply_buf[..outcome.reply_len],
                begin_frame_pending,
                false,
                abort_pending,
                false,
                None,
            )?;
            reply.drive_mode = drive_mode;
            reply.active_display = active_display;
            reply.partial_rect = config.rect;
            reply.skip_old_plane = skip_old_plane;
            return Ok((reply, request.len()));
        }

        let outcome = self
            .receiver
            .begin_drive_write(
                config,
                mode_meta.passes(),
                expected_u32,
                self.temperature_c,
                &mut self.inflater,
                &mut reply_buf,
            )
            .map_err(|err| match err {
                DirectReceiveError::InvalidConfig
                | DirectReceiveError::InvalidFrame
                | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
                DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
            })?;

        let mut begin_frame_pending = false;
        let mut abort_pending = false;
        let mut drive_mode = None;
        let mut active_display = None;
        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active_protocol = ActiveProtocol::Direct;
                begin_frame_pending = true;
                drive_mode = Some(config.mode);
                active_display = Some(panel_display);
            }
            DirectReceiveEvent::Rejected { .. }
                if self.receiver.phase() == DirectReceivePhase::Failed =>
            {
                abort_pending = was_active;
                self.reset();
            }
            _ => {}
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            false,
            abort_pending,
            false,
            None,
        )?;
        reply.partial_rect = config.rect;
        reply.drive_mode = drive_mode;
        reply.active_display = active_display;
        reply.skip_old_plane = skip_old_plane;
        Ok((reply, initial_offset))
    }

    /// Processes `CMD_DIRECT_WRITE_START` (`0x0070`) or `CMD_PARTIAL_WRITE_START` (`0x0075`)
    /// without streaming any inline `initial_zlib` / `initial_stream` bytes yet, returning
    /// `(reply, initial_offset)`. Callers must run `begin_frame` before calling
    /// [`Self::feed_initial_drive_data_streaming`] on `&request[initial_offset..]`.
    pub fn handle_direct_or_partial_start(
        &mut self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }

        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        if self.active_protocol == ActiveProtocol::Pipe {
            let len = ResponseEncoder::encode_nack(
                CommandOpcode(u16::from(op_byte)),
                &[],
                &mut reply_buf,
            )
            .map_err(|_| DeviceError::InvalidRequest)?;
            return Ok((
                DeviceReply::from_slice(&reply_buf[..len], false, false, None)?,
                request.len(),
            ));
        }

        let was_active = self.active_protocol == ActiveProtocol::Direct;
        let (outcome, initial_offset) = self
            .receiver
            .begin_start_header(request, &mut self.inflater, &mut reply_buf)
            .map_err(|err| match err {
                DirectReceiveError::InvalidFrame
                | DirectReceiveError::InvalidConfig
                | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
                DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
            })?;

        let mut begin_frame_pending = false;
        let mut partial_rect = None;
        let mut abort_pending = false;
        if let DirectReceiveEvent::Started { .. } = outcome.event {
            self.active_protocol = ActiveProtocol::Direct;
            begin_frame_pending = true;
            partial_rect = self.receiver.active_partial_rect();
        }
        if self.receiver.phase() == DirectReceivePhase::Failed {
            abort_pending = was_active;
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            false,
            abort_pending,
            false,
            None,
        )?;
        reply.partial_rect = partial_rect;
        Ok((reply, initial_offset))
    }

    /// Streams optional inline `initial_data` from `CMD_DRIVE_WRITE_START` (`0x0085`)
    /// into `sink` after `begin_frame` has succeeded.
    pub async fn feed_initial_drive_data_streaming<E, F>(
        &mut self,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<(), DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if self
            .receiver
            .feed_initial_drive_data_async(initial_data, &mut self.inflater, chunk_buf, sink)
            .await
            .is_err()
        {
            self.reset();
            return Err(DeviceError::InvalidRequest);
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.receiver.reset();
        self.pipe_receiver.reset();
        #[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
        self.inflater.reset();
        self.active_protocol = ActiveProtocol::None;
    }

    /// Consume one unencrypted v2 request payload and return its command reply.
    /// The transport adapter owns notification delivery and triggers `complete_refresh`
    /// when `reply.refresh_pending` is true.
    pub fn on_request(&mut self, request: &[u8]) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_sink(request, |_, _| {})
    }

    /// Consume one unencrypted v2 request payload, forwarding unpacked/decompressed
    /// pixel chunks to `sink`.
    pub fn on_request_with_sink(
        &mut self,
        request: &[u8],
        mut sink: impl FnMut(u32, &[u8]),
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_fallible_sink(request, |offset, chunk| {
            sink(offset, chunk);
            Ok(())
        })
    }

    /// Consume one unencrypted v2 request payload, forwarding unpacked/decompressed
    /// pixel chunks to fallible `sink`.
    pub fn on_request_with_fallible_sink(
        &mut self,
        request: &[u8],
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }

        let is_pipe = matches!(
            u32::from(op_byte),
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END
        ) || (u32::from(op_byte) == wire::CMD_DIRECT_WRITE_END
            && self.active_protocol == ActiveProtocol::Pipe
            && self.pipe_receiver.is_drive_pipelined());

        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        if is_pipe {
            if self.active_protocol == ActiveProtocol::Direct {
                let len = ResponseEncoder::encode_nack(
                    CommandOpcode(u16::from(op_byte)),
                    &[],
                    &mut reply_buf,
                )
                .map_err(|_| DeviceError::InvalidRequest)?;
                return DeviceReply::from_slice(&reply_buf[..len], false, false, None);
            }
            let was_active = self.active_protocol == ActiveProtocol::Pipe;
            #[cfg(feature = "pipe-sr")]
            let reorder: &mut [u8] = &mut self.pipe_reorder;
            #[cfg(not(feature = "pipe-sr"))]
            let reorder: &mut [u8] = &mut [];
            let outcome =
                self.pipe_receiver
                    .handle_frame(request, &mut self.inflater, reorder, &mut reply_buf, sink)
                    .map_err(|err| match err {
                        PipeReceiveError::InvalidFrame
                        | PipeReceiveError::InvalidConfig
                        | PipeReceiveError::WrongPhase => DeviceError::InvalidRequest,
                        PipeReceiveError::BufferTooShort
                        | PipeReceiveError::ReorderBufferTooShort => DeviceError::FrameTooLarge,
                    })?;

            let mut begin_frame_pending = false;
            let mut refresh_pending = false;
            let mut refresh_mode = RefreshMode::Full;
            let mut partial_rect = None;
            let mut abort_pending = false;
            let mut data_offset = None;
            let mut pipe_ooo = false;
            let mut pipe_dup = false;
            match outcome.event {
                PipeReceiveEvent::Started { .. } => {
                    self.active_protocol = ActiveProtocol::Pipe;
                    begin_frame_pending = true;
                    partial_rect = self.pipe_receiver.active_partial_rect();
                }
                PipeReceiveEvent::DataAccepted {
                    delivered_bytes,
                    buffered_ooo,
                    duplicate_or_stale,
                    ..
                } => {
                    if delivered_bytes > 0 {
                        data_offset = usize::try_from(delivered_bytes).ok();
                    }
                    pipe_ooo = buffered_ooo;
                    pipe_dup = duplicate_or_stale;
                }
                PipeReceiveEvent::AutoCommitRefreshRequested => {
                    refresh_pending = true;
                }
                PipeReceiveEvent::RefreshRequested { refresh, .. } => {
                    refresh_pending = true;
                    refresh_mode = refresh.into();
                }
                _ => {}
            }
            if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
                abort_pending = was_active;
                self.reset();
            }

            let mut reply = DeviceReply::with_lifecycle(
                &reply_buf[..outcome.reply_len],
                begin_frame_pending,
                refresh_pending,
                abort_pending,
                false,
                data_offset,
            )?;
            reply.partial_rect = partial_rect;
            reply.refresh_mode = refresh_mode;
            reply.pipe_ooo = pipe_ooo;
            reply.pipe_dup = pipe_dup;
            return Ok(reply);
        }

        if self.active_protocol == ActiveProtocol::Pipe {
            let len = ResponseEncoder::encode_nack(
                CommandOpcode(u16::from(op_byte)),
                &[],
                &mut reply_buf,
            )
            .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&reply_buf[..len], false, false, None);
        }

        let was_active = self.active_protocol == ActiveProtocol::Direct;
        let outcome = self
            .receiver
            .handle_frame(request, &mut self.inflater, &mut reply_buf, sink)
            .map_err(|err| match err {
                DirectReceiveError::InvalidFrame
                | DirectReceiveError::InvalidConfig
                | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
                DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
            })?;

        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = false;
        let mut data_offset = None;
        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active_protocol = ActiveProtocol::Direct;
                begin_frame_pending = true;
                partial_rect = self.receiver.active_partial_rect();
            }
            DirectReceiveEvent::DataWritten { offset, .. } => {
                data_offset = usize::try_from(offset).ok();
            }
            DirectReceiveEvent::RefreshRequested { refresh, .. } => {
                refresh_pending = true;
                refresh_mode = refresh.into();
            }
            _ => {}
        }
        if self.receiver.phase() == DirectReceivePhase::Failed {
            abort_pending = was_active;
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            refresh_pending,
            abort_pending,
            false,
            data_offset,
        )?;
        reply.partial_rect = partial_rect;
        reply.refresh_mode = refresh_mode;
        Ok(reply)
    }

    /// Async variant of [`Self::on_request_with_fallible_sink`] streaming
    /// uncompressed and pull-inflated chunks into an async display sink.
    pub async fn on_request_with_async_sink<E, F>(
        &mut self,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }

        let is_pipe = matches!(
            u32::from(op_byte),
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END
        ) || (u32::from(op_byte) == wire::CMD_DIRECT_WRITE_END
            && self.active_protocol == ActiveProtocol::Pipe
            && self.pipe_receiver.is_drive_pipelined());

        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        if is_pipe {
            if self.active_protocol == ActiveProtocol::Direct {
                let len = ResponseEncoder::encode_nack(
                    CommandOpcode(u16::from(op_byte)),
                    &[],
                    &mut reply_buf,
                )
                .map_err(|_| DeviceError::InvalidRequest)?;
                return DeviceReply::from_slice(&reply_buf[..len], false, false, None);
            }
            let was_active = self.active_protocol == ActiveProtocol::Pipe;
            #[cfg(feature = "pipe-sr")]
            let reorder: &mut [u8] = &mut self.pipe_reorder;
            #[cfg(not(feature = "pipe-sr"))]
            let reorder: &mut [u8] = &mut [];
            let outcome =
                self.pipe_receiver
                    .handle_frame_async(
                        request,
                        &mut self.inflater,
                        reorder,
                        &mut reply_buf,
                        chunk_buf,
                        sink,
                    )
                    .await
                    .map_err(|err| match err {
                        PipeReceiveError::InvalidFrame
                        | PipeReceiveError::InvalidConfig
                        | PipeReceiveError::WrongPhase => DeviceError::InvalidRequest,
                        PipeReceiveError::BufferTooShort
                        | PipeReceiveError::ReorderBufferTooShort => DeviceError::FrameTooLarge,
                    })?;

            let mut begin_frame_pending = false;
            let mut refresh_pending = false;
            let mut refresh_mode = RefreshMode::Full;
            let mut partial_rect = None;
            let mut abort_pending = false;
            let mut data_offset = None;
            let mut pipe_ooo = false;
            let mut pipe_dup = false;
            match outcome.event {
                PipeReceiveEvent::Started { .. } => {
                    self.active_protocol = ActiveProtocol::Pipe;
                    begin_frame_pending = true;
                    partial_rect = self.pipe_receiver.active_partial_rect();
                }
                PipeReceiveEvent::DataAccepted {
                    delivered_bytes,
                    buffered_ooo,
                    duplicate_or_stale,
                    ..
                } => {
                    if delivered_bytes > 0 {
                        data_offset = usize::try_from(delivered_bytes).ok();
                    }
                    pipe_ooo = buffered_ooo;
                    pipe_dup = duplicate_or_stale;
                }
                PipeReceiveEvent::AutoCommitRefreshRequested => {
                    refresh_pending = true;
                }
                PipeReceiveEvent::RefreshRequested { refresh, .. } => {
                    refresh_pending = true;
                    refresh_mode = refresh.into();
                }
                _ => {}
            }
            if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
                abort_pending = was_active;
                self.reset();
            }

            let mut reply = DeviceReply::with_lifecycle(
                &reply_buf[..outcome.reply_len],
                begin_frame_pending,
                refresh_pending,
                abort_pending,
                false,
                data_offset,
            )?;
            reply.partial_rect = partial_rect;
            reply.refresh_mode = refresh_mode;
            reply.pipe_ooo = pipe_ooo;
            reply.pipe_dup = pipe_dup;
            return Ok(reply);
        }

        if self.active_protocol == ActiveProtocol::Pipe {
            let len = ResponseEncoder::encode_nack(
                CommandOpcode(u16::from(op_byte)),
                &[],
                &mut reply_buf,
            )
            .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&reply_buf[..len], false, false, None);
        }

        let was_active = self.active_protocol == ActiveProtocol::Direct;
        let outcome = self
            .receiver
            .handle_frame_async(request, &mut self.inflater, &mut reply_buf, chunk_buf, sink)
            .await
            .map_err(|err| match err {
                DirectReceiveError::InvalidFrame
                | DirectReceiveError::InvalidConfig
                | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
                DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
            })?;

        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = false;
        let mut data_offset = None;
        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active_protocol = ActiveProtocol::Direct;
                begin_frame_pending = true;
                partial_rect = self.receiver.active_partial_rect();
            }
            DirectReceiveEvent::DataWritten { offset, .. } => {
                data_offset = usize::try_from(offset).ok();
            }
            DirectReceiveEvent::RefreshRequested { refresh, .. } => {
                refresh_pending = true;
                refresh_mode = refresh.into();
            }
            _ => {}
        }
        if self.receiver.phase() == DirectReceivePhase::Failed {
            abort_pending = was_active;
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            refresh_pending,
            abort_pending,
            false,
            data_offset,
        )?;
        reply.partial_rect = partial_rect;
        reply.refresh_mode = refresh_mode;
        Ok(reply)
    }

    /// Complete the pending display refresh and return the receiver to `Idle`.
    pub fn complete_refresh(&mut self, success: bool) -> Result<DeviceReply, DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        match self.active_protocol {
            ActiveProtocol::Direct => {
                let outcome = self
                    .receiver
                    .complete_refresh(success, &mut reply_buf)
                    .map_err(|err| match err {
                        DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
                        DirectReceiveError::InvalidFrame
                        | DirectReceiveError::InvalidConfig
                        | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
                    })?;
                if success {
                    self.pipe_receiver
                        .set_committed_etag(self.receiver.committed_etag());
                }
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::Pipe => {
                let outcome = self
                    .pipe_receiver
                    .complete_refresh(success, &mut reply_buf)
                    .map_err(|err| match err {
                        PipeReceiveError::BufferTooShort
                        | PipeReceiveError::ReorderBufferTooShort => DeviceError::FrameTooLarge,
                        PipeReceiveError::InvalidFrame
                        | PipeReceiveError::InvalidConfig
                        | PipeReceiveError::WrongPhase => DeviceError::InvalidRequest,
                    })?;
                if success {
                    self.receiver
                        .set_committed_etag(self.pipe_receiver.committed_etag());
                }
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::None => Err(DeviceError::InvalidRequest),
        }
    }
}

/// Routes multiple transport connections to one display receiver.
///
/// Each live connection must receive a distinct generation from the transport.
/// The owner is released explicitly on disconnect or after a complete upload.
/// Outcome of [`SharedDevice::dispatch_upload_start_with_sink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadStartOutcome {
    pub reply: DeviceReply,
    pub deferred_begin_frame: Option<(DisplayConfiguration, Option<PartialRect>)>,
    pub had_inline_data: bool,
}

fn encode_upload_start_nack(
    op_byte: u8,
    drive_mode: Option<u8>,
    drive_code: u8,
) -> Result<DeviceReply, DeviceError> {
    let mut nack = [wire::RESP_NACK as u8, op_byte, 0, 0];
    let len = if u32::from(op_byte) == wire::CMD_DRIVE_WRITE_START {
        nack[2] = drive_code;
        nack[3] = drive_mode.unwrap_or(0);
        4
    } else if u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START {
        nack[2] = od_proto::direct::PartialNack::Stream.to_wire();
        3
    } else {
        2
    };
    DeviceReply::from_slice(&nack[..len], false, false, None)
}

/// Returns `true` when `frame` is a display upload start command
/// (`CMD_DIRECT_WRITE_START`, `CMD_PARTIAL_WRITE_START`, `CMD_PIPE_WRITE_START`,
/// or `CMD_DRIVE_WRITE_START`). Shared across BLE and IP transports so battery
/// write policy (`allow_write`) gates every display start identically (`T12`).
pub const fn is_upload_start_frame(frame: &[u8]) -> bool {
    if frame.len() < 2 || frame[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
        return false;
    }
    matches!(
        frame[1] as u32,
        wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_PIPE_WRITE_START
            | wire::CMD_DRIVE_WRITE_START
    )
}

/// Cross-transport committed panel ETag cell (`T11`).
///
/// When two [`SharedDevice`] instances (e.g., concurrent BLE and Thread) drive
/// one physical panel, sharing a `SharedCommittedEtag` ensures a full or partial
/// commit on route B immediately updates or invalidates route A's committed ETag
/// baseline so stale partial updates are always rejected.
pub struct SharedCommittedEtag {
    valid: core::sync::atomic::AtomicBool,
    etag: core::sync::atomic::AtomicU32,
}

impl SharedCommittedEtag {
    pub const fn new() -> Self {
        Self {
            valid: core::sync::atomic::AtomicBool::new(false),
            etag: core::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn load(&self) -> Option<u32> {
        if self.valid.load(core::sync::atomic::Ordering::Acquire) {
            Some(self.etag.load(core::sync::atomic::Ordering::Acquire))
        } else {
            None
        }
    }

    pub fn store(&self, etag: Option<u32>) {
        match etag {
            Some(v) => {
                self.etag.store(v, core::sync::atomic::Ordering::Release);
                self.valid
                    .store(true, core::sync::atomic::Ordering::Release);
            }
            None => {
                self.valid
                    .store(false, core::sync::atomic::Ordering::Release);
            }
        }
    }
}

impl Default for SharedCommittedEtag {
    fn default() -> Self {
        Self::new()
    }
}

pub struct SharedDevice<const CAPACITY: usize> {
    core: DeviceCore<CAPACITY>,
    owner: Option<u32>,
    next_generation: u32,
    connections: [Option<u32>; 4],
    shared_etag: Option<&'static SharedCommittedEtag>,
}

impl<const CAPACITY: usize> SharedDevice<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self {
            core: DeviceCore::new(display)?,
            owner: None,
            next_generation: 0,
            connections: [None; 4],
            shared_etag: None,
        })
    }

    /// Attach a shared cross-transport ETag cell so concurrent transports
    /// (BLE + Thread/Wi-Fi) driving the same physical panel stay synchronized (`T11`).
    pub fn with_shared_etag(mut self, shared: &'static SharedCommittedEtag) -> Self {
        self.shared_etag = Some(shared);
        self.sync_etag_from_shared();
        self
    }

    fn sync_etag_from_shared(&mut self) {
        if let Some(shared) = self.shared_etag {
            let etag = shared.load();
            self.core.receiver.set_committed_etag(etag);
            self.core.pipe_receiver.set_committed_etag(etag);
        }
    }

    fn publish_etag_to_shared(&self) {
        if let Some(shared) = self.shared_etag {
            shared.store(self.core.receiver.committed_etag());
        }
    }

    /// Register a connection and return its unique generation. Generations are
    /// never reused during this receiver's lifetime, including after disconnect.
    pub fn connect(&mut self) -> Result<u32, DeviceError> {
        let slot = self
            .connections
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(DeviceError::ConnectionCapacity)?;
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or(DeviceError::GenerationExhausted)?;
        self.next_generation = generation;
        *slot = Some(generation);
        Ok(generation)
    }

    pub fn has_pending_sack(&self, generation: u32) -> bool {
        self.owner == Some(generation) && self.core.has_pending_sack()
    }

    pub fn is_upload_active(&self) -> bool {
        self.owner.is_some()
    }

    /// Borrow the shared inflater for a mutually exclusive protocol phase
    /// (such as Unified BLE OTA). Returns `None` while a display upload owns it.
    pub fn inflater_mut(&mut self) -> Option<&mut impl DirectInflater> {
        if self.owner.is_some() {
            return None;
        }
        Some(&mut self.core.inflater)
    }

    pub fn is_upload_compressed(&self) -> bool {
        #[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
        {
            self.owner.is_some() && self.core.inflater.is_active()
        }
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        {
            false
        }
    }

    /// Negotiated pipelined `ack_every` cadence when a pipe upload is active,
    /// or `None` for non-pipelined / idle states.
    pub fn pipe_ack_every(&self) -> Option<u8> {
        if self.owner.is_some() && self.core.active_protocol == ActiveProtocol::Pipe {
            let n = self.core.pipe_receiver.effective_ack_every();
            (n > 0).then_some(n)
        } else {
            None
        }
    }

    pub fn encode_idle_sack(
        &mut self,
        generation: u32,
        out: &mut [u8],
    ) -> Result<usize, DeviceError> {
        if self.owner != Some(generation) {
            return Ok(0);
        }
        self.core.encode_idle_sack(out)
    }

    pub fn on_request(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_sink(generation, request, |_, _| {})
    }

    pub fn on_request_with_sink(
        &mut self,
        generation: u32,
        request: &[u8],
        mut sink: impl FnMut(u32, &[u8]),
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_fallible_sink(generation, request, |offset, chunk| {
            sink(offset, chunk);
            Ok(())
        })
    }

    pub fn on_request_with_fallible_sink(
        &mut self,
        generation: u32,
        request: &[u8],
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&nack, false, false, None);
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let result = self.core.on_request_with_fallible_sink(request, sink)?;
        if self.owner == Some(generation) && !self.core.is_active() {
            self.owner = None;
        } else if self.owner.is_none() && self.core.is_active() {
            self.owner = Some(generation);
        }
        Ok(result)
    }

    /// Single-monomorphization helper over `S: DisplaySink` so callers with
    /// distinct outer generic parameters (e.g., TCP vs UDP reply closures) share
    /// one `on_request_with_async_sink` instantiation.
    pub async fn on_request_with_display_sink<S: DisplaySink>(
        &mut self,
        generation: u32,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_async_sink(generation, request, chunk_buf, async |offset, chunk| {
            sink.write_chunk(offset as usize, chunk).await
        })
        .await
    }

    pub async fn on_request_with_async_sink<E, F>(
        &mut self,
        generation: u32,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&nack, false, false, None);
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let result = self
            .core
            .on_request_with_async_sink(request, chunk_buf, sink)
            .await?;
        if self.owner == Some(generation) && !self.core.is_active() {
            self.owner = None;
        } else if self.owner.is_none() && self.core.is_active() {
            self.owner = Some(generation);
        }
        Ok(result)
    }

    pub fn set_temperature_c(&mut self, temp_c: i8) {
        self.core.set_temperature_c(temp_c);
    }

    pub fn set_pipe_limits(&mut self, limits: PipeLimits) -> Result<(), DeviceError> {
        self.core.set_pipe_limits(limits)
    }

    /// Single-source-of-truth dispatcher for `CMD_DIRECT_WRITE_START` (`0x0070`),
    /// `CMD_PARTIAL_WRITE_START` (`0x0076`), and `CMD_DRIVE_WRITE_START` (`0x0085`).
    ///
    /// Returns `Ok(None)` if `request` is not one of those three start opcodes.
    /// Otherwise validates the header, runs `sink.begin_frame` (or validates + preheats
    /// when `defer_empty_drive_begin` is `true` for a header-only `DRIVE_WRITE_START`),
    /// streams any inline initial payload bytes into `sink`, and returns the exact wire
    /// ACK or NACK reply.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_upload_start_with_sink<S: DisplaySink>(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
        temp_c: i8,
        default_display: DisplayConfiguration,
        defer_empty_drive_begin: bool,
        sequence_scratch: &mut [u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<Option<UploadStartOutcome>, DeviceError> {
        if request.len() < 2 || request[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Ok(None);
        }
        let op_byte = request[1];
        let is_drive = u32::from(op_byte) == wire::CMD_DRIVE_WRITE_START;
        let is_partial = u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START;
        let is_direct = u32::from(op_byte) == wire::CMD_DIRECT_WRITE_START;
        if !is_drive && !is_partial && !is_direct {
            return Ok(None);
        }

        self.set_temperature_c(temp_c);
        sink.set_temperature_c(temp_c);

        let (reply, initial_offset) = if is_drive {
            self.handle_drive_write_start_with_scratch(
                generation,
                request,
                config_blob,
                Some(sequence_scratch),
            )?
        } else {
            self.handle_direct_or_partial_start(generation, request)?
        };

        let mut outcome = UploadStartOutcome {
            reply,
            deferred_begin_frame: None,
            had_inline_data: initial_offset < request.len(),
        };

        if outcome.reply.abort_pending {
            sink.abort().await;
        }
        if !outcome.reply.begin_frame_pending {
            return Ok(Some(outcome));
        }

        let target_display = outcome.reply.active_display.unwrap_or(default_display);
        sink.select_drive_mode(outcome.reply.drive_mode);
        sink.set_skip_old_plane(outcome.reply.skip_old_plane);

        if is_drive && defer_empty_drive_begin && initial_offset >= request.len() {
            if sink
                .validate_begin_frame(target_display, outcome.reply.partial_rect)
                .is_err()
            {
                self.abort_upload(generation);
                sink.abort().await;
                let nack = [
                    wire::RESP_NACK as u8,
                    op_byte,
                    wire::OD_ERR_DRIVE_SEQ_UNSUPPORTED as u8,
                    outcome.reply.drive_mode.unwrap_or(0),
                ];
                outcome.reply = DeviceReply::from_slice(&nack, false, false, None)?;
                return Ok(Some(outcome));
            }
            sink.preheat().await;
            outcome.deferred_begin_frame = Some((target_display, outcome.reply.partial_rect));
            return Ok(Some(outcome));
        }

        if sink
            .begin_frame(target_display, outcome.reply.partial_rect)
            .await
            .is_err()
        {
            self.abort_upload(generation);
            sink.abort().await;
            outcome.reply = encode_upload_start_nack(
                op_byte,
                outcome.reply.drive_mode,
                wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
            )?;
            return Ok(Some(outcome));
        }

        if initial_offset < request.len()
            && self
                .feed_initial_drive_data_streaming(
                    generation,
                    &request[initial_offset..],
                    chunk_buf,
                    async |offset, chunk| sink.write_chunk(offset as usize, chunk).await,
                )
                .await
                .is_err()
        {
            self.abort_upload(generation);
            sink.abort().await;
            outcome.reply = encode_upload_start_nack(
                op_byte,
                outcome.reply.drive_mode,
                wire::OD_ERR_DRIVE_BAD_SIZE as u8,
            )?;
            return Ok(Some(outcome));
        }

        Ok(Some(outcome))
    }

    pub fn handle_drive_write_start(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.handle_drive_write_start_with_scratch(generation, request, config_blob, None)
    }

    pub fn handle_drive_write_start_with_scratch(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            let mode = request.get(2).copied().unwrap_or(0);
            let mut nack = [0u8; 4];
            let len = ResponseEncoder::encode_drive_start_nack(
                wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
                mode,
                &mut nack,
            )
            .map_err(|_| DeviceError::InvalidRequest)?;
            return Ok((
                DeviceReply::from_slice(&nack[..len], false, false, None)?,
                request.len(),
            ));
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.handle_drive_write_start_with_scratch(
            request,
            config_blob,
            sequence_scratch,
        )?;
        if self.owner == Some(generation) && !self.core.is_active() {
            self.owner = None;
        } else if self.owner.is_none() && self.core.is_active() {
            self.owner = Some(generation);
        }
        Ok((reply, offset))
    }

    pub fn handle_direct_or_partial_start(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return Ok((
                DeviceReply::from_slice(&nack, false, false, None)?,
                request.len(),
            ));
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.handle_direct_or_partial_start(request)?;
        if self.owner == Some(generation) && !self.core.is_active() {
            self.owner = None;
        } else if self.owner.is_none() && self.core.is_active() {
            self.owner = Some(generation);
        }
        Ok((reply, offset))
    }

    pub async fn feed_initial_drive_data_streaming<E, F>(
        &mut self,
        generation: u32,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<(), DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if self.owner != Some(generation) {
            return Err(DeviceError::InvalidRequest);
        }
        let res = self
            .core
            .feed_initial_drive_data_streaming(initial_data, chunk_buf, sink)
            .await;
        if res.is_err() {
            self.owner = None;
        }
        res
    }

    /// Complete the owning connection's pending refresh and release ownership.
    pub fn complete_refresh(
        &mut self,
        generation: u32,
        success: bool,
    ) -> Result<DeviceReply, DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        if self.owner != Some(generation) {
            return Err(DeviceError::InvalidRequest);
        }
        let reply = self.core.complete_refresh(success)?;
        if success {
            self.publish_etag_to_shared();
        }
        self.owner = None;
        Ok(reply)
    }

    /// Discard an owner's incomplete upload state.
    /// Returns whether this connection owned an upload. The caller must also
    /// abort or recover any panel-side staging for that connection.
    pub fn abort_upload(&mut self, generation: u32) -> bool {
        if self.owner != Some(generation) {
            return false;
        }
        self.core.reset();
        self.owner = None;
        true
    }

    /// Disconnect a connection and return `true` if an active upload was aborted.
    pub fn disconnect(&mut self, generation: u32) -> bool {
        let aborted = self.abort_upload(generation);
        if let Some(slot) = self
            .connections
            .iter_mut()
            .find(|slot| **slot == Some(generation))
        {
            *slot = None;
        }
        aborted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_streams_chunks_and_retires_connections() {
        let display = DisplayConfiguration {
            width: 640,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<38400>::new(display).unwrap();
        #[cfg(all(
            not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
            not(feature = "pipe-sr")
        ))]
        assert!(core::mem::size_of_val(&device) < 256);
        #[cfg(all(
            not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
            feature = "pipe-sr"
        ))]
        assert!(core::mem::size_of_val(&device) <= 5120);
        #[cfg(all(
            feature = "bounded-inflate",
            feature = "inflate-wide-lut",
            not(feature = "zlib-rs")
        ))]
        assert!(core::mem::size_of_val(&device) <= 7168);
        #[cfg(all(
            feature = "bounded-inflate",
            feature = "inflate-compact",
            not(feature = "inflate-wide-lut"),
            not(feature = "zlib-rs")
        ))]
        assert!(core::mem::size_of_val(&device) <= 1600);
        #[cfg(all(
            feature = "bounded-inflate",
            not(feature = "inflate-compact"),
            not(feature = "inflate-wide-lut"),
            not(feature = "zlib-rs")
        ))]
        assert!(core::mem::size_of_val(&device) <= 2560);
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        assert_eq!(
            device.on_request(a, &start).unwrap().response(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
        assert_eq!(
            device.on_request(b, &start).unwrap().response(),
            &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
        );
        let mut packet = [0u8; 242];
        packet[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
        for index in 0..160 {
            packet[2..].fill(index as u8);
            assert_eq!(
                device.on_request(a, &packet).unwrap().data_offset,
                Some(index * 240)
            );
        }
        let end_reply = device.on_request(a, &end).unwrap();
        assert!(end_reply.refresh_pending);
        assert!(!end_reply.image_complete);
        assert_eq!(
            end_reply.response(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
        );
        let refresh_reply = device.complete_refresh(a, true).unwrap();
        assert!(refresh_reply.image_complete);
        assert_eq!(
            refresh_reply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
            ]
        );
        device.disconnect(a);
        assert_eq!(
            device.on_request(a, &start),
            Err(DeviceError::RetiredConnection)
        );
    }
    #[test]
    fn conflicting_and_invalid_packets_preserve_upload_progress() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        device.on_request(a, &start).unwrap();
        assert_eq!(
            device
                .on_request(a, &[0, data, 1, 2, 3])
                .unwrap()
                .data_offset,
            Some(0)
        );
        assert!(!device.on_request(a, &start).unwrap().is_ack());
        assert!(!device.on_request(b, &[0, data, 9]).unwrap().is_ack());
        assert!(!device
            .on_request(a, &[0, data, 4, 5, 6, 7])
            .unwrap()
            .is_ack());
        assert_eq!(
            device
                .on_request(a, &[0, data, 4, 5, 6])
                .unwrap()
                .data_offset,
            Some(3)
        );
        assert!(device.on_request(a, &end).unwrap().refresh_pending);
        assert!(device.complete_refresh(a, true).unwrap().image_complete);
        assert!(device.on_request(a, &start).is_ok());
        assert!(!device.abort_upload(b));
        assert!(device.abort_upload(a));
        assert!(device.on_request(b, &start).unwrap().is_ack());
    }

    #[test]
    fn failed_upload_releases_ownership_and_preserves_partial_nack_length() {
        use od_proto::direct::{
            DirectError, DirectEvent, DirectRefreshMode, DirectTransfer, PartialNack,
            PartialStartConfig,
        };

        let display = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<16>::new(display).unwrap();
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];

        // 1. A starts, sends premature END -> NACK, ownership released for A retry and B acquire.
        assert!(device.on_request(a, &start).unwrap().is_ack());
        let bad_end = device.on_request(a, &end).unwrap();
        assert_eq!(
            bad_end.response(),
            &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
        );
        assert!(device.on_request(b, &start).unwrap().is_ack());
        // Stale A cannot abort B's newly acquired upload.
        assert!(!device.abort_upload(a));
        assert!(device.abort_upload(b));
        // A can also re-acquire after failure recovery.
        assert!(device.on_request(a, &start).unwrap().is_ack());
        assert!(device.abort_upload(a));

        // 2. Partial START against device with partial disabled returns exact 3-byte FF 76 07.
        let mut dt = DirectTransfer::new();
        let mut pframe = [0u8; 32];
        let plen = dt
            .start_partial(
                PartialStartConfig {
                    flags: 0,
                    old_etag: 1,
                    new_etag: 2,
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 4,
                    is_1bpp: true,
                },
                &[],
                &mut pframe,
            )
            .unwrap();
        let preply = device.on_request(a, &pframe[..plen]).unwrap();
        assert_eq!(preply.response(), &[0xFF, 0x76, 0x07]);
        assert_eq!(
            dt.handle_frame(preply.response()),
            Err(DirectError::PartialRejected(PartialNack::Unsupported))
        );

        // 3. Complete refresh ordering: exactly one END ACK then refresh timeout or success.
        let mut dt_ok = DirectTransfer::new();
        let mut buf = [0u8; 32];
        let n = dt_ok.start_direct(None, &[], &mut buf).unwrap();
        let r = device.on_request(a, &buf[..n]).unwrap();
        assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::Started));
        let n = dt_ok.encode_data(&[0xAA; 16], &mut buf).unwrap();
        let r = device.on_request(a, &buf[..n]).unwrap();
        assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::DataAcked));
        let n = dt_ok
            .encode_end(DirectRefreshMode::Full, None, &mut buf)
            .unwrap();
        let r = device.on_request(a, &buf[..n]).unwrap();
        assert!(r.refresh_pending);
        assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::EndAcked));
        // B cannot complete A's refresh or start during A's refresh.
        assert_eq!(
            device.complete_refresh(b, true),
            Err(DeviceError::InvalidRequest)
        );
        assert!(!device.on_request(b, &start).unwrap().is_ack());
        let fin = device.complete_refresh(a, true).unwrap();
        assert_eq!(fin.response(), &[0x00, 0x73]);
        assert_eq!(
            dt_ok.handle_frame(fin.response()),
            Ok(DirectEvent::Complete { new_etag: None })
        );
    }

    #[test]
    fn connection_capacity_and_exhaustion_fail_closed() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        for generation in 1..=4 {
            assert_eq!(device.connect(), Ok(generation));
        }
        assert_eq!(device.connect(), Err(DeviceError::ConnectionCapacity));
        device.disconnect(2);
        assert_eq!(device.connect(), Ok(5));
        device.disconnect(5);
        device.next_generation = u32::MAX;
        assert_eq!(device.connect(), Err(DeviceError::GenerationExhausted));
        assert_eq!(
            device.on_request(2, &[0, wire::CMD_DIRECT_WRITE_START as u8]),
            Err(DeviceError::RetiredConnection)
        );
    }

    #[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
    #[test]
    fn compressed_direct_upload_inflates_via_zlib_rs() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        let gen = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8, 6, 0, 0, 0];
        assert!(device.on_request(gen, &start).unwrap().is_ack());

        let zlib_stored = [
            0,
            wire::CMD_DIRECT_WRITE_DATA as u8,
            0x18,
            0x19,
            0x01,
            0x06,
            0x00,
            0xf9,
            0xff,
            0xaa,
            0xbb,
            0xcc,
            0xdd,
            0xee,
            0xff,
            0x10,
            0x4b,
            0x04,
            0xfc,
        ];
        let mut out = [0u8; 6];
        let mut written = 0usize;
        let reply = device
            .on_request_with_sink(gen, &zlib_stored, |offset, chunk| {
                let start = offset as usize;
                out[start..start + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();
            })
            .unwrap();
        assert!(reply.is_ack());
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let end_reply = device.on_request(gen, &end).unwrap();
        assert!(end_reply.refresh_pending);
        assert_eq!(written, 6);
        assert_eq!(out, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);

        #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
        {
            device.disconnect(gen);
            let gen2 = device.connect().unwrap();
            assert!(device.on_request(gen2, &start).unwrap().is_ack());
            let mut bad_cinfo = zlib_stored;
            bad_cinfo[2] = 0x78;
            bad_cinfo[3] = 0x01;
            let nack = device
                .on_request_with_sink(gen2, &bad_cinfo, |_, _| {})
                .unwrap();
            assert!(!nack.is_ack());
        }
    }

    #[test]
    fn pipe_upload_idle_sack_mutual_exclusion_and_fallible_sink() {
        use od_proto::pipe::{PipeEvent, PipeStartConfig, PipeTransfer};

        let display = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<16>::new(display).unwrap();
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();

        let mut pt = PipeTransfer::new();
        let mut frame = [0u8; 64];
        let start_len = pt
            .start(
                PipeStartConfig {
                    flags: 0,
                    req_window: 8,
                    req_ack_every: 4,
                    client_max_frame: 16,
                    total_size: 16,
                    partial: None,
                },
                &mut frame,
            )
            .unwrap();

        let start_reply = device.on_request(a, &frame[..start_len]).unwrap();
        assert!(start_reply.begin_frame_pending);
        assert!(matches!(
            pt.handle_frame(start_reply.response()),
            Ok(PipeEvent::Negotiated(_))
        ));

        // Direct commands cannot interleave with an active Pipe upload.
        assert!(!device
            .on_request(a, &[0, wire::CMD_DIRECT_WRITE_START as u8])
            .unwrap()
            .is_ack());
        // Other connection B is also rejected.
        assert!(!device
            .on_request(b, &[0, wire::CMD_DIRECT_WRITE_START as u8])
            .unwrap()
            .is_ack());

        // Chunk 0 (5 of 16 bytes): emits an immediate SACK even with ack_every = 4.
        let payload = [0x5Au8; 16];
        let mut received = [0u8; 16];
        let mut rec_len = 0usize;
        let (_, dlen0) = pt.next_data_frame(&payload[..5], &mut frame).unwrap();
        let reply0 = device
            .on_request_with_sink(a, &frame[..dlen0], |off, bytes| {
                let s = off as usize;
                received[s..s + bytes.len()].copy_from_slice(bytes);
                rec_len += bytes.len();
            })
            .unwrap();
        assert!(!reply0.response().is_empty());
        assert!(!device.has_pending_sack(a));
        assert!(matches!(
            pt.handle_frame(reply0.response()),
            Ok(PipeEvent::Acked(_))
        ));

        // Chunk 1 (10 of 16 bytes, < ack_every = 4): reply is empty, has_pending_sack() is true.
        let (_, dlen1) = pt.next_data_frame(&payload[5..10], &mut frame).unwrap();
        let reply1 = device
            .on_request_with_sink(a, &frame[..dlen1], |off, bytes| {
                let s = off as usize;
                received[s..s + bytes.len()].copy_from_slice(bytes);
                rec_len += bytes.len();
            })
            .unwrap();
        assert!(reply1.response().is_empty());
        assert!(device.has_pending_sack(a));
        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let sack_len = device.encode_idle_sack(a, &mut sack_buf).unwrap();
        assert!(sack_len > 0);
        assert!(!device.has_pending_sack(a));
        assert!(matches!(
            pt.handle_frame(&sack_buf[..sack_len]),
            Ok(PipeEvent::Acked(_))
        ));

        // Chunk 2 (completes 16/16 bytes -> PipeReceiver auto-commits refresh).
        let (_, dlen2) = pt.next_data_frame(&payload[10..], &mut frame).unwrap();
        let reply2 = device
            .on_request_with_sink(a, &frame[..dlen2], |off, bytes| {
                let s = off as usize;
                received[s..s + bytes.len()].copy_from_slice(bytes);
                rec_len += bytes.len();
            })
            .unwrap();
        assert!(reply2.refresh_pending);
        assert_eq!(
            reply2.response(),
            &[wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8]
        );
        let fin = device.complete_refresh(a, true).unwrap();
        assert!(fin.image_complete);
        assert_eq!(
            fin.response(),
            &[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
            ]
        );
        assert_eq!(rec_len, 16);
        assert_eq!(received, payload);

        // Fallible sink failure aborts the upload and releases ownership.
        let mut pt2 = PipeTransfer::new();
        let slen = pt2
            .start(
                PipeStartConfig {
                    flags: 0,
                    req_window: 8,
                    req_ack_every: 1,
                    client_max_frame: 16,
                    total_size: 16,
                    partial: None,
                },
                &mut frame,
            )
            .unwrap();
        let sreply = device.on_request(a, &frame[..slen]).unwrap();
        assert!(sreply.begin_frame_pending);
        pt2.handle_frame(sreply.response()).unwrap();
        let (_, dlen) = pt2.next_data_frame(&payload[..8], &mut frame).unwrap();
        let fail_reply = device
            .on_request_with_fallible_sink(a, &frame[..dlen], |_, _| Err(()))
            .unwrap();
        assert!(fail_reply.abort_pending);
        assert!(!fail_reply.is_ack());
        // Ownership released, so B can start immediately.
        assert!(device
            .on_request(b, &[0, wire::CMD_DIRECT_WRITE_START as u8])
            .unwrap()
            .is_ack());
        assert!(device.disconnect(b));
    }

    #[test]
    fn partial_and_fast_refresh_propagate_through_device_reply() {
        let display = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut device = SharedDevice::<16>::new(display).unwrap();
        let conn = device.connect().unwrap();

        // Fast full update via Direct: START -> DATA -> END(Fast=1).
        let start_reply = device
            .on_request(conn, &[0, wire::CMD_DIRECT_WRITE_START as u8])
            .unwrap();
        assert!(start_reply.begin_frame_pending);
        assert_eq!(start_reply.partial_rect, None);
        let mut data_frame = [0u8; 18];
        data_frame[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
        data_frame[2..].fill(0xAA);
        assert!(device.on_request(conn, &data_frame).unwrap().is_ack());
        let end_frame = [
            0,
            wire::CMD_DIRECT_WRITE_END as u8,
            DirectRefreshMode::Fast as u8,
            0x11,
            0x22,
            0x33,
            0x44,
        ];
        let end_reply = device.on_request(conn, &end_frame).unwrap();
        assert!(end_reply.refresh_pending);
        assert_eq!(end_reply.refresh_mode, RefreshMode::Fast);
        assert!(device.complete_refresh(conn, true).unwrap().image_complete);

        // Partial update via Direct 0x0076 (8x4 rect at x=8, y=2).
        let old_etag = 0x1122_3344u32;
        let new_etag = 0x1234_5678u32;
        let mut partial_start = [0u8; 20];
        partial_start[0] = 0;
        partial_start[1] = wire::CMD_PARTIAL_WRITE_START as u8;
        partial_start[2] = 0;
        partial_start[3..7].copy_from_slice(&old_etag.to_be_bytes());
        partial_start[7..11].copy_from_slice(&new_etag.to_be_bytes());
        partial_start[11..13].copy_from_slice(&8u16.to_be_bytes());
        partial_start[13..15].copy_from_slice(&2u16.to_be_bytes());
        partial_start[15..17].copy_from_slice(&8u16.to_be_bytes());
        partial_start[17..19].copy_from_slice(&4u16.to_be_bytes());
        let p_start = device.on_request(conn, &partial_start[..19]).unwrap();
        assert!(p_start.is_ack());
        assert!(p_start.begin_frame_pending);
        assert_eq!(
            p_start.partial_rect,
            Some(PartialRect {
                x: 8,
                y: 2,
                w: 8,
                h: 4
            })
        );
        let p_data = [
            0,
            wire::CMD_DIRECT_WRITE_DATA as u8,
            0x55,
            0x55,
            0x55,
            0x55,
            0xAA,
            0xAA,
            0xAA,
            0xAA,
        ];
        assert!(device.on_request(conn, &p_data).unwrap().is_ack());
        let p_end = [
            0,
            wire::CMD_DIRECT_WRITE_END as u8,
            DirectRefreshMode::Partial as u8,
        ];
        let p_end_reply = device.on_request(conn, &p_end).unwrap();
        assert!(p_end_reply.refresh_pending);
        assert_eq!(p_end_reply.refresh_mode, RefreshMode::Partial);
    }

    #[test]
    fn display_configuration_frame_len_supports_mono_gray4_and_spectra6() {
        let base = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        assert_eq!(base.frame_len(), Some(48_000));
        let gray4 = DisplayConfiguration {
            color_scheme: wire::ColorScheme::Gray4 as u8,
            ..base
        };
        assert_eq!(gray4.frame_len(), Some(96_000));
        let spectra6 = DisplayConfiguration {
            color_scheme: wire::ColorScheme::Bwgbry as u8,
            ..base
        };
        assert_eq!(spectra6.frame_len(), Some(192_000));
    }

    #[test]
    fn display_configuration_from_blob_or_parses_and_falls_back() {
        use od_proto::config::encode_config;
        use od_proto::generated::tlv_schema::DisplayConfig;

        let fallback = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };

        assert_eq!(
            DisplayConfiguration::from_blob_or(&[0xFF, 0x00], fallback),
            fallback
        );

        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Gray4 as u8);
        disp.set_partial_update_support(1);

        let mut pkts = [0u8; 64];
        pkts[0] = 0;
        pkts[1] = DisplayConfig::<()>::ID;
        pkts[2..2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        let mut blob = [0u8; 128];
        let len = encode_config(&pkts[..2 + disp.as_bytes().len()], &mut blob).unwrap();

        assert_eq!(
            DisplayConfiguration::from_blob_or(&blob[..len], fallback),
            DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: wire::ColorScheme::Gray4 as u8,
                supports_partial: true,
            }
        );

        disp.set_pixel_width(0);
        pkts[2..2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        let len_zero = encode_config(&pkts[..2 + disp.as_bytes().len()], &mut blob).unwrap();
        assert_eq!(
            DisplayConfiguration::from_blob_or(&blob[..len_zero], fallback),
            fallback
        );
    }

    #[test]
    fn device_core_handles_drive_write_start_for_gray4_on_1bpp_default() {
        use od_proto::config::encode_config;
        use od_proto::direct::{DirectRefreshMode, DirectTransfer, DriveStartConfig};
        use od_proto::generated::tlv_schema::DisplayConfig;

        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);
        disp.set_partial_update_support(1);

        let mut pkts = [0u8; 1024];
        let mut pos = 0usize;
        pkts[pos] = 0;
        pkts[pos + 1] = DisplayConfig::<()>::ID;
        pos += 2;
        pkts[pos..pos + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        pos += disp.as_bytes().len();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts[pos] = pkt.number;
            pkts[pos + 1] = pkt.id;
            pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pos += 4;
            pkts[pos..pos + pkt.body.len()].copy_from_slice(pkt.body);
            pos += pkt.body.len();
        }
        let mut config_blob = [0u8; 1280];
        let cfg_len = encode_config(&pkts[..pos], &mut config_blob).unwrap();

        let mono_display = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut core = DeviceCore::<96_000>::new(mono_display).unwrap();

        let mut tx = DirectTransfer::new();
        let mut req = [0u8; 32];
        let bad_len = tx
            .start_drive(
                DriveStartConfig {
                    mode: 9,
                    refresh: DirectRefreshMode::Full,
                    flags: 0,
                    reserved: 0,
                    old_etag: None,
                    rect: None,
                    uncompressed_size: None,
                },
                &[],
                &mut req,
            )
            .unwrap();
        let (bad_reply, _) = core
            .handle_drive_write_start(&req[..bad_len], &config_blob[..cfg_len])
            .unwrap();
        assert_eq!(
            bad_reply.response(),
            &[
                wire::RESP_NACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                wire::OD_ERR_DRIVE_BAD_MODE as u8,
                9
            ]
        );

        let mut tx2 = DirectTransfer::new();
        let ok_len = tx2
            .start_drive(
                DriveStartConfig {
                    mode: 2,
                    refresh: DirectRefreshMode::Full,
                    flags: 0,
                    reserved: 0,
                    old_etag: None,
                    rect: None,
                    uncompressed_size: None,
                },
                &[],
                &mut req,
            )
            .unwrap();
        let (ok_reply, offset) = core
            .handle_drive_write_start(&req[..ok_len], &config_blob[..cfg_len])
            .unwrap();
        assert_eq!(offset, ok_len);
        assert!(ok_reply.begin_frame_pending);
        assert_eq!(ok_reply.drive_mode, Some(2));
        assert_eq!(
            ok_reply.active_display.map(|d| d.color_scheme),
            Some(wire::ColorScheme::Gray4 as u8)
        );
        assert_eq!(
            ok_reply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                2,
                1,
                0x7f
            ]
        );
    }

    #[test]
    fn device_core_handles_pipelined_drive_write_start_data_and_end_for_gray4_on_1bpp_default() {
        use od_proto::config::encode_config;
        use od_proto::direct::{DirectRefreshMode, DriveStartConfig};
        use od_proto::generated::tlv_schema::DisplayConfig;
        use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeTransfer};

        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);
        disp.set_partial_update_support(1);

        let mut pkts = [0u8; 1024];
        let mut pos = 0usize;
        pkts[pos] = 0;
        pkts[pos + 1] = DisplayConfig::<()>::ID;
        pos += 2;
        pkts[pos..pos + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        pos += disp.as_bytes().len();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts[pos] = pkt.number;
            pkts[pos + 1] = pkt.id;
            pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pos += 4;
            pkts[pos..pos + pkt.body.len()].copy_from_slice(pkt.body);
            pos += pkt.body.len();
        }
        let mut config_blob = [0u8; 1280];
        let cfg_len = encode_config(&pkts[..pos], &mut config_blob).unwrap();

        let mono_display = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut core = DeviceCore::<96_000>::new(mono_display).unwrap();

        let mut tx = PipeTransfer::new();
        let mut req = [0u8; 256];
        let total_size = 96_000u32;
        let start_len = tx
            .start_drive_pipelined(
                DriveStartConfig {
                    mode: 2,
                    refresh: DirectRefreshMode::Full,
                    flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
                    reserved: 0,
                    old_etag: None,
                    rect: None,
                    uncompressed_size: None,
                },
                total_size,
                wire::PIPE_MAX_FRAME as u16,
                &mut req,
            )
            .unwrap();

        let (start_reply, offset) = core
            .handle_drive_write_start(&req[..start_len], &config_blob[..cfg_len])
            .unwrap();
        assert_eq!(offset, start_len);
        assert!(start_reply.begin_frame_pending);
        assert_eq!(start_reply.drive_mode, Some(2));
        assert_eq!(
            start_reply.active_display.map(|d| d.color_scheme),
            Some(wire::ColorScheme::Gray4 as u8)
        );
        let ev = tx.handle_frame(start_reply.response()).unwrap();
        assert!(matches!(ev, PipeEvent::Negotiated(_)));

        let mut received = 0usize;
        let chunk_payload = [0xA5u8; 240];
        let mut sent = 0usize;
        while sent < total_size as usize {
            let n = (total_size as usize - sent).min(chunk_payload.len());
            let (_idx, frame_len) = tx.next_data_frame(&chunk_payload[..n], &mut req).unwrap();
            let reply = core
                .on_request_with_sink(&req[..frame_len], |_, data| {
                    received += data.len();
                })
                .unwrap();
            if !reply.response().is_empty() {
                let ev = tx.handle_frame(reply.response()).unwrap();
                assert!(matches!(ev, PipeEvent::Acked(_)));
            }
            sent += n;
        }
        assert_eq!(received, total_size as usize);

        let end_len = tx
            .encode_end(PipeRefreshMode::Full, None, &mut req)
            .unwrap();
        let end_reply = core
            .on_request_with_sink(&req[..end_len], |_, _| {})
            .unwrap();
        assert!(end_reply.refresh_pending);
        assert_eq!(
            tx.handle_frame(end_reply.response()),
            Ok(PipeEvent::EndAcked)
        );
    }

    #[test]
    fn all_upstream_mono_partial_presets_require_old_and_new_planes_in_drive_start() {
        use od_proto::config::{encode_config, FlexEnvelope};
        use od_proto::direct::{DirectRefreshMode, DriveStartConfig};
        use od_proto::drive_modes::ConfiguredDriveMode;
        use od_proto::generated::tlv_schema::DisplayConfig;
        use od_proto::pipe::PipeTransfer;

        let mut mono_partial_count = 0usize;
        for preset in crate::generated::drive_presets::ALL_PRESETS {
            let mut pkts = [0u8; 4096];
            let mut pos = 0usize;
            let mut disp = DisplayConfig::zeroed();
            disp.set_pixel_width(preset.width);
            disp.set_pixel_height(preset.height);
            disp.set_color_scheme(preset.color_scheme);
            disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
            pkts[pos] = 0;
            pkts[pos + 1] = DisplayConfig::<()>::ID;
            pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
            pos += 2 + disp.as_bytes().len();
            for pkt in preset.packets {
                pkts[pos] = pkt.number;
                pkts[pos + 1] = pkt.id;
                pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
                pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
                pos += 4 + pkt.body.len();
            }
            let mut blob = [0u8; 4096];
            let len = encode_config(&pkts[..pos], &mut blob).unwrap();
            let env = FlexEnvelope::parse(&blob[..len]).unwrap();

            for item in env
                .tlvs()
                .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
            {
                let (_, mode) = item.unwrap();
                let name = mode.mode_name();
                let is_mono_partial = preset.color_scheme == wire::ColorScheme::Mono as u8
                    && name.starts_with(b"partial");
                let meta = ConfiguredDriveMode::from_flex(&env, 0, mode.mode_index())
                    .unwrap()
                    .unwrap();
                if is_mono_partial {
                    mono_partial_count += 1;
                    assert!(
                        meta.requires_old_and_new_planes(),
                        "preset {} mode {} must require old+new planes",
                        preset.name,
                        mode.mode_index()
                    );
                    assert_eq!(meta.image_count(), 2);
                } else if name.starts_with(b"full") || name.starts_with(b"gray4") {
                    assert!(
                        !meta.requires_old_and_new_planes(),
                        "preset {} mode {} must not require old+new planes",
                        preset.name,
                        mode.mode_index()
                    );
                }
            }
        }
        assert!(
            mono_partial_count >= 9,
            "expected all 9 upstream mono partial presets, found {mono_partial_count}"
        );

        // Verify X4 (EP426_800X480) mode 1 ("partial") in handle_drive_write_start expects 96,000 B.
        let mut pkts = [0u8; 2048];
        let mut pos = 0usize;
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);
        disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
        pkts[pos] = 0;
        pkts[pos + 1] = DisplayConfig::<()>::ID;
        pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        pos += 2 + disp.as_bytes().len();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts[pos] = pkt.number;
            pkts[pos + 1] = pkt.id;
            pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
            pos += 4 + pkt.body.len();
        }
        let mut blob = [0u8; 2048];
        let len = encode_config(&pkts[..pos], &mut blob).unwrap();

        let mut core = DeviceCore::<96_000>::new(DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        })
        .unwrap();
        let mut req = [0u8; 300];
        let mut tx = PipeTransfer::new();
        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Partial,
            flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        // 1 plane (48,000 B) is rejected/fails size mismatch; 2 planes (96,000 B) succeeds.
        let start_len = tx
            .start_drive_pipelined(cfg, 96_000, 244, &mut req)
            .unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..start_len], &blob[..len])
            .unwrap();
        assert!(
            reply.begin_frame_pending,
            "unexpected reply={:02x?}",
            reply.response()
        );
        assert_eq!(reply.drive_mode, Some(1));
    }

    #[test]
    fn committed_etag_syncs_across_direct_and_pipe_and_survives_failed_start() {
        use od_proto::direct::{DirectRefreshMode, DirectTransfer};
        use od_proto::pipe::{PipeRefreshMode, PipeStartConfig, PipeTransfer};

        let disp = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut core = DeviceCore::<64>::new(disp).unwrap();
        let frame = [0xAAu8; 16];
        let mut req = [0u8; 64];

        // 1) Full Direct upload with etag = 0x1234_5678.
        let mut direct = DirectTransfer::new();
        let n = direct.start_direct(None, &[], &mut req).unwrap();
        let r = core.on_request(&req[..n]).unwrap();
        direct.handle_frame(r.response()).unwrap();
        let n = direct.encode_data(&frame, &mut req).unwrap();
        core.on_request(&req[..n]).unwrap();
        let n = direct
            .encode_end(DirectRefreshMode::Full, Some(0x1234_5678), &mut req)
            .unwrap();
        let r = core.on_request(&req[..n]).unwrap();
        assert!(r.refresh_pending);
        core.complete_refresh(true).unwrap();

        // 2) Pipe partial upload using the etag committed by Direct MUST succeed.
        let mut pipe = PipeTransfer::new();
        let n = pipe
            .start(
                PipeStartConfig {
                    flags: wire::PIPE_FLAG_PARTIAL as u8,
                    req_window: 4,
                    req_ack_every: 1,
                    client_max_frame: 64,
                    total_size: 16,
                    partial: Some(od_proto::pipe::PipePartial {
                        old_etag: 0x1234_5678,
                        x: 0,
                        y: 0,
                        w: 8,
                        h: 8,
                    }),
                },
                &mut req,
            )
            .unwrap();
        let r = core.on_request(&req[..n]).unwrap();
        assert!(r.begin_frame_pending);
        pipe.handle_frame(r.response()).unwrap();
        let (_idx, n) = pipe.next_data_frame(&[0x55u8; 16], &mut req).unwrap();
        let r = core.on_request(&req[..n]).unwrap();
        if !r.response().is_empty() {
            pipe.handle_frame(r.response()).unwrap();
        }
        let n = pipe
            .encode_end(PipeRefreshMode::Partial, Some(0x9988_7766), &mut req)
            .unwrap();
        let r = core.on_request(&req[..n]).unwrap();
        assert!(r.refresh_pending);
        core.complete_refresh(true).unwrap();

        // 3) Direct partial start with the etag committed by Pipe MUST succeed.
        let mut partial_req = [0u8; 19];
        partial_req[0] = 0x00;
        partial_req[1] = wire::CMD_PARTIAL_WRITE_START as u8;
        partial_req[2] = 0; // uncompressed
        partial_req[3..7].copy_from_slice(&0x9988_7766u32.to_be_bytes());
        partial_req[7..11].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        partial_req[11..13].copy_from_slice(&0u16.to_be_bytes());
        partial_req[13..15].copy_from_slice(&0u16.to_be_bytes());
        partial_req[15..17].copy_from_slice(&8u16.to_be_bytes());
        partial_req[17..19].copy_from_slice(&8u16.to_be_bytes());
        let (r, _) = core.handle_direct_or_partial_start(&partial_req).unwrap();
        assert!(r.begin_frame_pending);
        core.reset();

        // 4) Invalid partial flags via begin_start_header MUST emit 3-byte scoped PartialNack.
        partial_req[2] = 0x80; // invalid flag bit
        let (r, _) = core.handle_direct_or_partial_start(&partial_req).unwrap();
        assert_eq!(r.response().len(), 3);
        assert_eq!(r.response()[0], wire::RESP_NACK as u8);
        assert_eq!(r.response()[1], wire::CMD_PARTIAL_WRITE_START as u8);
        assert_eq!(r.response()[2], wire::OD_ERR_PARTIAL_FLAGS as u8);
    }

    #[test]
    fn drive_write_start_validates_rect_and_temp_range_and_echoes_live_temp() {
        use od_proto::config::encode_config;
        use od_proto::direct::{DirectRefreshMode, DirectTransfer, DriveStartConfig};
        use od_proto::generated::tlv_schema::DisplayConfig;
        use od_proto::pipe::PipeTransfer;

        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(800);
        disp.set_pixel_height(480);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);
        disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);

        let mut pkts = [0u8; 2048];
        let mut pos = 0usize;
        pkts[pos] = 0;
        pkts[pos + 1] = DisplayConfig::<()>::ID;
        pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        pos += 2 + disp.as_bytes().len();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            pkts[pos] = pkt.number;
            pkts[pos + 1] = pkt.id;
            pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
            // Enable OD_DRIVE_MODE_FLAG_AREA + align=8 on mode 1's 4-byte extension tail
            // so CMD_DRIVE_WRITE_START rect validation can exercise accepted + OOB + alignment paths.
            if pkt.id == 0xAE && pkt.body[1] == 1 {
                let ext_start = pos + 4 + pkt.body.len() - 4;
                pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] =
                    (wire::OD_DRIVE_MODE_FLAG_AREA | wire::OD_DRIVE_MODE_FLAG_FAST) as u8;
            }
            // Make mode 2 (gray4, temp 15..30°C) use DriveTempPolicy::Reject (2) to test gating.
            if pkt.id == 0xAE && pkt.body[1] == 2 {
                pkts[pos + 4 + 18] = wire::DriveTempPolicy::Reject as u8;
            }
            pos += 4 + pkt.body.len();
        }
        let mut blob = [0u8; 2048];
        let len = encode_config(&pkts[..pos], &mut blob).unwrap();

        let mut core = DeviceCore::<96_000>::new(DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        })
        .unwrap();
        core.set_temperature_c(22);

        let mut req = [0u8; 300];
        let mut tx = PipeTransfer::new();

        // 1) Valid pipelined rect on mode 1 succeeds and echoes live temp (22°C).
        let valid_rect = PartialRect {
            x: 8,
            y: 0,
            w: 80,
            h: 40,
        };
        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Partial,
            flags: (wire::DRIVE_WRITE_FLAG_PIPELINED | wire::DRIVE_WRITE_FLAG_RECT) as u8,
            reserved: 0,
            old_etag: None,
            rect: Some(valid_rect),
            uncompressed_size: None,
        };
        let n = tx.start_drive_pipelined(cfg, 800, 244, &mut req).unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(
            reply.begin_frame_pending,
            "unexpected reply={:02x?}",
            reply.response()
        );
        assert_eq!(reply.partial_rect, Some(valid_rect));
        assert_eq!(
            reply.active_display.map(|d| (d.width, d.height)),
            Some((800, 480)),
            "active_display must retain full panel dimensions for Window mirror/Fill"
        );
        assert_eq!(reply.response()[4], 22u8); // live temp_c echoed in ACK
                                               // Complete the full pipelined rect lifecycle: START -> DATA -> END -> REFRESHED.
        tx.handle_frame(reply.response()).unwrap();
        let mut sent = 0usize;
        let payload = [0xAAu8; 800];
        while sent < payload.len() {
            let chunk = (payload.len() - sent).min(240);
            let (_idx, frame_len) = tx
                .next_data_frame(&payload[sent..sent + chunk], &mut req)
                .unwrap();
            let r = core.on_request(&req[..frame_len]).unwrap();
            if !r.response().is_empty() {
                tx.handle_frame(r.response()).unwrap();
            }
            sent += chunk;
        }
        if core.has_pending_sack() {
            let mut sack = [0u8; 64];
            let s_len = core.encode_idle_sack(&mut sack).unwrap();
            tx.handle_frame(&sack[..s_len]).unwrap();
        }
        // Sender must reject absent or zero new_etag for a pipelined rect before transmitting END.
        assert!(tx
            .encode_end(od_proto::pipe::PipeRefreshMode::Partial, None, &mut req)
            .is_err());
        assert!(tx
            .encode_end(od_proto::pipe::PipeRefreshMode::Partial, Some(0), &mut req)
            .is_err());
        // Valid non-zero new_etag succeeds through END -> complete_refresh(true).
        let end_len = tx
            .encode_end(
                od_proto::pipe::PipeRefreshMode::Partial,
                Some(0x55AA_1234),
                &mut req,
            )
            .unwrap();
        let r_end = core.on_request(&req[..end_len]).unwrap();
        assert!(r_end.refresh_pending);
        tx.handle_frame(r_end.response()).unwrap();
        let r_done = core.complete_refresh(true).unwrap();
        tx.handle_frame(r_done.response()).unwrap();

        // 2) OOB rect on mode 1 is rejected with OD_ERR_DRIVE_BAD_SIZE.
        let mut tx_bad = PipeTransfer::new();
        let mut bad_cfg = cfg;
        bad_cfg.rect = Some(PartialRect {
            x: 760,
            y: 0,
            w: 80,
            h: 40,
        });
        let n = tx_bad
            .start_drive_pipelined(bad_cfg, 800, 244, &mut req)
            .unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(!reply.begin_frame_pending);
        assert_eq!(reply.response()[0], wire::RESP_NACK as u8);
        assert_eq!(reply.response()[2], wire::OD_ERR_DRIVE_BAD_SIZE as u8);

        // 3) Out-of-range temperature (10°C < 15°C) on mode 2 with Reject policy returns OD_ERR_DRIVE_TEMP_RANGE.
        core.set_temperature_c(10);
        let mut tx_cold = PipeTransfer::new();
        let cold_cfg = DriveStartConfig {
            mode: 2,
            refresh: DirectRefreshMode::Full,
            flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let n = tx_cold
            .start_drive_pipelined(cold_cfg, 96_000, 244, &mut req)
            .unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(!reply.begin_frame_pending);
        assert_eq!(reply.response()[0], wire::RESP_NACK as u8);
        assert_eq!(reply.response()[2], wire::OD_ERR_DRIVE_TEMP_RANGE as u8);

        // 4) FullFrameOnly mode (mode 0 with OD_DRIVE_MODE_FLAG_AREA but no Window escape):
        // accepts full-panel rect (0, 0, 800, 480) and rejects smaller aligned sub-rect on both
        // direct and pipelined starts.
        let mut ff_pkts = [0u8; 2048];
        let mut ff_pos = 0usize;
        ff_pkts[ff_pos] = 0;
        ff_pkts[ff_pos + 1] = DisplayConfig::<()>::ID;
        ff_pkts[ff_pos + 2..ff_pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        ff_pos += 2 + disp.as_bytes().len();
        for pkt in crate::generated::drive_presets::EP426_800X480.packets {
            ff_pkts[ff_pos] = pkt.number;
            ff_pkts[ff_pos + 1] = pkt.id;
            let extra_ext = if pkt.id == 0xAE && pkt.body[1] == 0 {
                // Mode 0 has no extension tail and no Window escape: appending an 8-byte v1
                // extension tail with OD_DRIVE_MODE_FLAG_AREA + align=8 makes it FullFrameOnly.
                8usize
            } else {
                0usize
            };
            let body_len = pkt.body.len() + extra_ext;
            ff_pkts[ff_pos + 2..ff_pos + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
            ff_pkts[ff_pos + 4..ff_pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
            if extra_ext == 8 {
                let ext_start = ff_pos + 4 + pkt.body.len();
                ff_pkts[ext_start..ext_start + 8].fill(0);
                ff_pkts[ext_start] = wire::OD_DRIVE_MODE_EXT_VERSION as u8;
                ff_pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] =
                    wire::OD_DRIVE_MODE_FLAG_AREA as u8;
                ff_pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_ALIGN as usize] = 8;
            }
            ff_pos += 4 + body_len;
        }
        let mut ff_blob = [0u8; 2048];
        let ff_len = encode_config(&ff_pkts[..ff_pos], &mut ff_blob).unwrap();

        let sub_rect = PartialRect {
            x: 0,
            y: 0,
            w: 80,
            h: 40,
        };
        let full_rect = PartialRect {
            x: 0,
            y: 0,
            w: 800,
            h: 480,
        };
        for &(pipelined, flags) in &[
            (false, wire::DRIVE_WRITE_FLAG_RECT as u8),
            (
                true,
                (wire::DRIVE_WRITE_FLAG_PIPELINED | wire::DRIVE_WRITE_FLAG_RECT) as u8,
            ),
        ] {
            let sub_cfg = DriveStartConfig {
                mode: 0,
                refresh: DirectRefreshMode::Full,
                flags,
                reserved: 0,
                old_etag: None,
                rect: Some(sub_rect),
                uncompressed_size: None,
            };
            let n = if pipelined {
                let mut tx = PipeTransfer::new();
                tx.start_drive_pipelined(sub_cfg, 400, 244, &mut req)
                    .unwrap()
            } else {
                let mut tx = DirectTransfer::new();
                tx.start_drive(sub_cfg, &[], &mut req).unwrap()
            };
            let (reply, _) = core
                .handle_drive_write_start(&req[..n], &ff_blob[..ff_len])
                .unwrap();
            assert!(!reply.begin_frame_pending);
            assert_eq!(reply.response()[0], wire::RESP_NACK as u8);
            assert_eq!(reply.response()[2], wire::OD_ERR_DRIVE_BAD_SIZE as u8);

            let full_cfg = DriveStartConfig {
                rect: Some(full_rect),
                ..sub_cfg
            };
            let n = if pipelined {
                let mut tx = PipeTransfer::new();
                tx.start_drive_pipelined(full_cfg, 48_000, 244, &mut req)
                    .unwrap()
            } else {
                let mut tx = DirectTransfer::new();
                tx.start_drive(full_cfg, &[], &mut req).unwrap()
            };
            let (reply, _) = core
                .handle_drive_write_start(&req[..n], &ff_blob[..ff_len])
                .unwrap();
            assert!(reply.begin_frame_pending);
            assert_eq!(reply.response()[0], wire::RESP_ACK as u8);
            core.reset();
        }
    }

    #[test]
    fn pipelined_drive_rect_receiver_rejects_absent_and_zero_etag_sync_and_async() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};
        use od_proto::direct::{DirectRefreshMode, DriveStartConfig};
        use od_proto::direct_receiver::NoInflater;
        use od_proto::pipe::PipeTransfer;
        use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

        fn poll_ready<F: Future>(fut: F) -> F::Output {
            let mut fut = pin!(fut);
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(out) => out,
                Poll::Pending => panic!("unexpected Pending"),
            }
        }

        let mut req = [0u8; 64];
        let mut resp = [0u8; 64];
        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Partial,
            flags: (wire::DRIVE_WRITE_FLAG_PIPELINED | wire::DRIVE_WRITE_FLAG_RECT) as u8,
            reserved: 0,
            old_etag: None,
            rect: Some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 8,
            }),
            uncompressed_size: None,
        };
        let mut tx = PipeTransfer::new();
        let _ = tx.start_drive_pipelined(cfg, 8, 64, &mut req).unwrap();

        // Build raw CMD_DIRECT_WRITE_END frames (used by drive-pipelined transfers) with
        // absent ETag (3 bytes) and zero ETag (7 bytes).
        let end_absent = [0x00u8, wire::CMD_DIRECT_WRITE_END as u8, 1];
        let end_zero = [0x00u8, wire::CMD_DIRECT_WRITE_END as u8, 1, 0, 0, 0, 0];

        let rx_cfg = PipeReceiverConfig {
            panel_width: 8,
            panel_height: 8,
            expected_frame_bytes: 8,
            supports_compression: false,
            supports_partial: true,
            max_window: 8,
            max_ack_every: 1,
            max_frame: 64,
            supports_selective_repeat: true,
            is_1bpp: true,
            initial_etag: None,
        };

        // Sync receiver path: both absent and zero new_etag must NACK.
        let mut reorder_buf = [0u8; 512];
        for bad_end in [&end_absent[..], &end_zero[..]] {
            let mut rx = PipeReceiver::new(rx_cfg).unwrap();
            let mut inf = NoInflater;
            let mut tx_local = PipeTransfer::new();
            let _ = tx_local
                .start_drive_pipelined(cfg, 8, 64, &mut req)
                .unwrap();
            let o = rx
                .begin_drive_pipelined(cfg, 1, 8, 25, &mut inf, &mut resp)
                .unwrap();
            tx_local.handle_frame(&resp[..o.reply_len]).unwrap();
            let (_idx, d_len) = tx_local.next_data_frame(&[0x55u8; 8], &mut req).unwrap();
            let mut sink = |_off: u32, _bytes: &[u8]| Ok::<(), ()>(());
            rx.handle_frame(
                &req[..d_len],
                &mut inf,
                &mut reorder_buf,
                &mut resp,
                &mut sink,
            )
            .unwrap();
            let end_out = rx
                .handle_frame(bad_end, &mut inf, &mut reorder_buf, &mut resp, &mut sink)
                .unwrap();
            assert!(!matches!(
                end_out.event,
                PipeReceiveEvent::RefreshRequested { .. }
            ));
            assert!(end_out.reply_len >= 2);
            assert_eq!(resp[0], wire::RESP_NACK as u8);
        }

        // Async receiver path: both absent and zero new_etag must NACK.
        let mut chunk_buf = [0u8; 64];
        for bad_end in [&end_absent[..], &end_zero[..]] {
            let mut rx = PipeReceiver::new(rx_cfg).unwrap();
            let mut inf = NoInflater;
            let mut tx_local = PipeTransfer::new();
            let _ = tx_local
                .start_drive_pipelined(cfg, 8, 64, &mut req)
                .unwrap();
            let o = rx
                .begin_drive_pipelined(cfg, 1, 8, 25, &mut inf, &mut resp)
                .unwrap();
            tx_local.handle_frame(&resp[..o.reply_len]).unwrap();
            let (_idx, d_len) = tx_local.next_data_frame(&[0x55u8; 8], &mut req).unwrap();
            poll_ready(rx.handle_frame_async(
                &req[..d_len],
                &mut inf,
                &mut reorder_buf,
                &mut resp,
                &mut chunk_buf,
                |_off: u32, _bytes: &[u8]| async { Ok::<(), ()>(()) },
            ))
            .unwrap();
            let end_out = poll_ready(rx.handle_frame_async(
                bad_end,
                &mut inf,
                &mut reorder_buf,
                &mut resp,
                &mut chunk_buf,
                |_off: u32, _bytes: &[u8]| async { Ok::<(), ()>(()) },
            ))
            .unwrap();
            assert!(!matches!(
                end_out.event,
                PipeReceiveEvent::RefreshRequested { .. }
            ));
            assert!(end_out.reply_len >= 2);
            assert_eq!(resp[0], wire::RESP_NACK as u8);
        }
    }

    #[test]
    fn shared_inflater_is_unavailable_during_active_upload() {
        let cfg = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut dev = SharedDevice::<16>::new(cfg).unwrap();
        let gen = dev.connect().unwrap();
        assert!(dev.inflater_mut().is_some());

        let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
        let reply = dev.on_request(gen, &start).unwrap();
        assert!(reply.is_ack());
        assert!(dev.is_upload_active());
        assert!(dev.inflater_mut().is_none());

        assert!(dev.abort_upload(gen));
        assert!(!dev.is_upload_active());
        assert!(dev.inflater_mut().is_some());
    }

    #[cfg(feature = "bounded-inflate")]
    #[test]
    fn drive_write_start_for_compressed_mode_does_not_clobber_active_compressed_upload() {
        extern crate alloc;
        use alloc::vec::Vec;
        use od_proto::config::encode_config;
        use od_proto::direct::{DirectRefreshMode, DirectTransfer, DriveStartConfig};
        use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};

        // Build a minimal Flex config with one DisplayConfig (8x8 Mono) and one compressed DisplayMode (index 0).
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(8);
        disp.set_pixel_height(8);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);

        let raw_seq = [
            1u8,
            0x24,
            0x00,
            wire::DriveSeqEscape::Image as u8,
            0x00,
            0x00,
        ];
        let mut comp_seq = Vec::new();
        comp_seq.push(0x01); // stored raw DEFLATE block
        let slen = raw_seq.len() as u16;
        comp_seq.extend_from_slice(&slen.to_le_bytes());
        comp_seq.extend_from_slice(&(!slen).to_le_bytes());
        comp_seq.extend_from_slice(&raw_seq);

        let mut mode_body = Vec::new();
        mode_body.push(0); // instance_number
        mode_body.push(0); // mode_index
        let mut name = [0u8; 12];
        name[..4].copy_from_slice(b"full");
        mode_body.extend_from_slice(&name);
        mode_body.push(wire::ColorScheme::Mono as u8);
        mode_body.push(1); // passes
        mode_body.extend_from_slice(&[0u8; 3]);
        mode_body.extend_from_slice(&[0xFF; 8]);
        mode_body.extend_from_slice(&[0u8; 8]);
        let wire_seq_len = (comp_seq.len() as u16) | 0x8000;
        mode_body.extend_from_slice(&wire_seq_len.to_le_bytes());
        mode_body.extend_from_slice(&comp_seq);

        let mut pkts = Vec::new();
        pkts.push(0);
        pkts.push(DisplayConfig::<()>::ID);
        pkts.extend_from_slice(disp.as_bytes());
        pkts.push(0);
        pkts.push(DisplayMode::ID);
        pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(&mode_body);
        let mut cfg_buf = [0u8; 256];
        let cfg_len = encode_config(&pkts, &mut cfg_buf).unwrap();

        // Build a valid zlib-wrapped stored stream for an 8-byte frame (split across 2 BLE writes).
        // Use CINFO=1 (512 B window, 0x18 0x19) so BoundedZlibInflater accepts it.
        let payload = [0xA5u8; 8];
        let mut zlib = Vec::new();
        zlib.extend_from_slice(&[0x18, 0x19]);
        zlib.push(0x01); // BFINAL=1, BTYPE=00
        let plen = payload.len() as u16;
        zlib.extend_from_slice(&plen.to_le_bytes());
        zlib.extend_from_slice(&(!plen).to_le_bytes());
        zlib.extend_from_slice(&payload);
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in &payload {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

        let dcfg = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let mut core = DeviceCore::<64>::new(dcfg).unwrap();
        let mut out = [0u8; 8];
        let mut written = 0usize;
        let mut start = Vec::new();
        start.extend_from_slice(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
        start.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        start.extend_from_slice(&zlib[..6]);
        let r0 = core
            .on_request_with_sink(&start, |off, chunk| {
                out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();
            })
            .unwrap();
        assert!(r0.is_ack());

        // Interleave a CMD_DRIVE_WRITE_START naming the compressed DisplayMode: must NACK with
        // OD_ERR_DRIVE_PANEL_BUSY without clobbering core.inflater.
        let mut tx = DirectTransfer::new();
        let mut drive_req = [0u8; 32];
        let drive_len = tx
            .start_drive(
                DriveStartConfig {
                    mode: 0,
                    refresh: DirectRefreshMode::Full,
                    flags: 0,
                    reserved: 0,
                    old_etag: None,
                    rect: None,
                    uncompressed_size: None,
                },
                &[],
                &mut drive_req,
            )
            .unwrap();
        let mut scratch = [0u8; 256];
        let (drive_reply, _) = core
            .handle_drive_write_start_with_scratch(
                &drive_req[..drive_len],
                &cfg_buf[..cfg_len],
                Some(&mut scratch),
            )
            .unwrap();
        assert!(!drive_reply.is_ack());
        assert_eq!(
            drive_reply.response()[2],
            wire::OD_ERR_DRIVE_PANEL_BUSY as u8
        );

        // Remaining compressed upload data + END must still inflate cleanly to exact payload!
        let mut data_pkt = Vec::new();
        data_pkt.extend_from_slice(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8]);
        data_pkt.extend_from_slice(&zlib[6..]);
        let r1 = core
            .on_request_with_sink(&data_pkt, |off, chunk| {
                out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();
            })
            .unwrap();
        assert!(r1.is_ack());
        let r2 = core
            .on_request_with_sink(&[0x00, wire::CMD_DIRECT_WRITE_END as u8], |off, chunk| {
                out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();
            })
            .unwrap();
        assert!(r2.is_ack());
        assert_eq!(written, payload.len());
        assert_eq!(out, payload);
    }

    #[test]
    fn boot_screen_display_selector_upgrades_mono_when_gray4_supported() {
        let mono = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        assert_eq!(
            mono.for_boot_screen(true).color_scheme,
            wire::ColorScheme::Gray4 as u8
        );
        assert_eq!(
            mono.for_boot_screen(false).color_scheme,
            wire::ColorScheme::Mono as u8
        );

        let bwr = DisplayConfiguration {
            color_scheme: wire::ColorScheme::Bwr as u8,
            ..mono
        };
        assert_eq!(
            bwr.for_boot_screen(true).color_scheme,
            wire::ColorScheme::Bwr as u8
        );
    }

    #[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
    #[test]
    fn compressed_ota_crossing_4k_stage_interrupted_then_display_upload_then_fresh_ota() {
        use crate::ota::{OtaAction, OtaReceiver, OtaSink};
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        use od_ota::sha256::Sha256;
        use od_ota::wire::{
            decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaErrorCode,
            OtaReply, OtaStartRequest, OtaTarget, OTA_FLAG_ZLIB,
        };

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
            }
        }

        // RFC 1950 zlib stream with CINFO=1 (512 B window: CMF=0x18, FLG=0x19) and
        // stored DEFLATE blocks + Adler-32 trailer. Works with BoundedZlibInflater and zlib-rs.
        fn zlib_compress_stored(input: &[u8], out: &mut [u8]) -> usize {
            let mut pos = 0usize;
            out[pos] = 0x18;
            out[pos + 1] = 0x19;
            pos += 2;
            let mut s1: u32 = 1;
            let mut s2: u32 = 0;
            for &b in input {
                s1 = (s1 + u32::from(b)) % 65521;
                s2 = (s2 + s1) % 65521;
            }
            let total_chunks = if input.is_empty() {
                1
            } else {
                input.len().div_ceil(1024)
            };
            for idx in 0..total_chunks {
                let start = idx * 1024;
                let end = (start + 1024).min(input.len());
                let chunk = &input[start..end];
                out[pos] = u8::from(idx + 1 == total_chunks);
                pos += 1;
                let len = chunk.len() as u16;
                out[pos..pos + 2].copy_from_slice(&len.to_le_bytes());
                out[pos + 2..pos + 4].copy_from_slice(&(!len).to_le_bytes());
                pos += 4;
                out[pos..pos + chunk.len()].copy_from_slice(chunk);
                pos += chunk.len();
            }
            let adler = (s2 << 16) | s1;
            out[pos..pos + 4].copy_from_slice(&adler.to_be_bytes());
            pos + 4
        }

        const PAGE_LEN: usize = 4096;
        struct PagedMemOtaSink {
            flash: [u8; 8192],
            stage_len: usize,
            stage_base: usize,
            total_len: usize,
            flushes: usize,
            finished: bool,
            aborted: bool,
        }
        impl PagedMemOtaSink {
            fn new() -> Self {
                Self {
                    flash: [0xFF; 8192],
                    stage_len: 0,
                    stage_base: 0,
                    total_len: 0,
                    flushes: 0,
                    finished: false,
                    aborted: false,
                }
            }
            fn flush_page(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
                if self.stage_len == 0 {
                    return Ok(());
                }
                if stage.len() < PAGE_LEN || self.stage_len > PAGE_LEN {
                    return Err(OtaErrorCode::BadState);
                }
                let end = self.stage_base + self.stage_len;
                self.flash[self.stage_base..end].copy_from_slice(&stage[..self.stage_len]);
                self.stage_base = end;
                self.stage_len = 0;
                self.flushes += 1;
                Ok(())
            }
        }
        impl OtaSink for PagedMemOtaSink {
            fn target(&self) -> Option<OtaTarget> {
                Some(OtaTarget::Nrf52840)
            }
            fn slot_size(&self) -> u32 {
                self.flash.len() as u32
            }
            async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
                self.total_len = total_len as usize;
                self.flash[..self.total_len].fill(0xFF);
                self.stage_len = 0;
                self.stage_base = 0;
                self.flushes = 0;
                self.finished = false;
                self.aborted = false;
                Ok(())
            }
            async fn write_chunk(
                &mut self,
                offset: u32,
                mut data: &[u8],
                stage: &mut [u8],
            ) -> Result<(), OtaErrorCode> {
                if stage.len() < PAGE_LEN || offset as usize != self.stage_base + self.stage_len {
                    return Err(OtaErrorCode::BadState);
                }
                while !data.is_empty() {
                    let take = (PAGE_LEN - self.stage_len).min(data.len());
                    stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
                    self.stage_len += take;
                    data = &data[take..];
                    if self.stage_len == PAGE_LEN {
                        self.flush_page(stage)?;
                    }
                }
                Ok(())
            }
            async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
                self.flush_page(stage)?;
                self.finished = true;
                Ok(())
            }
            async fn abort(&mut self) {
                self.stage_len = 0;
                self.stage_base = 0;
                self.aborted = true;
            }
        }

        let display_cfg = DisplayConfiguration {
            width: 32,
            height: 16,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut dev = SharedDevice::<128>::new(display_cfg).unwrap();
        let gen = dev.connect().unwrap();
        let mut ota_rx = OtaReceiver::default();
        let mut ota_sink = PagedMemOtaSink::new();
        let mut session_scratch = [0u8; PAGE_LEN];
        let mut cmd = [0u8; 256];
        let mut reply = [0u8; 64];

        // 1. Start compressed OTA #1 (5,100 B > 4 KiB stage), cross the 4 KiB page boundary,
        //    leaving >4 KiB flushed + partial tail staged in `session_scratch`, then abort it.
        let mut image1 = [0u8; 5100];
        for (i, b) in image1.iter_mut().enumerate() {
            *b = ((i * 37) ^ 0xA5) as u8;
        }
        let mut z1_buf = [0u8; 5400];
        let z1_len = zlib_compress_stored(&image1, &mut z1_buf);
        let z1 = &z1_buf[..z1_len];
        let mut h1 = Sha256::new();
        h1.update(&image1);
        let req1 = OtaStartRequest {
            total_len: image1.len() as u32,
            sha256: h1.finalize(),
            flags: OTA_FLAG_ZLIB,
            target: OtaTarget::Nrf52840,
        };
        let n = encode_start(&req1, &mut cmd).unwrap();
        let act = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        ));
        assert!(matches!(act, OtaAction::Reply(_)));

        // Feed enough compressed chunks to cross 4 KiB (leaving staged tail bytes), then abort.
        let total_chunks1 = z1.len().div_ceil(200);
        for (seq, chunk) in z1.chunks(200).take(total_chunks1 - 2).enumerate() {
            let n = encode_data(seq as u8, chunk, &mut cmd).unwrap();
            let _ = block_on(ota_rx.handle_frame(
                &cmd[..n],
                &mut ota_sink,
                dev.inflater_mut().unwrap(),
                &mut session_scratch,
                true,
                &mut reply,
            ));
        }
        assert!(
            ota_sink.flushes >= 1,
            "OTA #1 must cross 4 KiB page boundary"
        );
        assert!(
            ota_sink.stage_len > 0,
            "OTA #1 must have partial tail staged"
        );
        assert_eq!(&ota_sink.flash[..PAGE_LEN], &image1[..PAGE_LEN]);

        let n = encode_abort(&mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        )) else {
            panic!("expected abort reply");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::AbortOk);
        assert!(ota_sink.aborted);

        // 2. Run a compressed display upload on the SAME SharedDevice + session_scratch.
        let mut frame_bytes = [0u8; 64];
        for (i, b) in frame_bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(13);
        }
        let mut z_frame_buf = [0u8; 128];
        let z_frame_len = zlib_compress_stored(&frame_bytes, &mut z_frame_buf);
        let z_frame = &z_frame_buf[..z_frame_len];
        let mut display_out = [0u8; 64];
        let mut start_pkt = [0u8; 6];
        start_pkt[0] = 0x00;
        start_pkt[1] = wire::CMD_DIRECT_WRITE_START as u8;
        start_pkt[2..6].copy_from_slice(&(frame_bytes.len() as u32).to_le_bytes());
        let r_start = block_on(dev.on_request_with_async_sink(
            gen,
            &start_pkt,
            &mut session_scratch,
            async |_, _| Ok::<(), ()>(()),
        ))
        .unwrap();
        assert!(r_start.is_ack());
        assert!(
            dev.inflater_mut().is_none(),
            "inflater must be unavailable while display upload owns it"
        );
        for chunk in z_frame.chunks(32) {
            let mut data_pkt = [0u8; 34];
            data_pkt[0] = 0x00;
            data_pkt[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
            data_pkt[2..2 + chunk.len()].copy_from_slice(chunk);
            let r_data = block_on(dev.on_request_with_async_sink(
                gen,
                &data_pkt[..2 + chunk.len()],
                &mut session_scratch,
                async |offset, bytes| {
                    let start = offset as usize;
                    display_out[start..start + bytes.len()].copy_from_slice(bytes);
                    Ok::<(), ()>(())
                },
            ))
            .unwrap();
            assert!(r_data.is_ack());
        }
        let end_pkt = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
        let r_end = block_on(dev.on_request_with_async_sink(
            gen,
            &end_pkt,
            &mut session_scratch,
            async |offset, bytes| {
                let start = offset as usize;
                display_out[start..start + bytes.len()].copy_from_slice(bytes);
                Ok::<(), ()>(())
            },
        ))
        .unwrap();
        assert!(r_end.refresh_pending);
        dev.complete_refresh(gen, true).unwrap();
        assert_eq!(display_out, frame_bytes);
        assert!(dev.inflater_mut().is_some());

        // 3. Run a fresh compressed OTA #2 (5,300 B > 4 KiB) on the SAME device, receiver, and
        //    session_scratch, verifying staged bytes and final SHA-256 digest.
        let mut image2 = [0u8; 5300];
        for (i, b) in image2.iter_mut().enumerate() {
            *b = ((i * 53) ^ 0x5A) as u8;
        }
        let mut z2_buf = [0u8; 5600];
        let z2_len = zlib_compress_stored(&image2, &mut z2_buf);
        let z2 = &z2_buf[..z2_len];
        let mut h2 = Sha256::new();
        h2.update(&image2);
        let req2 = OtaStartRequest {
            total_len: image2.len() as u32,
            sha256: h2.finalize(),
            flags: OTA_FLAG_ZLIB,
            target: OtaTarget::Nrf52840,
        };
        let n = encode_start(&req2, &mut cmd).unwrap();
        let OtaAction::Reply(rlen) = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        )) else {
            panic!("expected Ready reply for OTA #2");
        };
        assert!(matches!(
            decode_reply(&reply[..rlen]).unwrap(),
            OtaReply::Ready(_)
        ));
        for (seq, chunk) in z2.chunks(200).enumerate() {
            let n = encode_data(seq as u8, chunk, &mut cmd).unwrap();
            let _ = block_on(ota_rx.handle_frame(
                &cmd[..n],
                &mut ota_sink,
                dev.inflater_mut().unwrap(),
                &mut session_scratch,
                true,
                &mut reply,
            ));
        }
        let n = encode_finish(&mut cmd).unwrap();
        let OtaAction::RebootAfterReply(rlen) = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        )) else {
            panic!("expected RebootAfterReply for OTA #2");
        };
        assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::FinishOk);
        assert!(ota_sink.finished);
        assert!(ota_sink.flushes >= 2);
        assert_eq!(&ota_sink.flash[..image2.len()], &image2[..]);
    }

    #[test]
    fn display_profile_validate_for_commit_rejects_invalid_and_unapplicable_configs() {
        use od_proto::config::FlexBuilder;
        use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

        let build_blob = |with_display: bool, width: u16, height: u16, scheme: u8| {
            let mut out = [0u8; 256];
            let len = {
                let mut b = FlexBuilder::new(&mut out).unwrap();
                let mut sys = SystemConfig::zeroed();
                sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
                b.push(&sys).unwrap();
                if with_display {
                    let mut disp = DisplayConfig::zeroed();
                    disp.set_pixel_width(width);
                    disp.set_pixel_height(height);
                    disp.set_color_scheme(scheme);
                    b.push(&disp).unwrap();
                }
                b.finish().unwrap().len()
            };
            (out, len)
        };

        // Valid config with Mono display passes at exact capacity (800*480/8 = 48_000 B).
        let (valid, valid_len) = build_blob(true, 800, 480, wire::ColorScheme::Mono as u8);
        let profile = DisplayProfile::validate_for_commit(&valid[..valid_len], 48_000).unwrap();
        assert_eq!(profile.display.width, 800);
        assert_eq!(profile.display.height, 480);

        // One byte below frame capacity is rejected so oversized configs never boot-loop SharedDevice.
        assert!(DisplayProfile::validate_for_commit(&valid[..valid_len], 47_999).is_none());

        // Corrupt FlexTLV CRC is rejected.
        let mut corrupt = valid;
        corrupt[valid_len - 1] ^= 0x01;
        assert!(DisplayProfile::validate_for_commit(&corrupt[..valid_len], 96_000).is_none());

        // Valid FlexTLV missing DisplayConfig is rejected.
        let (no_disp, no_disp_len) = build_blob(false, 0, 0, 0);
        assert!(DisplayProfile::validate_for_commit(&no_disp[..no_disp_len], 96_000).is_none());

        // Zero width or height is rejected.
        let (zero_w, zero_w_len) = build_blob(true, 0, 480, wire::ColorScheme::Mono as u8);
        assert!(DisplayProfile::validate_for_commit(&zero_w[..zero_w_len], 96_000).is_none());
        let (zero_h, zero_h_len) = build_blob(true, 800, 0, wire::ColorScheme::Mono as u8);
        assert!(DisplayProfile::validate_for_commit(&zero_h[..zero_h_len], 96_000).is_none());

        // Unsupported, retired (BwgbrySplit), or mode-only (Bwry16) color schemes are rejected.
        let (bad_scheme, bad_scheme_len) = build_blob(true, 800, 480, 0x7F);
        assert!(
            DisplayProfile::validate_for_commit(&bad_scheme[..bad_scheme_len], 96_000).is_none()
        );
        let (split_scheme, split_len) =
            build_blob(true, 200, 200, wire::ColorScheme::BwgbrySplit as u8);
        assert!(DisplayProfile::validate_for_commit(&split_scheme[..split_len], 96_000).is_none());
        let (bwry16_scheme, bwry16_len) =
            build_blob(true, 200, 200, wire::ColorScheme::Bwry16 as u8);
        assert!(
            DisplayProfile::validate_for_commit(&bwry16_scheme[..bwry16_len], 96_000).is_none()
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_drive_temp_gating_and_conversion() {
        let half_c: i16 = kani::any();
        let converted = temp_c_from_half_c(half_c);
        // Valid sensor conversions must never alias the 0x7f unknown sentinel.
        assert!(converted != 0x7f);
        let expected_whole = half_c / 2;
        if expected_whole < -128 {
            assert_eq!(converted, -128);
        } else if expected_whole > 126 {
            assert_eq!(converted, 126);
        } else {
            assert_eq!(i16::from(converted), expected_whole);
        }
        kani::cover!(expected_whole < -128);
        kani::cover!(expected_whole > 126);
        kani::cover!(expected_whole == 22);

        let temp_c: i8 = kani::any();
        let policy: u8 = kani::any();
        let min_c: i8 = kani::any();
        let max_c: i8 = kani::any();
        let rejected = is_drive_temp_rejected(temp_c, policy, min_c, max_c);

        // Independent wire-level expectation (DriveTempPolicy::Reject == 2, unknown == 0x7f).
        let expect_reject = temp_c != 0x7f
            && policy == 2
            && (min_c != 0 || max_c != 0)
            && (temp_c < min_c || temp_c > max_c);
        assert_eq!(rejected, expect_reject);

        kani::cover!(temp_c == 0x7f && policy == 2 && !rejected);
        kani::cover!(policy == 2 && min_c == 0 && max_c == 0 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 14 && rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 15 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 30 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 31 && rejected);
        kani::cover!(policy != 2 && min_c == 15 && max_c == 30 && temp_c == 10 && !rejected);
    }
}
