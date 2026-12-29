//! Rectangle-mode eligibility derived from selected mode and sequence metadata.

use crate::config::display_mode_sequence_is_compressed;
use crate::generated::tlv_schema::DisplayConfigRef;
use crate::generated::wire_constants as wire;

use super::config::{mode_allows_area, mode_extension, mode_is_fast, ModeExtension, ModeSelection};
use super::sequence::{mode_sequence_features, SequenceFeatures};
use super::{ConfiguredDriveMode, FastStreamRequirement, RectangleModeSupport};

const NATIVE_WAVEFORM_MAX: u8 = 7;

#[derive(Clone, Copy)]
pub(super) struct RectangleAssessment {
    pub(super) support: RectangleModeSupport,
    pub(super) alignment: u8,
    pub(super) sequence_has_window: bool,
}

pub(super) struct RectangleAssessmentInput<'a> {
    pub(super) selected: ModeSelection<'a>,
    pub(super) extension: ModeExtension,
    pub(super) decoded_sequence: Option<SequenceFeatures>,
}

pub(super) fn configured_mode(
    selected: ModeSelection<'_>,
    decoded_sequence: Option<SequenceFeatures>,
) -> ConfiguredDriveMode {
    let extension = mode_extension(&selected.mode);
    let assessment = assess_rectangle_support(RectangleAssessmentInput {
        selected,
        extension,
        decoded_sequence,
    });
    let fast_stream_requirement = if !mode_is_fast(extension.flags) {
        FastStreamRequirement::NotFast
    } else if selected.native_controller {
        FastStreamRequirement::CurrentFrameOnly
    } else {
        FastStreamRequirement::OldAndNewPlanes
    };
    let seq_features = decoded_sequence
        .or_else(|| mode_sequence_features(&selected.mode))
        .filter(|f| f.valid);
    ConfiguredDriveMode {
        mode_index: selected.mode.mode_index(),
        color_scheme: selected.effective_color_scheme,
        passes: selected.mode.passes(),
        fast_stream_requirement,
        rectangle_alignment: assessment.alignment,
        linear_layout: is_linear_frame_layout(&selected.display),
        hold_code_mask: extension.hold_code_mask,
        held_k_code: extension.held_k_code,
        sequence_has_window: assessment.sequence_has_window
            || seq_features.is_some_and(|f| f.has_window),
        image_count: seq_features.map_or(0, |f| f.image_count),
        rectangle_support: assessment.support,
        width: selected.display.pixel_width(),
        height: selected.display.pixel_height(),
        temp_min_c: selected.mode.temp_min_c(),
        temp_max_c: selected.mode.temp_max_c(),
        temp_policy: selected.mode.temp_policy(),
    }
}

pub(super) fn assess_rectangle_support(input: RectangleAssessmentInput<'_>) -> RectangleAssessment {
    let RectangleAssessmentInput {
        selected,
        extension,
        decoded_sequence,
    } = input;
    let alignment = if extension.rectangle_alignment == 0 {
        wire::OD_DRIVE_MODE_RECT_ALIGN_DEFAULT as u8
    } else {
        extension.rectangle_alignment
    };
    let unsupported = |sequence_has_window| RectangleAssessment {
        support: RectangleModeSupport::Unsupported,
        alignment,
        sequence_has_window,
    };

    if (!mode_allows_area(extension.flags) && !mode_is_fast(extension.flags))
        || !is_linear_frame_layout(&selected.display)
        || !pixels_per_byte(selected.color_scheme)
            .is_some_and(|pixels| u16::from(alignment).is_multiple_of(pixels))
        || (mode_is_fast(extension.flags) && selected.mode.passes() != 1)
        || selected.mode.lut_slot()[0] == wire::OD_DRIVE_NATIVE_LOAD_STATE as u8
    {
        return unsupported(false);
    }
    if selected.native_controller {
        let draw_waveform = selected.mode.lut_slot()[0];
        let clear_waveform = selected.mode.lut_slot()[1];
        let native_mode_valid = selected.mode.passes() == 1
            && selected.mode.seq_len() == 0
            && matches!(
                selected.color_scheme,
                Some(wire::ColorScheme::Mono | wire::ColorScheme::Gray16)
            )
            && draw_waveform <= NATIVE_WAVEFORM_MAX
            && (clear_waveform == wire::OD_DRIVE_NATIVE_NONE as u8
                || clear_waveform <= NATIVE_WAVEFORM_MAX);
        return RectangleAssessment {
            support: if native_mode_valid {
                RectangleModeSupport::Supported
            } else {
                RectangleModeSupport::Unsupported
            },
            alignment,
            sequence_has_window: false,
        };
    }
    if mode_is_fast(extension.flags) && !is_single_plane_scheme(selected.color_scheme) {
        return unsupported(false);
    }
    let Some(sequence) = decoded_sequence.or_else(|| mode_sequence_features(&selected.mode)) else {
        return RectangleAssessment {
            support: if display_mode_sequence_is_compressed(selected.mode.seq_len()) {
                RectangleModeSupport::CompressedSequenceUninspected
            } else {
                RectangleModeSupport::Unsupported
            },
            alignment,
            sequence_has_window: false,
        };
    };
    if !sequence.valid || !sequence.has_image || sequence.selects_second_cs {
        return unsupported(sequence.has_window);
    }
    if sequence.has_window && !sequence.window_precedes_image {
        return unsupported(true);
    }
    let support = if sequence.has_window {
        match sequence.image_slice_of {
            0 => RectangleModeSupport::Supported,
            // Firmware treats 0/1 as a whole image, but window_drawable only
            // permits slice_of 1 for a full-panel window.
            1 => RectangleModeSupport::FullFrameOnly,
            2 if is_two_plane_scheme(selected.color_scheme)
                || (mode_is_fast(extension.flags)
                    && is_single_plane_scheme(selected.color_scheme)) =>
            {
                RectangleModeSupport::Supported
            }
            _ => RectangleModeSupport::Unsupported,
        }
    } else {
        RectangleModeSupport::FullFrameOnly
    };
    RectangleAssessment {
        support,
        alignment,
        sequence_has_window: sequence.has_window,
    }
}

fn is_linear_frame_layout(display: &DisplayConfigRef<'_>) -> bool {
    display.frame_split() == 0
        && display.frame_scan() == 0
        && display.part_width() == 0
        && display.part_stride() == 0
        && display.pixel_pack() == 0
        && display.row_order() == 0
        && display.reserved().iter().all(|&byte| byte == 0)
}

fn pixels_per_byte(scheme: Option<wire::ColorScheme>) -> Option<u16> {
    match scheme {
        Some(
            wire::ColorScheme::Mono
            | wire::ColorScheme::Bwr
            | wire::ColorScheme::Bwy
            | wire::ColorScheme::Gray4,
        ) => Some(8),
        Some(wire::ColorScheme::Bwry | wire::ColorScheme::Bwry16) => Some(4),
        Some(
            wire::ColorScheme::Bwgbry | wire::ColorScheme::Gray16 | wire::ColorScheme::SevenColor,
        ) => Some(2),
        _ => None,
    }
}

fn is_single_plane_scheme(scheme: Option<wire::ColorScheme>) -> bool {
    matches!(
        scheme,
        Some(
            wire::ColorScheme::Mono
                | wire::ColorScheme::Bwry
                | wire::ColorScheme::Bwry16
                | wire::ColorScheme::Bwgbry
                | wire::ColorScheme::Gray16
                | wire::ColorScheme::SevenColor
        )
    )
}

fn is_two_plane_scheme(scheme: Option<wire::ColorScheme>) -> bool {
    matches!(
        scheme,
        Some(wire::ColorScheme::Bwr | wire::ColorScheme::Bwy | wire::ColorScheme::Gray4)
    )
}
