//! Stateless `CMD_DRIVE_WRITE_START` (`0x0085`) admission rules: temperature
//! conversion/policy gating, Flex `DisplayMode` resolution, rectangle bounds,
//! plane-count calculation, and drive-start NACK encoding.
//!
//! Callers ([`crate::transfer_mux::TransferMux`]) only invoke [`admit_drive_write_start`]
//! when the transfer multiplexer is idle, so compressed `DisplayMode` inspection
//! can never clobber an active display upload's inflater state.

use od_proto::direct::{
    DisplayedBaselineState, DriveRegion, DriveStartConfig, VerifiedBaselineClaim,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants as wire;
use od_proto::response::ResponseEncoder;

use crate::display_types::{DeviceError, DeviceReply, DisplayConfiguration, MAX_DEVICE_REPLY_LEN};
use crate::inflater_adapter::DeviceInflater;

/// Sentinel temperature (`0x7f` / `127 °C`) indicating no valid temperature reading
/// in OpenDisplay `CMD_DRIVE_WRITE_START` ACKs and temperature-policy checks.
pub const UNKNOWN_TEMPERATURE_C: i8 = 0x7f;

pub use od_proto::direct::DRIVE_WRITE_FLAG_INLINE_LUT;

/// Outcome of evaluating a `DisplayMode`'s `temp_policy` at
/// `CMD_DRIVE_WRITE_START` (`0x0085`) admission time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveTempDecision {
    /// Proceed with the requested drive mode.
    Allow,
    /// Out of temperature range under `DriveTempPolicy::Substitute` (`1`);
    /// substitute mode `0` if mode `0` exists and its own temperature window
    /// covers `temp_c`, otherwise NACK `OD_ERR_DRIVE_TEMP_RANGE`.
    SubstituteMode0,
    /// Reject immediately with `OD_ERR_DRIVE_TEMP_RANGE` naming the requested mode.
    Reject,
}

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

/// Returns `true` when `temp_c` is covered by `[min_c, max_c]`, when `temp_c`
/// is [`UNKNOWN_TEMPERATURE_C`], or when no temperature window is declared
/// (`min_c == 0 && max_c == 0`).
pub const fn is_drive_temp_in_window(temp_c: i8, min_c: i8, max_c: i8) -> bool {
    temp_c == UNKNOWN_TEMPERATURE_C
        || (min_c == 0 && max_c == 0)
        || (temp_c >= min_c && temp_c <= max_c)
}

/// Returns `true` when `CMD_DRIVE_WRITE_START` (`0x0085`) must reject the write
/// with `OD_ERR_DRIVE_TEMP_RANGE` for the given live temperature and `Reject` policy.
pub const fn is_drive_temp_rejected(temp_c: i8, policy: u8, min_c: i8, max_c: i8) -> bool {
    !is_drive_temp_in_window(temp_c, min_c, max_c)
        && (policy as u32) == wire::DriveTempPolicy::Reject as u32
}

/// Evaluate `DisplayMode.temp_policy` for a `CMD_DRIVE_WRITE_START` (`0x0085`)
/// request per `opendisplay-protocol 2.9` and `Firmware_Unified`.
pub const fn evaluate_drive_temp_policy(
    requested_mode: u8,
    has_rect: bool,
    temp_c: i8,
    policy: u8,
    min_c: i8,
    max_c: i8,
) -> DriveTempDecision {
    if is_drive_temp_in_window(temp_c, min_c, max_c) {
        return DriveTempDecision::Allow;
    }
    match wire::DriveTempPolicy::from_wire(policy as u32) {
        Some(wire::DriveTempPolicy::Reject) => DriveTempDecision::Reject,
        Some(wire::DriveTempPolicy::Substitute) => {
            if has_rect || requested_mode == 0 {
                DriveTempDecision::Reject
            } else {
                DriveTempDecision::SubstituteMode0
            }
        }
        Some(wire::DriveTempPolicy::Advisory) | None => DriveTempDecision::Allow,
    }
}

/// Preflight `CMD_DRIVE_WRITE_START` (`0x0085`) `flags` (`INLINE_LUT`) and
/// `reserved` (`inline_len`) before Flex config or temperature-policy resolution.
///
/// Delegates to [`od_proto::direct::preflight_inline_lut_flags`] (single SSOT).
pub const fn preflight_drive_start_flags(flags: u8, reserved: u16) -> Option<u32> {
    od_proto::direct::preflight_inline_lut_flags(flags, reserved)
}

/// Returns `true` when a compressed `CMD_DRIVE_WRITE_START` substituted to mode `0`
/// must be refused with `OD_ERR_DRIVE_TEMP_RANGE` (naming mode `0`) because the
/// host's declared `uncompressed_size` was sized for the requested mode rather than
/// the substituted mode (mirrors upstream `od_drive_subst.h`).
pub const fn is_compressed_subst_refused(
    uncompressed_size: Option<u32>,
    asked_bytes: u32,
    run_bytes: u32,
) -> bool {
    match uncompressed_size {
        Some(declared) => asked_bytes != run_bytes && declared == asked_bytes,
        None => false,
    }
}

/// Verified target region carried inside [`AdmittedDriveStart`] (`OD-203` `R03`).
///
/// Structurally guarantees no `Rectangle` can enter panel I/O without a
/// [`VerifiedBaselineClaim`] minted by the authoritative [`DisplayedBaselineState`].
pub(crate) enum AdmittedDriveRegion {
    Full {
        #[allow(dead_code)]
        verified_prior: Option<VerifiedBaselineClaim>,
    },
    Rectangle {
        #[allow(dead_code)]
        verified_prior: VerifiedBaselineClaim,
        rect: PartialRect,
    },
}

/// Validated `CMD_DRIVE_WRITE_START` parameters ready for [`crate::transfer_mux::TransferMux`]
/// to hand off to either `DirectReceiver` or `PipeReceiver`.
pub(crate) struct AdmittedDriveStart {
    pub(crate) config: DriveStartConfig,
    pub(crate) region: AdmittedDriveRegion,
    pub(crate) passes: u8,
    pub(crate) expected_bytes: u32,
    pub(crate) panel_display: DisplayConfiguration,
    pub(crate) skip_old_plane: bool,
    pub(crate) initial_offset: usize,
    pub(crate) is_pipelined: bool,
    pub(crate) temperature_c: i8,
}

impl AdmittedDriveStart {
    pub(crate) const fn rect(&self) -> Option<PartialRect> {
        match self.region {
            AdmittedDriveRegion::Full { .. } => None,
            AdmittedDriveRegion::Rectangle { rect, .. } => Some(rect),
        }
    }
}

/// Decoded `CMD_DRIVE_WRITE_START` (`0x0085`) frame preserving recognized `mode`
/// across malformed-header / reserved-bit parse failures (`OD-203` `R10`, `G01`/`G02`).
pub(crate) enum DecodedDriveStart<'a> {
    Valid {
        config: DriveStartConfig,
        initial_data: &'a [u8],
        initial_offset: usize,
    },
    Malformed {
        mode: u8,
        code: u8,
    },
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
) -> Result<DecodedDriveStart<'_>, DeviceError> {
    match od_proto::command::CommandDecoder::decode_direct(request) {
        Ok(od_proto::command::Command::DriveWriteStart {
            config,
            initial_data,
        }) => {
            let initial_offset = request.len().saturating_sub(initial_data.len());
            Ok(DecodedDriveStart::Valid {
                config,
                initial_data,
                initial_offset,
            })
        }
        Err(od_proto::command::CommandDecodeError::InvalidDriveStart { mode, code }) => {
            Ok(DecodedDriveStart::Malformed { mode, code })
        }
        _ => Err(DeviceError::InvalidRequest),
    }
}

fn lookup_configured_mode(
    env: &od_proto::config::FlexEnvelope<'_>,
    mode: u8,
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
) -> Option<od_proto::drive_modes::ConfiguredDriveMode> {
    #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
    let res = od_proto::drive_modes::ConfiguredDriveMode::from_flex_with_decoder(
        env,
        0,
        mode,
        inflater,
        sequence_scratch,
    );
    #[cfg(not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))))]
    let res = od_proto::drive_modes::ConfiguredDriveMode::from_flex(env, 0, mode);
    res.ok().flatten()
}

fn validate_drive_rect(
    mode_meta: &od_proto::drive_modes::ConfiguredDriveMode,
    rect: od_proto::drive_modes::PartialRect,
) -> Result<(), u32> {
    let is_full_frame_diff = mode_meta.requires_old_and_new_planes()
        && rect.x == 0
        && rect.y == 0
        && rect.w == mode_meta.width()
        && rect.h == mode_meta.height();
    if is_full_frame_diff {
        return Ok(());
    }
    mode_meta.validate_rectangle(rect).map_err(|err| match err {
        od_proto::drive_modes::DriveModeError::UnsupportedMode => wire::OD_ERR_DRIVE_UNSUPPORTED,
        od_proto::drive_modes::DriveModeError::EmptyRect
        | od_proto::drive_modes::DriveModeError::ColorSchemeMismatch
        | od_proto::drive_modes::DriveModeError::RectOutOfBounds
        | od_proto::drive_modes::DriveModeError::RectUnaligned => wire::OD_ERR_DRIVE_BAD_ARGS,
    })
}

/// Pure plane-count / `skip_old_plane` resolver (`OD-203` `R07`, `G12`).
///
/// Separated so Kani can prove directly that `rect.is_some()` NEVER sets
/// `skip_old_plane = true` regardless of `uncompressed_size`.
pub(crate) fn resolve_expected_bytes(
    base_bytes: usize,
    requires_old_and_new_planes: bool,
    has_rect: bool,
    uncompressed_size: Option<u32>,
    old_etag: Option<u32>,
) -> Option<(usize, bool)> {
    if !requires_old_and_new_planes {
        return Some((base_bytes, false));
    }
    // Stock opendisplay.org web UI sends 1-plane (NEW only) full-frame 0x0085
    // for mode 1 (`partial`) — both compressed (`uncompressed_size == base_bytes`)
    // and uncompressed (`uncompressed_size == None && old_etag == None`) — relying on
    // controller 0x26 OLD RAM. Never apply this compatibility exception to `RECT`
    // (`OD-203` `R07`, `G12`); windowed FAST sequence updates always require OLD + NEW.
    let is_single_plane_full = !has_rect
        && (uncompressed_size == u32::try_from(base_bytes).ok()
            || (uncompressed_size.is_none() && old_etag.is_none()));
    if is_single_plane_full {
        Some((base_bytes, true))
    } else {
        base_bytes.checked_mul(2).map(|two| (two, false))
    }
}

fn compute_expected_bytes(
    mode_meta: &od_proto::drive_modes::ConfiguredDriveMode,
    config: &DriveStartConfig,
) -> Option<(usize, bool)> {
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
    let base_bytes = expected_display
        .frame_len()
        .and_then(|n| n.checked_mul(usize::from(mode_meta.passes())))?;
    resolve_expected_bytes(
        base_bytes,
        mode_meta.requires_old_and_new_planes(),
        config.rect.is_some(),
        config.uncompressed_size,
        config.old_etag,
    )
}

/// Validate `CMD_DRIVE_WRITE_START` against `config_blob`, `baseline`, live temperature,
/// and board frame capacity. Must only be called when `TransferMux` is idle so
/// `inflater` is unowned.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_drive_write_start(
    config: DriveStartConfig,
    initial_data: &[u8],
    initial_offset: usize,
    request_len: usize,
    config_blob: &[u8],
    baseline: DisplayedBaselineState,
    temperature_c: i8,
    capacity: usize,
    inflater: &mut DeviceInflater,
    mut sequence_scratch: Option<&mut [u8]>,
) -> Result<DriveAdmissionOutcome, DeviceError> {
    let is_pipelined = config.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0;
    if let Err(code) = config.preflight_wire_flags(is_pipelined) {
        let (reply, off) = drive_start_nack(u32::from(code), config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    }

    let Ok(env) = od_proto::config::FlexEnvelope::parse(config_blob) else {
        let (reply, off) =
            drive_start_nack(wire::OD_ERR_DRIVE_NO_CONFIG, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };

    let Some(asked_meta) =
        lookup_configured_mode(&env, config.mode, inflater, sequence_scratch.as_deref_mut())
    else {
        let (reply, off) = drive_start_nack(wire::OD_ERR_DRIVE_BAD_MODE, config.mode, request_len)?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };

    let asked_mode = config.mode;
    let mut effective_config = config;
    let (mode_meta, substituted_from) = match evaluate_drive_temp_policy(
        asked_mode,
        config.rect.is_some(),
        temperature_c,
        asked_meta.temp_policy(),
        asked_meta.temp_min_c(),
        asked_meta.temp_max_c(),
    ) {
        DriveTempDecision::Allow => (asked_meta, None),
        DriveTempDecision::Reject => {
            let (reply, off) =
                drive_start_nack(wire::OD_ERR_DRIVE_TEMP_RANGE, asked_mode, request_len)?;
            return Ok(DriveAdmissionOutcome::Rejected(reply, off));
        }
        DriveTempDecision::SubstituteMode0 => {
            let Some(mode0_meta) = lookup_configured_mode(&env, 0, inflater, sequence_scratch)
            else {
                let (reply, off) =
                    drive_start_nack(wire::OD_ERR_DRIVE_TEMP_RANGE, asked_mode, request_len)?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
            };
            if !is_drive_temp_in_window(
                temperature_c,
                mode0_meta.temp_min_c(),
                mode0_meta.temp_max_c(),
            ) {
                let (reply, off) =
                    drive_start_nack(wire::OD_ERR_DRIVE_TEMP_RANGE, asked_mode, request_len)?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
            }
            effective_config.mode = 0;
            (mode0_meta, Some(asked_meta))
        }
    };

    // Verify nonzero baseline claim and mint `VerifiedBaselineClaim` BEFORE rectangle
    // mode/geometry checks (`OD-203` `R03`, matching `opendisplay_protocol.h:1548-1560`).
    let parsed_region = match effective_config.validated_region() {
        Ok(r) => r,
        Err(code) => {
            let (reply, off) =
                drive_start_nack(u32::from(code), effective_config.mode, request_len)?;
            return Ok(DriveAdmissionOutcome::Rejected(reply, off));
        }
    };
    let admitted_region = match parsed_region {
        DriveRegion::Rectangle { prior_claim, rect } => {
            let Some(verified_prior) = baseline.verify_claim(prior_claim) else {
                let (reply, off) = drive_start_nack(
                    wire::OD_ERR_DRIVE_ETAG_MISMATCH,
                    effective_config.mode,
                    request_len,
                )?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
            };
            if let Err(code) = validate_drive_rect(&mode_meta, rect) {
                let (reply, off) = drive_start_nack(code, effective_config.mode, request_len)?;
                return Ok(DriveAdmissionOutcome::Rejected(reply, off));
            }
            AdmittedDriveRegion::Rectangle {
                verified_prior,
                rect,
            }
        }
        DriveRegion::Full { prior_claim } => {
            let verified_prior = match prior_claim {
                Some(claim) => {
                    let Some(verified) = baseline.verify_claim(claim) else {
                        let (reply, off) = drive_start_nack(
                            wire::OD_ERR_DRIVE_ETAG_MISMATCH,
                            effective_config.mode,
                            request_len,
                        )?;
                        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
                    };
                    Some(verified)
                }
                None => None,
            };
            AdmittedDriveRegion::Full { verified_prior }
        }
    };

    let Some((expected_bytes, skip_old_plane)) =
        compute_expected_bytes(&mode_meta, &effective_config)
    else {
        let (reply, off) = drive_start_nack(
            wire::OD_ERR_DRIVE_BAD_SIZE,
            effective_config.mode,
            request_len,
        )?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };
    let Ok(expected_u32) = u32::try_from(expected_bytes) else {
        let (reply, off) = drive_start_nack(
            wire::OD_ERR_DRIVE_BAD_SIZE,
            effective_config.mode,
            request_len,
        )?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    };

    if let Some(ref asked_meta) = substituted_from {
        if let Some((asked_bytes, _)) = compute_expected_bytes(asked_meta, &config) {
            if let Ok(asked_u32) = u32::try_from(asked_bytes) {
                if is_compressed_subst_refused(
                    effective_config.uncompressed_size,
                    asked_u32,
                    expected_u32,
                ) {
                    let (reply, off) = drive_start_nack(
                        wire::OD_ERR_DRIVE_TEMP_RANGE,
                        effective_config.mode,
                        request_len,
                    )?;
                    return Ok(DriveAdmissionOutcome::Rejected(reply, off));
                }
            }
        }
    }

    if expected_bytes > capacity {
        let (reply, off) = drive_start_nack(
            wire::OD_ERR_DRIVE_BAD_SIZE,
            effective_config.mode,
            request_len,
        )?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    }

    let is_pipelined = effective_config.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0;
    if is_pipelined && !initial_data.is_empty() {
        let (reply, off) = drive_start_nack(
            wire::OD_ERR_DRIVE_UNSUPPORTED,
            effective_config.mode,
            request_len,
        )?;
        return Ok(DriveAdmissionOutcome::Rejected(reply, off));
    }

    let panel_display = DisplayConfiguration {
        width: mode_meta.width(),
        height: mode_meta.height(),
        color_scheme: mode_meta.color_scheme(),
        supports_partial: mode_meta.supports_rectangle(),
    };

    Ok(DriveAdmissionOutcome::Admitted(AdmittedDriveStart {
        config: effective_config,
        region: admitted_region,
        passes: mode_meta.passes(),
        expected_bytes: expected_u32,
        panel_display,
        skip_old_plane,
        initial_offset,
        is_pipelined,
        temperature_c,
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
            assert!(converted == -128);
        } else if expected_whole > 126 {
            assert!(converted == 126);
        } else {
            assert!(i16::from(converted) == expected_whole);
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
        assert!(rejected == expect_reject);

        kani::cover!(temp_c == 0x7f && policy == 2 && !rejected);
        kani::cover!(policy == 2 && min_c == 0 && max_c == 0 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 14 && rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 15 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 30 && !rejected);
        kani::cover!(policy == 2 && min_c == 15 && max_c == 30 && temp_c == 31 && rejected);
        kani::cover!(policy != 2 && min_c == 15 && max_c == 30 && temp_c == 10 && !rejected);
    }

    #[kani::proof]
    fn prove_drive_temp_policy_substitute_and_compressed_refusal() {
        let requested_mode: u8 = kani::any();
        let has_rect: bool = kani::any();
        let temp_c: i8 = kani::any();
        let policy: u8 = kani::any();
        let min_c: i8 = kani::any();
        let max_c: i8 = kani::any();

        let decision =
            evaluate_drive_temp_policy(requested_mode, has_rect, temp_c, policy, min_c, max_c);

        // Independent wire-level oracle (Advisory=0, Substitute=1, Reject=2, unknown=0x7f).
        let in_window =
            temp_c == 0x7f || (min_c == 0 && max_c == 0) || (temp_c >= min_c && temp_c <= max_c);
        let expected = if in_window {
            DriveTempDecision::Allow
        } else if policy == 2 {
            DriveTempDecision::Reject
        } else if policy == 1 {
            if has_rect || requested_mode == 0 {
                DriveTempDecision::Reject
            } else {
                DriveTempDecision::SubstituteMode0
            }
        } else {
            DriveTempDecision::Allow
        };
        assert!(decision == expected);

        kani::cover!(policy == 0 && !in_window && decision == DriveTempDecision::Allow);
        kani::cover!(
            policy == 1
                && !in_window
                && !has_rect
                && requested_mode != 0
                && decision == DriveTempDecision::SubstituteMode0
        );
        kani::cover!(
            policy == 1 && !in_window && has_rect && decision == DriveTempDecision::Reject
        );
        kani::cover!(
            policy == 1
                && !in_window
                && !has_rect
                && requested_mode == 0
                && decision == DriveTempDecision::Reject
        );
        kani::cover!(policy == 1 && temp_c == 0x7f && decision == DriveTempDecision::Allow);
        kani::cover!(
            policy == 1 && min_c == 0 && max_c == 0 && decision == DriveTempDecision::Allow
        );
        kani::cover!(
            policy == 1
                && min_c == 15
                && max_c == 30
                && temp_c == 15
                && decision == DriveTempDecision::Allow
        );
        kani::cover!(
            policy == 1
                && min_c == 15
                && max_c == 30
                && temp_c == 30
                && decision == DriveTempDecision::Allow
        );
        kani::cover!(policy == 2 && !in_window && decision == DriveTempDecision::Reject);
        kani::cover!(policy > 2 && !in_window && decision == DriveTempDecision::Allow);

        // Compressed substitution size-refusal oracle.
        let is_compressed: bool = kani::any();
        let declared: u32 = kani::any();
        let asked_bytes: u32 = kani::any();
        let run_bytes: u32 = kani::any();
        let opt = if is_compressed { Some(declared) } else { None };
        let refused = is_compressed_subst_refused(opt, asked_bytes, run_bytes);
        let expect_refused = is_compressed && asked_bytes != run_bytes && declared == asked_bytes;
        assert!(refused == expect_refused);

        kani::cover!(!is_compressed && !refused);
        kani::cover!(is_compressed && asked_bytes == run_bytes && !refused);
        kani::cover!(
            is_compressed && asked_bytes != run_bytes && declared == asked_bytes && refused
        );
        kani::cover!(
            is_compressed && asked_bytes != run_bytes && declared == run_bytes && !refused
        );
        kani::cover!(
            is_compressed
                && asked_bytes != run_bytes
                && declared != asked_bytes
                && declared != run_bytes
                && !refused
        );

        // INLINE_LUT (0x04) & reserved preflight oracle
        // (OD_ERR_DRIVE_BAD_ARGS == 1, OD_ERR_DRIVE_UNSUPPORTED == 5).
        let flags: u8 = kani::any();
        let reserved: u16 = kani::any();
        let preflight = preflight_drive_start_flags(flags, reserved);
        let expect_preflight = if (flags & 0x04) != 0 {
            if reserved == 0 {
                Some(1u32)
            } else {
                Some(5u32)
            }
        } else if reserved != 0 {
            Some(1u32)
        } else {
            None
        };
        assert!(preflight == expect_preflight);

        kani::cover!((flags & 0x04) != 0 && reserved == 0 && preflight == Some(1));
        kani::cover!((flags & 0x04) != 0 && reserved != 0 && preflight == Some(5));
        kani::cover!((flags & 0x04) == 0 && reserved != 0 && preflight == Some(1));
        kani::cover!((flags & 0x04) == 0 && reserved == 0 && preflight.is_none());
    }

    /// `OD-203` `R07` (`G12`): declared compressed size can NEVER alter required
    /// plane layout (`skip_old_plane`) when `rect.is_some()`.
    #[kani::proof]
    fn proof_drive_geometry_determined_before_size() {
        let base_bytes: usize = kani::any();
        kani::assume(base_bytes > 0 && base_bytes <= 100_000);
        let requires_old_and_new: bool = kani::any();
        let has_rect: bool = kani::any();
        let has_comp: bool = kani::any();
        let comp_size: u32 = kani::any();
        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();

        let uncompressed_size = if has_comp { Some(comp_size) } else { None };
        let old_etag = if has_etag { Some(etag_val) } else { None };

        let Some((expected, skip_old)) = resolve_expected_bytes(
            base_bytes,
            requires_old_and_new,
            has_rect,
            uncompressed_size,
            old_etag,
        ) else {
            panic!("bounded base_bytes * 2 cannot overflow");
        };

        if !requires_old_and_new {
            assert!(!skip_old);
            assert!(expected == base_bytes);
        } else if has_rect {
            // Core R07 invariant: RECT + OLD/NEW mode ALWAYS requires 2 * base_bytes,
            // even when `uncompressed_size == Some(base_bytes)`.
            assert!(!skip_old);
            assert!(expected == base_bytes * 2);
            kani::cover!(has_comp && comp_size == base_bytes as u32);
        } else if has_comp && comp_size == base_bytes as u32 {
            assert!(skip_old);
            assert!(expected == base_bytes);
            kani::cover!(true);
        } else if !has_comp && !has_etag {
            assert!(skip_old);
            assert!(expected == base_bytes);
            kani::cover!(true);
        } else {
            assert!(!skip_old);
            assert!(expected == base_bytes * 2);
            kani::cover!(true);
        }
    }
}
