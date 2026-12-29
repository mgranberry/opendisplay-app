//! Core display geometry, reply lifecycle, packet, and sink traits shared across
//! `od-device` transports and board crates.

use od_proto::direct::DirectRefreshMode;
pub use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::PipeRefreshMode;
pub use od_proto::pipe_receiver::PipeLimits;

/// Current client command frames carry a zero-valued leading envelope byte.
/// This is the command envelope prefix, not the protocol major version.
pub(crate) const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0;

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
    /// Offset of accepted DATA within the packed frame.
    pub data_offset: Option<usize>,
    pub active_display: Option<DisplayConfiguration>,
    pub partial_rect: Option<PartialRect>,
    response: [u8; MAX_DEVICE_REPLY_LEN],
    response_len: u8,
    pub refresh_mode: RefreshMode,
    pub drive_mode: Option<u8>,
    pub begin_frame_pending: bool,
    pub refresh_pending: bool,
    pub abort_pending: bool,
    pub image_complete: bool,
    pub pipe_ooo: bool,
    pub pipe_dup: bool,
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
    len: u16,
}

impl DevicePacket {
    pub fn copy_from(packet: &[u8]) -> Result<Self, DeviceError> {
        if packet.len() > MAX_DEVICE_PACKET_LEN {
            return Err(DeviceError::PacketTooLarge);
        }
        let mut owned = Self {
            bytes: [0; MAX_DEVICE_PACKET_LEN],
            len: packet.len() as u16,
        };
        owned.bytes[..packet.len()].copy_from_slice(packet);
        Ok(owned)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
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

/// Outcome of [`crate::SharedDevice::dispatch_upload_start_with_sink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadStartOutcome {
    pub reply: DeviceReply,
    pub deferred_begin_frame: Option<(DisplayConfiguration, Option<PartialRect>)>,
    pub had_inline_data: bool,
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

#[cfg(test)]
mod tests {
    use super::*;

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
