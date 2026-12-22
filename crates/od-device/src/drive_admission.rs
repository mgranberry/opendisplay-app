//! Stateless `CMD_DRIVE_WRITE_START` (`0x0085`) admission rules: temperature
//! conversion/policy gating, Flex `DisplayMode` resolution, rectangle bounds,
//! plane-count calculation, and drive-start NACK encoding.
//!
//! Callers ([`crate::transfer_mux::TransferMux`]) only invoke [`admit_drive_write_start`]
//! when the transfer multiplexer is idle, so compressed `DisplayMode` inspection
//! can never clobber an active display upload's inflater state.

use od_proto::direct::DriveStartConfig;
use od_proto::generated::wire_constants as wire;
use od_proto::response::ResponseEncoder;

use crate::display_types::{DeviceError, DeviceReply, DisplayConfiguration, MAX_DEVICE_REPLY_LEN};
use crate::inflater_adapter::DeviceInflater;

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

/// Validated `CMD_DRIVE_WRITE_START` parameters ready for [`crate::transfer_mux::TransferMux`]
/// to hand off to either `DirectReceiver` or `PipeReceiver`.
pub(crate) struct AdmittedDriveStart {
    pub(crate) config: DriveStartConfig,
    pub(crate) passes: u8,
    pub(crate) expected_bytes: u32,
    pub(crate) panel_display: DisplayConfiguration,
    pub(crate) skip_old_plane: bool,
    pub(crate) initial_offset: usize,
    pub(crate) is_pipelined: bool,
}

/// Outcome of validating a `CMD_DRIVE_WRITE_START` request while idle.
pub(crate) enum DriveAdmissionOutcome {
    Admitted(AdmittedDriveStart),
    Rejected(DeviceReply, usize),
}

pub(crate) fn drive_start_nack(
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

/// Decode a `CMD_DRIVE_WRITE_START` frame without touching any mutable transfer state.
pub(crate) fn decode_drive_write_start(
    request: &[u8],
) -> Result<(DriveStartConfig, &[u8], usize), DeviceError> {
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
    Ok((config, initial_data, initial_offset))
}

/// Validate `CMD_DRIVE_WRITE_START` against `config_blob`, live temperature, and
/// board frame capacity. Must only be called when `TransferMux` is idle so
/// `inflater` is unowned.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_drive_write_start(
    config: DriveStartConfig,
    initial_data: &[u8],
    initial_offset: usize,
    request_len: usize,
    config_blob: &[u8],
    temperature_c: i8,
    capacity: usize,
    #[cfg_attr(
        not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
        allow(unused_variables)
    )]
    inflater: &mut DeviceInflater,
    #[cfg_attr(
        not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
        allow(unused_variables)
    )]
    sequence_scratch: Option<&mut [u8]>,
) -> Result<DriveAdmissionOutcome, DeviceError> {
    let Ok(env) = od_proto::config::FlexEnvelope::parse(config_blob) else {
        let (reply, off) =
            drive_start_nack(wire::OD_ERR_DRIVE_NO_CONFIG, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };

    #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
    let mode_meta_res = od_proto::drive_modes::ConfiguredDriveMode::from_flex_with_decoder(
        &env,
        0,
        config.mode,
        inflater,
        sequence_scratch,
    );
    #[cfg(not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))))]
    let mode_meta_res = od_proto::drive_modes::ConfiguredDriveMode::from_flex(&env, 0, config.mode);

    let Ok(Some(mode_meta)) = mode_meta_res else {
        let (reply, off) = drive_start_nack(wire::OD_ERR_DRIVE_BAD_MODE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };

    if is_drive_temp_rejected(
        temperature_c,
        mode_meta.temp_policy(),
        mode_meta.temp_min_c(),
        mode_meta.temp_max_c(),
    ) {
        let (reply, off) =
            drive_start_nack(wire::OD_ERR_DRIVE_TEMP_RANGE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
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
                    od_proto::drive_modes::DriveModeError::EmptyRect => wire::OD_ERR_DRIVE_BAD_ARGS,
                    od_proto::drive_modes::DriveModeError::UnsupportedMode
                    | od_proto::drive_modes::DriveModeError::RectOutOfBounds
                    | od_proto::drive_modes::DriveModeError::RectUnaligned => {
                        wire::OD_ERR_DRIVE_BAD_SIZE
                    }
                };
                let (reply, off) = drive_start_nack(code, config.mode, request_len)?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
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
        let (reply, off) = drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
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
                let (reply, off) =
                    drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request_len)?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
            };
            (two_planes, false)
        }
    } else {
        (base_bytes, false)
    };
    let Ok(expected_u32) = u32::try_from(expected_bytes) else {
        let (reply, off) = drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };
    if expected_bytes > capacity {
        let (reply, off) = drive_start_nack(wire::OD_ERR_DRIVE_BAD_SIZE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    }

    let is_pipelined = config.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0;
    if is_pipelined && !initial_data.is_empty() {
        let (reply, off) =
            drive_start_nack(wire::OD_ERR_DRIVE_UNSUPPORTED, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    }

    Ok(DriveAdmissionOutcome::Admitted(AdmittedDriveStart {
        config,
        passes: mode_meta.passes(),
        expected_bytes: expected_u32,
        panel_display,
        skip_old_plane,
        initial_offset,
        is_pipelined,
    }))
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
