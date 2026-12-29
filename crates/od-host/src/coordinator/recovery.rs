//! Job terminalization, recovery-obligation persistence, and FlexConfig metadata parsers.

use od_proto::drive_modes::InvalidationReason;

use super::ports::{RecoveryObligation, RecoveryRecord, Storage};
use super::retirement;
use super::state::CleanupOutcome;
use super::types::{
    self, CallerId, CoordinatorEffect, DeviceId, DriveModeSummary, JobId, TerminalOutcome,
};
use super::Coordinator;

impl<S: Storage> Coordinator<S> {
    pub(super) fn record_job_terminal(
        &mut self,
        now_ms: u64,
        job_id: JobId,
        caller: CallerId,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        self.progress.evict_job(job_id);
        self.results.record(now_ms, job_id, caller, outcome.clone());
        effects.push(CoordinatorEffect::JobTerminal { job_id, outcome });
    }

    /// Retires the active link (if connected) before publishing `outcome`, or finishes
    /// immediately if disconnected/connecting.
    pub(super) fn retire_link_and_finish(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if !self.devices.contains_key(&device_id) {
            return false;
        }
        match self.begin_job_retirement(
            device_id,
            now_ms,
            CleanupOutcome::Pending(outcome),
            false,
            effects,
        ) {
            retirement::RetirementStart::EnteredCleaning => {
                self.publish_stage(device_id);
                self.bump_revision();
                true
            }
            retirement::RetirementStart::FinishImmediately(outcome) => {
                self.finish_active_job(device_id, now_ms, outcome, effects);
                false
            }
        }
    }

    pub(super) fn finish_active_job(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        let storage_key = self.storage_key_for(device_id);
        let Some(dev) = self.devices.get_mut(&device_id) else {
            return;
        };
        let Some(active) = dev.active.take() else {
            return;
        };

        if !matches!(outcome, TerminalOutcome::Completed(_)) {
            if let Some(staged_rid) = active
                .staged_route_id
                .or_else(|| active.phase.staged_route_id())
            {
                if let Some(pos) = dev.routes.iter().position(|r| r.route_id == staged_rid) {
                    let removed = dev.routes.remove(pos);
                    dev.hw_confirmed_routes.remove(&staged_rid);
                    self.registry.unbind_route(&removed.kind);
                }
            }
        }

        let outcome = outcome.with_route_diagnostics(active.chosen_route, active.attempted_routes);

        if outcome.is_uncertain() {
            dev.needs_config_reconciliation = true;
            dev.partial_state.invalidate(InvalidationReason::Reconnect);
            self.storage
                .save_partial_state(&storage_key, dev.partial_state);
            self.storage.save_recovery_record(RecoveryRecord {
                job_id: active.job_id,
                key: storage_key.clone(),
                step_index: active.step_index,
                obligation: RecoveryObligation::ValidateConfiguration,
                reason: "uncertain terminal outcome".into(),
                recorded_at_ms: now_ms,
            });
            if active.phase.commit_uncertain()
                || matches!(outcome, TerminalOutcome::UnknownDeviceOutcome { .. })
            {
                dev.needs_display_baseline = true;
                self.storage.save_recovery_record(RecoveryRecord {
                    job_id: active.job_id,
                    key: storage_key,
                    step_index: active.step_index,
                    obligation: RecoveryObligation::ConfirmDisplayBaseline,
                    reason: "uncertain display commit".into(),
                    recorded_at_ms: now_ms,
                });
            }
        }

        self.record_job_terminal(now_ms, active.job_id, active.caller, outcome, effects);
        self.bump_revision();
    }
}

pub(super) fn parse_drive_mode_summaries(
    raw_config: &[u8],
    default_scheme: u8,
) -> Vec<DriveModeSummary> {
    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return Vec::new();
    };
    let mut decoder = crate::raw_deflate::ZlibRsRawDeflateDecoder;
    let mut scratch = [0u8; od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX];
    let mut modes = Vec::new();
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
    {
        let Ok((_, mode)) = item else { continue };
        if mode.instance_number() != 0 {
            continue;
        }
        let raw_name = mode.mode_name();
        let name_len = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name = String::from_utf8_lossy(&raw_name[..name_len]).into_owned();
        let color_scheme = if mode.color_scheme() == 0xff {
            default_scheme
        } else {
            mode.color_scheme()
        };
        let configured = od_proto::drive_modes::ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            mode.mode_index(),
            &mut decoder,
            Some(&mut scratch),
        )
        .ok()
        .flatten();
        let requires_old_and_new_planes =
            configured.is_some_and(|m| m.requires_old_and_new_planes());
        let supports_rectangle = configured.is_some_and(|m| m.supports_rectangle());
        let rectangle_requires_full_frame = configured.is_some_and(|m| {
            matches!(
                m.rectangle_support(),
                od_proto::drive_modes::RectangleModeSupport::FullFrameOnly
            )
        });
        let rectangle_alignment = configured.map_or(8, |m| m.rectangle_alignment());
        let hold_code_mask = configured.and_then(|m| m.hold_code_mask());
        let held_k_code = configured.and_then(|m| m.held_k_code());
        let hold_spec = configured.and_then(|m| m.single_pass_hold_spec());
        modes.push(DriveModeSummary {
            mode_index: mode.mode_index(),
            name,
            color_scheme,
            passes: mode.passes().max(1),
            requires_old_and_new_planes,
            supports_rectangle,
            rectangle_requires_full_frame,
            rectangle_alignment,
            hold_code_mask,
            held_k_code,
            single_pass_hold_code: hold_spec.map(|s| s.hold_code.raw()),
            single_pass_held_k_code: hold_spec.and_then(|s| s.held_k_code).map(|k| k.raw()),
        });
    }
    modes
}

pub(super) fn parse_calibration_summaries(raw_config: &[u8]) -> Vec<types::CalibrationSummary> {
    const CAL_FLAG_MEASURED: u8 = 0x01;
    const CAL_FLAG_CODE_WIDTH_MASK: u8 = 0x06;

    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return Vec::new();
    };
    let mut calibrations = Vec::new();
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayCalibration<'_>>()
    {
        let Ok((_, cal)) = item else { continue };
        if cal.instance_number() != 0 {
            continue;
        }
        if (cal.cal_flags() & CAL_FLAG_CODE_WIDTH_MASK) == CAL_FLAG_CODE_WIDTH_MASK {
            continue;
        }
        let entries = (0..cal.entry_count())
            .filter_map(|i| cal.entry(i))
            .map(|e| types::CalibrationEntrySummary {
                code: e.codes,
                lab_x100: e.lab_x100,
            })
            .collect();
        calibrations.push(types::CalibrationSummary {
            mode_index: cal.mode_index(),
            cal_flags: cal.cal_flags(),
            measured: (cal.cal_flags() & CAL_FLAG_MEASURED) != 0,
            entries,
        });
    }
    calibrations
}

pub(super) fn parse_gray4_code_map(raw_config: &[u8]) -> Option<[u8; 4]> {
    let env = od_proto::config::FlexEnvelope::parse(raw_config).ok()?;
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayPanel<'_>>()
    {
        let Ok((_, panel)) = item else { continue };
        if panel.instance_number() != 0 {
            continue;
        }
        if u32::from(panel.panel_flags())
            & od_proto::generated::wire_constants::OD_PANEL_FLAG_GRAY4_MAP
            != 0
        {
            let map = *panel.code_map();
            let mut seen = [false; 4];
            let valid = map.iter().all(|&c| {
                let idx = usize::from(c);
                idx < 4 && !core::mem::replace(&mut seen[idx], true)
            });
            if valid {
                return Some(map);
            }
        }
        break;
    }
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayConfigRef<'_>>()
    {
        let Ok((_, display)) = item else { continue };
        if display.instance_number() != 0 {
            continue;
        }
        if matches!(
            od_proto::generated::wire_constants::PanelIC::from_wire(u32::from(
                display.panel_ic_type()
            )),
            Some(
                od_proto::generated::wire_constants::PanelIC::Ep426800x4804gray
                    | od_proto::generated::wire_constants::PanelIC::Ep368792x5284gray
            )
        ) {
            return Some([3, 2, 1, 0]);
        }
        break;
    }
    None
}

fn decode_nul_trimmed_utf8(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = core::str::from_utf8(&bytes[..end]).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

fn manufacturer_id_display_name(id: u16) -> Option<&'static str> {
    use od_proto::generated::wire_constants::ManufacturerId;
    match ManufacturerId::from_wire(u32::from(id))? {
        ManufacturerId::Diy => Some("DIY"),
        ManufacturerId::Seeed => Some("Seeed Studio"),
        ManufacturerId::Waveshare => Some("Waveshare"),
        ManufacturerId::Sol => Some("Sol"),
        ManufacturerId::Opendisplay => Some("OpenDisplay"),
        ManufacturerId::Soldered => Some("Soldered"),
        ManufacturerId::GoodDisplay => Some("Good Display"),
        ManufacturerId::Rockbase => Some("Rockbase"),
        ManufacturerId::Paperlesspaper => Some("paperlesspaper"),
    }
}

fn compute_diagonal_tenths_inch(width_mm: u16, height_mm: u16) -> u16 {
    if width_mm == 0 || height_mm == 0 {
        return 0;
    }
    let diag_mm_sq =
        u64::from(width_mm) * u64::from(width_mm) + u64::from(height_mm) * u64::from(height_mm);
    let hundredths_sq = (diag_mm_sq.saturating_mul(1_000_000) + 32_258) / 64_516;
    let hundredths = hundredths_sq.isqrt();
    let tenths = (hundredths + 5) / 10;
    u16::try_from(tenths).unwrap_or(u16::MAX)
}

pub(crate) fn parse_config_device_metadata(
    raw_config: &[u8],
) -> Option<types::ConfigDeviceMetadata> {
    use od_proto::generated::tlv_schema::{
        DataExtendedRef, DisplayConfigRef, ManufacturerDataRef, PowerOptionRef,
    };

    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return None;
    };

    let mut meta = types::ConfigDeviceMetadata::default();

    for item in env.tlvs().iter_of::<DataExtendedRef<'_>>() {
        let Ok((_, ext)) = item else { continue };
        meta.manufacturer_name = decode_nul_trimmed_utf8(ext.manufacturer_name());
        meta.model_name = decode_nul_trimmed_utf8(ext.model_name());
        meta.friendly_name = decode_nul_trimmed_utf8(ext.friendly_name());
        meta.device_location = decode_nul_trimmed_utf8(ext.device_location());
        break;
    }

    if meta.manufacturer_name.is_none() {
        for item in env.tlvs().iter_of::<ManufacturerDataRef<'_>>() {
            let Ok((_, mfr)) = item else { continue };
            if let Some(name) = manufacturer_id_display_name(mfr.manufacturer_id()) {
                meta.manufacturer_name = Some(name.to_owned());
            }
            break;
        }
    }

    let mut primary_dims: Option<(u16, u16)> = None;
    let mut first_dims: Option<(u16, u16)> = None;
    let mut display_count: u8 = 0;

    for item in env.tlvs().iter_of::<DisplayConfigRef<'_>>() {
        let Ok((_, display)) = item else { continue };
        display_count = display_count.saturating_add(1);
        let dims = (display.active_width_mm(), display.active_height_mm());
        if first_dims.is_none() {
            first_dims = Some(dims);
        }
        if display.instance_number() == 0 && primary_dims.is_none() {
            primary_dims = Some(dims);
        }
    }

    meta.display_count = display_count;
    if let Some((w_mm, h_mm)) = primary_dims.or(first_dims) {
        meta.active_width_mm = w_mm;
        meta.active_height_mm = h_mm;
        meta.screen_diagonal_tenths_inch = compute_diagonal_tenths_inch(w_mm, h_mm);
    }

    for item in env.tlvs().iter_of::<PowerOptionRef<'_>>() {
        let Ok((_, power)) = item else { continue };
        meta.power_mode_wire = Some(power.power_mode());
        meta.capacity_estimator_wire = Some(power.capacity_estimator());
        break;
    }

    let has_any = meta.friendly_name.is_some()
        || meta.model_name.is_some()
        || meta.manufacturer_name.is_some()
        || meta.device_location.is_some()
        || meta.active_width_mm > 0
        || meta.active_height_mm > 0
        || meta.display_count > 0
        || meta.capacity_estimator_wire.is_some()
        || meta.power_mode_wire.is_some();
    if has_any {
        Some(meta)
    } else {
        None
    }
}
