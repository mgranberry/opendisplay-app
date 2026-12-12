use core::mem::size_of;

use od_proto::compress::{RawDeflateDecoder, RawDeflateProgress, RawDeflateStatus};
use od_proto::config::{
    encode_config, FlexEnvelope, PacketReader, CONFIG_CRC_LEN, CONFIG_HEADER_LEN,
};
use od_proto::drive_modes::{
    DriveModeCapabilities, DriveModeError, DriveModeKind, InvalidationReason, PartialOutcome,
    PartialRect, PartialState,
};
use od_proto::generated::tlv_schema::DisplayConfig;

fn parsed_config_fixture() -> [u8; 512] {
    const CONFIG_ID: u8 = DisplayConfig::<[u8; 46]>::ID;
    const MODE_ID: u8 = od_proto::generated::tlv_schema::DisplayMode::<'static>::ID;
    const DISPLAY_BODY_LEN: usize = DisplayConfig::<[u8; 46]>::HEAD_LEN;
    const MODE_HEAD_LEN: usize = od_proto::generated::tlv_schema::DisplayMode::<'static>::HEAD_LEN;

    let mut packets = [0u8; 480];
    let mut cursor = 0;
    for (instance, scheme, partial, frame_split) in [
        (0u8, 0u8, 1u8, 0u8),
        (1, 3, 2, 0),
        (2, 3, 0, 1),
        (3, 3, 0, 0),
    ] {
        packets[cursor] = instance;
        packets[cursor + 1] = CONFIG_ID;
        packets[cursor + 2] = instance;
        packets[cursor + 3] = 0;
        packets[cursor + 6..cursor + 8].copy_from_slice(&296u16.to_le_bytes());
        packets[cursor + 8..cursor + 10].copy_from_slice(&128u16.to_le_bytes());
        packets[cursor + 2 + 20] = partial;
        packets[cursor + 2 + 21] = scheme;
        packets[cursor + 2 + 33] = frame_split;
        cursor += 2 + DISPLAY_BODY_LEN;
    }
    // Instance 0: fast mono plus area update and hold code. A second mode on
    // instance 1 advertises BWRY16 only and must not bleed into instance 0.
    for (packet_number, instance, scheme, passes, flags, hold, alignment) in [
        (0u8, 0u8, 0u8, 1u8, 0b110, 0b0000_0010, 16u8),
        (1, 1, 10, 1, 0, 0, 8),
        (2, 2, 3, 1, 0b010, 0, 4),
        (3, 3, 3, 1, 0b010, 0, 4),
        (4, 3, 3, 2, 0b100, 0, 4),
    ] {
        let body_len = MODE_HEAD_LEN + 7 + 7;
        packets[cursor] = packet_number;
        packets[cursor + 1] = MODE_ID;
        packets[cursor + 2..cursor + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
        let body = cursor + 4;
        packets[body] = instance;
        packets[body + 1] = packet_number;
        packets[body + 14] = scheme;
        packets[body + 15] = passes;
        packets[body + 35..body + 37].copy_from_slice(&7u16.to_le_bytes());
        // Geometry WINDOW followed by IMAGE, as required for a drawable rect.
        packets[body + MODE_HEAD_LEN..body + MODE_HEAD_LEN + 7]
            .copy_from_slice(&[0, 12, 1, 1, 0, 0, 3]);
        let extension = body + MODE_HEAD_LEN + 7;
        packets[extension] = 1; // v1 extension
        packets[extension + 1] = flags;
        packets[extension + 4] = hold;
        packets[extension + 6] = alignment;
        cursor += 4 + body_len;
    }
    let mut config = [0u8; 512];
    let len = encode_config(&packets[..cursor], &mut config).unwrap();
    // Keep a fixed-size fixture while placing the encoded envelope at the front.
    config[len..].fill(0);
    config
}

fn sample_caps() -> DriveModeCapabilities {
    let bytes = parsed_config_fixture();
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    DriveModeCapabilities::from_flex(&envelope, 0).unwrap()
}

fn display_only_config(partial_support: u8) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    let mut display = DisplayConfig::zeroed();
    display.set_pixel_width(296);
    display.set_pixel_height(128);
    display.set_partial_update_support(partial_support);
    display.set_color_scheme(0);
    let mut builder = od_proto::config::FlexBuilder::new(&mut bytes).unwrap();
    builder.push(&display).unwrap();
    let len = builder.finish().unwrap().len();
    bytes[len..].fill(0);
    bytes
}

fn custom_mode_config(sequence_len: u16, sequence: &[u8], native_controller: bool) -> [u8; 128] {
    custom_mode_config_with(
        sequence_len,
        sequence,
        native_controller,
        if native_controller { 0 } else { 3 },
        2,
        if native_controller { 8 } else { 4 },
    )
}

fn custom_mode_config_with(
    sequence_len: u16,
    sequence: &[u8],
    native_controller: bool,
    color_scheme: u8,
    mode_flags: u8,
    rectangle_alignment: u8,
) -> [u8; 128] {
    let mut packets = [0u8; 120];
    let mut cursor = 0;
    let mut display = DisplayConfig::zeroed();
    display.set_pixel_width(296);
    display.set_pixel_height(128);
    display.set_color_scheme(color_scheme);
    let display_body = cursor + 2;
    packets[cursor] = 0;
    packets[cursor + 1] = DisplayConfig::<[u8; 46]>::ID;
    display.encode(&mut packets[display_body..]).unwrap();
    cursor += 2 + DisplayConfig::<[u8; 46]>::HEAD_LEN;

    let mode_body_len =
        od_proto::generated::tlv_schema::DisplayMode::<'static>::HEAD_LEN + sequence.len() + 7;
    packets[cursor] = 0;
    packets[cursor + 1] = od_proto::generated::tlv_schema::DisplayMode::<'static>::ID;
    packets[cursor + 2..cursor + 4].copy_from_slice(&(mode_body_len as u16).to_le_bytes());
    let body = cursor + 4;
    packets[body] = 0;
    packets[body + 1] = 0;
    packets[body + 14] = color_scheme;
    packets[body + 15] = 1;
    packets[body + 19] = 0;
    packets[body + 35..body + 37].copy_from_slice(&sequence_len.to_le_bytes());
    let sequence_start = body + 37;
    packets[sequence_start..sequence_start + sequence.len()].copy_from_slice(sequence);
    let extension = sequence_start + sequence.len();
    packets[extension..extension + 7].copy_from_slice(&[
        1,
        mode_flags,
        0,
        0,
        0,
        0,
        rectangle_alignment,
    ]);
    cursor += 4 + mode_body_len;

    if native_controller {
        packets[cursor] = 0;
        packets[cursor + 1] = 0xb3;
        packets[cursor + 2..cursor + 4].copy_from_slice(&12u16.to_le_bytes());
        packets[cursor + 4..cursor + 16]
            .copy_from_slice(&[0, 0, 1, 0, 0, 0, 0x7f, 0, 0, 0xff, 0xff, 0xff]);
        cursor += 16;
    }
    let mut config = [0u8; 128];
    let len = encode_config(&packets[..cursor], &mut config).unwrap();
    config[len..].fill(0);
    config
}

fn duplicate_matching_mode_config(config: &[u8]) -> [u8; 256] {
    const DISPLAY_MODE_PACKET_HEADER_LEN: usize = 2 * size_of::<u8>() + size_of::<u16>();
    const DISPLAY_MODE_PACKET_ID: u8 = od_proto::generated::tlv_schema::DisplayMode::<'static>::ID;

    let total_len = usize::from(u16::from_le_bytes([config[0], config[1]]));
    let packets_end = total_len - CONFIG_CRC_LEN;
    let packets = &config[CONFIG_HEADER_LEN..packets_end];
    let mut reader = PacketReader::new(packets);
    let mut matching_mode_range = None;
    while let Some(packet) = reader.next_packet().unwrap() {
        if packet.id != DISPLAY_MODE_PACKET_ID || packet.body.get(0..2) != Some(&[0, 0]) {
            continue;
        }
        let packet_end = packets.len() - reader.remaining().len();
        let packet_start = packet_end - packet.body.len() - DISPLAY_MODE_PACKET_HEADER_LEN;
        matching_mode_range = Some((packet_start, packet_end));
        break;
    }
    let (mode_start, mode_end) = matching_mode_range.expect("fixture contains its selected mode");

    let mut duplicated_packets = [0u8; 240];
    duplicated_packets[..packets.len()].copy_from_slice(packets);
    let duplicate_start = packets.len();
    let duplicate_end = duplicate_start + mode_end - mode_start;
    duplicated_packets[duplicate_start..duplicate_end]
        .copy_from_slice(&packets[mode_start..mode_end]);

    let mut duplicated_config = [0u8; 256];
    let length = encode_config(&duplicated_packets[..duplicate_end], &mut duplicated_config)
        .expect("duplicated fixture fits");
    duplicated_config[length..].fill(0);
    duplicated_config
}

struct FixedSequenceDecoder {
    calls: u8,
    result: &'static [u8],
}

impl RawDeflateDecoder for FixedSequenceDecoder {
    type Error = ();

    fn decode_raw(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<RawDeflateProgress, Self::Error> {
        self.calls += 1;
        if output.len() < self.result.len() {
            return Ok(RawDeflateProgress {
                consumed: 0,
                written: 0,
                status: RawDeflateStatus::NeedOutput,
            });
        }
        output[..self.result.len()].copy_from_slice(self.result);
        Ok(RawDeflateProgress {
            consumed: input.len(),
            written: self.result.len(),
            status: RawDeflateStatus::Finished,
        })
    }
}

struct ProgressDecoder(RawDeflateProgress);

impl RawDeflateDecoder for ProgressDecoder {
    type Error = ();

    fn decode_raw(
        &mut self,
        _input: &[u8],
        _output: &mut [u8],
    ) -> Result<RawDeflateProgress, Self::Error> {
        Ok(self.0)
    }
}

struct FailingSequenceDecoder {
    calls: u8,
}

impl RawDeflateDecoder for FailingSequenceDecoder {
    type Error = ();

    fn decode_raw(
        &mut self,
        _input: &[u8],
        _output: &mut [u8],
    ) -> Result<RawDeflateProgress, Self::Error> {
        self.calls += 1;
        Err(())
    }
}

#[test]
fn mode_extraction_preserves_decoder_failure_before_later_duplicate() {
    use od_proto::drive_modes::{ConfiguredDriveMode, ModeResolveError};

    let single_mode = custom_mode_config(
        0x800c,
        &[0x01, 0x07, 0x00, 0xf8, 0xff, 0, 12, 1, 1, 0, 0, 3],
        false,
    );
    let duplicate_modes = duplicate_matching_mode_config(&single_mode);
    let total_len = usize::from(u16::from_le_bytes([duplicate_modes[0], duplicate_modes[1]]));
    let envelope = FlexEnvelope::parse_validated(&duplicate_modes[..total_len]).unwrap();

    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0),
        Err(od_proto::config::ConfigError::InvalidBody)
    );

    let mut decoder = FailingSequenceDecoder { calls: 0 };
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &envelope,
            0,
            0,
            &mut decoder,
            Some(&mut [0; 32]),
        ),
        Err(ModeResolveError::Decoder(()))
    );
    assert_eq!(decoder.calls, 1);
}

fn native_mode_config_with_waveforms(draw: u8, clear: u8) -> [u8; 128] {
    let config = custom_mode_config(0, &[], true);
    let total_len = usize::from(u16::from_le_bytes([config[0], config[1]]));
    let packet_len = total_len - 5;
    let mut packets = [0u8; 120];
    packets[..packet_len].copy_from_slice(&config[3..3 + packet_len]);
    // DisplayConfig wire packet followed by DisplayMode body. The LUT slots
    // are fixed fields in the generated 0xAE header.
    let mode_body = 2 + DisplayConfig::<[u8; 46]>::HEAD_LEN + 4;
    const MODE_LUT_SLOT_OFFSET: usize = 19;
    packets[mode_body + MODE_LUT_SLOT_OFFSET] = draw;
    packets[mode_body + MODE_LUT_SLOT_OFFSET + 1] = clear;
    let mut updated = [0u8; 128];
    let len = encode_config(&packets[..packet_len], &mut updated).unwrap();
    updated[len..].fill(0);
    updated
}

#[test]
fn capabilities_are_derived_from_the_matching_parsed_flex_instance() {
    let bytes = parsed_config_fixture();
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    let mono = DriveModeCapabilities::from_flex(&envelope, 0).unwrap();
    assert!(mono.supports_fast_mono());
    assert!(mono.supports_rectangle());
    assert!(mono.supports_hold_code());
    assert!(mono.is_1bpp());
    assert!(!mono.supports_colour16());
    assert_eq!((mono.width(), mono.height()), (296, 128));

    let colour = DriveModeCapabilities::from_flex(&envelope, 1).unwrap();
    assert!(colour.supports_colour16());
    assert!(!colour.supports_fast_mono());
    assert!(!colour.supports_rectangle());
    assert!(!colour.supports_hold_code());
    assert!(!colour.is_1bpp());
    assert!(colour.partial_requires_full_frame());

    let split_layout = DriveModeCapabilities::from_flex(&envelope, 2).unwrap();
    assert!(!split_layout.supports_rectangle());

    let area_only = DriveModeCapabilities::from_flex(&envelope, 3).unwrap();
    assert!(area_only.supports_rectangle());
    assert!(!area_only.supports_partial_update());
    let area_mode = od_proto::drive_modes::ConfiguredDriveMode::from_flex(&envelope, 3, 3)
        .unwrap()
        .unwrap();
    assert_eq!(area_mode.rectangle_alignment(), 4);
    assert!(
        !od_proto::drive_modes::ConfiguredDriveMode::from_flex(&envelope, 3, 4)
            .unwrap()
            .unwrap()
            .supports_rectangle()
    );
    let mut area_state = PartialState::new();
    area_state.record_full_refresh(Some(0x100));
    assert_eq!(
        area_state.plan_rectangle(
            &envelope,
            3,
            3,
            PartialRect {
                x: 4,
                y: 0,
                w: 4,
                h: 4
            },
        ),
        Ok(PartialOutcome::RectangleSupported {
            old_etag: 0x100,
            mode_index: 3,
        })
    );
}

#[test]
fn partial_update_needs_no_display_mode_and_honors_full_frame_requirement() {
    let bytes = display_only_config(1);
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    let caps = DriveModeCapabilities::from_flex(&envelope, 0).unwrap();
    assert!(caps.supports_partial_update());
    assert!(!caps.supports_fast_mono());

    let region = PartialRect {
        x: 8,
        y: 0,
        w: 16,
        h: 8,
    };
    let mut state = PartialState::new();
    state.record_full_refresh(Some(0x200));
    assert_eq!(
        state.plan_partial(&caps, region, DriveModeKind::FastMono),
        Ok(PartialOutcome::PartialSupported {
            old_etag: 0x200,
            mode: DriveModeKind::FastMono,
        })
    );
    assert_eq!(
        state.plan_partial(
            &caps,
            PartialRect { x: 4, ..region },
            DriveModeKind::FastMono
        ),
        Err(DriveModeError::RectUnaligned)
    );

    let bytes = display_only_config(2);
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    let caps = DriveModeCapabilities::from_flex(&envelope, 0).unwrap();
    assert!(caps.partial_requires_full_frame());
    assert_eq!(
        state.plan_partial(&caps, region, DriveModeKind::FastMono),
        Err(DriveModeError::UnsupportedMode)
    );
    assert!(state
        .plan_partial(
            &caps,
            PartialRect {
                x: 0,
                y: 0,
                w: 296,
                h: 128
            },
            DriveModeKind::FastMono,
        )
        .is_ok());
}

#[test]
fn rectangle_planning_handles_native_and_uninspected_compressed_modes() {
    use od_proto::drive_modes::{ConfiguredDriveMode, FastStreamRequirement, RectangleModeSupport};

    let native = custom_mode_config(0, &[], true);
    let len = usize::from(u16::from_le_bytes([native[0], native[1]]));
    let envelope = FlexEnvelope::parse_validated(&native[..len]).unwrap();
    let mode = ConfiguredDriveMode::from_flex(&envelope, 0, 0)
        .unwrap()
        .unwrap();
    assert_eq!(mode.rectangle_support(), RectangleModeSupport::Supported);
    assert_eq!(
        mode.fast_stream_requirement(),
        FastStreamRequirement::NotFast
    );
    let native_fast = custom_mode_config_with(0, &[], true, 0, 4, 8);
    let len = usize::from(u16::from_le_bytes([native_fast[0], native_fast[1]]));
    let envelope = FlexEnvelope::parse_validated(&native_fast[..len]).unwrap();
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .fast_stream_requirement(),
        FastStreamRequirement::CurrentFrameOnly
    );
    for invalid_waveforms in [[0xff, 0xff], [0, 0xfe]] {
        let invalid = native_mode_config_with_waveforms(invalid_waveforms[0], invalid_waveforms[1]);
        let len = usize::from(u16::from_le_bytes([invalid[0], invalid[1]]));
        let envelope = FlexEnvelope::parse_validated(&invalid[..len]).unwrap();
        assert_eq!(
            ConfiguredDriveMode::from_flex(&envelope, 0, 0)
                .unwrap()
                .unwrap()
                .rectangle_support(),
            RectangleModeSupport::Unsupported
        );
    }
    let mut state = PartialState::new();
    state.record_full_refresh(Some(0x1234));
    assert!(state
        .plan_rectangle(
            &envelope,
            0,
            0,
            PartialRect {
                x: 8,
                y: 0,
                w: 8,
                h: 8
            },
        )
        .is_ok());

    let compressed = custom_mode_config(0x8001, &[0], false);
    let len = usize::from(u16::from_le_bytes([compressed[0], compressed[1]]));
    let envelope = FlexEnvelope::parse_validated(&compressed[..len]).unwrap();
    let mode = ConfiguredDriveMode::from_flex(&envelope, 0, 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        mode.rectangle_support(),
        RectangleModeSupport::CompressedSequenceUninspected
    );
    assert_eq!(
        state.plan_rectangle(
            &envelope,
            0,
            0,
            PartialRect {
                x: 4,
                y: 0,
                w: 4,
                h: 8
            },
        ),
        Err(DriveModeError::UnsupportedMode)
    );

    for invalid_sequence in [
        // WINDOW pair kind 2 is reserved by the firmware parser.
        &[0, 12, 1, 2, 0, 0, 3][..],
        // A window installed after IMAGE cannot constrain that image stream.
        &[0, 3, 0, 12, 1, 0, 0x24][..],
        // Selecting CS 2 makes rectangle drawing unavailable.
        &[0, 8, 1, 0, 0, 12, 1, 0, 0x24, 0, 3][..],
        // SUBST count zero is rejected by the firmware parser.
        &[0, 2, 0, 0, 12, 1, 1, 0, 0, 3][..],
    ] {
        let invalid = custom_mode_config(invalid_sequence.len() as u16, invalid_sequence, false);
        let len = usize::from(u16::from_le_bytes([invalid[0], invalid[1]]));
        let envelope = FlexEnvelope::parse_validated(&invalid[..len]).unwrap();
        let mode = ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap();
        assert_eq!(mode.rectangle_support(), RectangleModeSupport::Unsupported);
    }

    let invalid_after_window = custom_mode_config(9, &[0, 12, 1, 1, 0, 0, 3, 0, 0x7f], false);
    let len = usize::from(u16::from_le_bytes([
        invalid_after_window[0],
        invalid_after_window[1],
    ]));
    let envelope = FlexEnvelope::parse_validated(&invalid_after_window[..len]).unwrap();
    let mode = ConfiguredDriveMode::from_flex(&envelope, 0, 0)
        .unwrap()
        .unwrap();
    assert!(!mode.sequence_has_window());
    assert_eq!(mode.rectangle_support(), RectangleModeSupport::Unsupported);

    let fast_two_plane = custom_mode_config_with(7, &[0, 12, 1, 1, 0, 0, 3], false, 1, 4, 8);
    let len = usize::from(u16::from_le_bytes([fast_two_plane[0], fast_two_plane[1]]));
    let envelope = FlexEnvelope::parse_validated(&fast_two_plane[..len]).unwrap();
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .rectangle_support(),
        RectangleModeSupport::Unsupported
    );

    let fast_mono_slices = custom_mode_config_with(
        13,
        &[0, 12, 1, 1, 0, 0, 7, 0, 2, 0, 7, 1, 2],
        false,
        0,
        4,
        8,
    );
    let len = usize::from(u16::from_le_bytes([
        fast_mono_slices[0],
        fast_mono_slices[1],
    ]));
    let envelope = FlexEnvelope::parse_validated(&fast_mono_slices[..len]).unwrap();
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .fast_stream_requirement(),
        FastStreamRequirement::OldAndNewPlanes
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .rectangle_support(),
        RectangleModeSupport::Supported
    );

    let single_slice = custom_mode_config(9, &[0, 12, 1, 1, 0, 0, 7, 0, 1], false);
    let len = usize::from(u16::from_le_bytes([single_slice[0], single_slice[1]]));
    let envelope = FlexEnvelope::parse_validated(&single_slice[..len]).unwrap();
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .rectangle_support(),
        RectangleModeSupport::FullFrameOnly
    );
    assert!(state
        .plan_rectangle(
            &envelope,
            0,
            0,
            PartialRect {
                x: 0,
                y: 0,
                w: 296,
                h: 128
            },
        )
        .is_ok());

    let changing_slice_count = custom_mode_config(
        17,
        &[0, 12, 1, 1, 0, 0, 7, 0, 2, 0, 7, 1, 2, 0, 7, 0, 1],
        false,
    );
    let len = usize::from(u16::from_le_bytes([
        changing_slice_count[0],
        changing_slice_count[1],
    ]));
    let envelope = FlexEnvelope::parse_validated(&changing_slice_count[..len]).unwrap();
    assert_eq!(
        ConfiguredDriveMode::from_flex(&envelope, 0, 0)
            .unwrap()
            .unwrap()
            .rectangle_support(),
        RectangleModeSupport::Unsupported
    );
}

#[test]
fn compressed_mode_inspection_uses_optional_caller_scratch() {
    use od_proto::drive_modes::{
        ConfiguredDriveMode, ModeResolveError, RectangleModeSupport, RectanglePlanError,
    };

    // This stored raw-DEFLATE payload expands to WINDOW followed by IMAGE.
    let compressed = custom_mode_config(
        0x800c,
        &[0x01, 0x07, 0x00, 0xf8, 0xff, 0, 12, 1, 1, 0, 0, 3],
        false,
    );
    let len = usize::from(u16::from_le_bytes([compressed[0], compressed[1]]));
    let envelope = FlexEnvelope::parse_validated(&compressed[..len]).unwrap();
    let mut decoder = FixedSequenceDecoder {
        calls: 0,
        result: &[0, 12, 1, 1, 0, 0, 3],
    };

    let unresolved =
        ConfiguredDriveMode::from_flex_with_decoder(&envelope, 0, 0, &mut decoder, None)
            .unwrap()
            .unwrap();
    assert_eq!(decoder.calls, 0);
    assert_eq!(
        unresolved.rectangle_support(),
        RectangleModeSupport::CompressedSequenceUninspected
    );

    let mut state = PartialState::new();
    state.record_full_refresh(Some(0x1234));
    assert_eq!(
        state.plan_rectangle_with_decoder(
            &envelope,
            0,
            0,
            PartialRect {
                x: 4,
                y: 0,
                w: 4,
                h: 8
            },
            &mut decoder,
            None,
        ),
        Err(RectanglePlanError::CompressedSequenceUninspected)
    );
    assert_eq!(decoder.calls, 0);

    let mut scratch = [0u8; 32];
    let resolved = ConfiguredDriveMode::from_flex_with_decoder(
        &envelope,
        0,
        0,
        &mut decoder,
        Some(&mut scratch),
    )
    .unwrap()
    .unwrap();
    assert_eq!(decoder.calls, 1);
    assert_eq!(
        resolved.rectangle_support(),
        RectangleModeSupport::Supported
    );

    let mut short_decoder = FixedSequenceDecoder {
        calls: 0,
        result: &[0, 12, 1, 1, 0, 0, 3],
    };
    let mut short_scratch = [0u8; 2];
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &envelope,
            0,
            0,
            &mut short_decoder,
            Some(&mut short_scratch),
        ),
        Err(ModeResolveError::OutputBufferTooSmall)
    );

    let stored_len = 12;
    let mut scratch = [0u8; 32];
    for (progress, expected) in [
        (
            RawDeflateProgress {
                consumed: stored_len,
                written: 0,
                status: RawDeflateStatus::Finished,
            },
            ModeResolveError::EmptySequence,
        ),
        (
            RawDeflateProgress {
                consumed: stored_len - 1,
                written: 7,
                status: RawDeflateStatus::Finished,
            },
            ModeResolveError::TrailingInput,
        ),
        (
            RawDeflateProgress {
                consumed: stored_len + 1,
                written: 7,
                status: RawDeflateStatus::Finished,
            },
            ModeResolveError::InvalidDecoderProgress,
        ),
        (
            RawDeflateProgress {
                consumed: stored_len,
                written: scratch.len() + 1,
                status: RawDeflateStatus::Finished,
            },
            ModeResolveError::InvalidDecoderProgress,
        ),
        (
            RawDeflateProgress {
                consumed: stored_len,
                written: 0,
                status: RawDeflateStatus::NeedInput,
            },
            ModeResolveError::IncompleteStream,
        ),
    ] {
        let mut progress_decoder = ProgressDecoder(progress);
        assert_eq!(
            ConfiguredDriveMode::from_flex_with_decoder(
                &envelope,
                0,
                0,
                &mut progress_decoder,
                Some(&mut scratch),
            ),
            Err(expected)
        );
    }
}

#[test]
fn two_devices_maintain_independent_partial_state_and_stale_etag_cannot_survive() {
    let caps = sample_caps();
    let rect = PartialRect {
        x: 8,
        y: 16,
        w: 32,
        h: 24,
    };

    let mut dev_a = PartialState::new();
    let mut dev_b = PartialState::new();

    dev_a.record_full_refresh(Some(0xaaaa_0001));
    dev_b.record_full_refresh(Some(0xbbbb_0001));

    // Invalidate dev_a (e.g. stale ETag); dev_b remains unaffected.
    dev_a.invalidate(InvalidationReason::StaleEtag);
    assert_eq!(
        dev_a
            .plan_partial(&caps, rect, DriveModeKind::FastMono)
            .unwrap(),
        PartialOutcome::FullRefreshRequired(InvalidationReason::StaleEtag)
    );
    assert_eq!(
        dev_b
            .plan_partial(&caps, rect, DriveModeKind::FastMono)
            .unwrap(),
        PartialOutcome::PartialSupported {
            old_etag: 0xbbbb_0001,
            mode: DriveModeKind::FastMono
        }
    );

    // Full refresh recovery restores partial capability with the new ETag.
    dev_a.record_full_refresh(Some(0xaaaa_0002));
    let aligned_rect = PartialRect { x: 16, ..rect };
    let bytes = parsed_config_fixture();
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    assert_eq!(
        dev_a.plan_rectangle(&envelope, 0, 0, aligned_rect).unwrap(),
        PartialOutcome::RectangleSupported {
            old_etag: 0xaaaa_0002,
            mode_index: 0,
        }
    );
}

#[test]
fn mode_selection_rectangle_validation_and_invalidations() {
    let caps = sample_caps();
    let bytes = parsed_config_fixture();
    let total_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let envelope = FlexEnvelope::parse_validated(&bytes[..total_len]).unwrap();
    let mut state = PartialState::new();
    state.record_full_refresh(Some(0x1234_5678));

    let valid_rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, valid_rect, DriveModeKind::Colour16),
        Err(DriveModeError::UnsupportedMode)
    );

    let unaligned = PartialRect {
        x: 4,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, unaligned, DriveModeKind::FastMono),
        Err(DriveModeError::RectUnaligned)
    );

    let oob = PartialRect {
        x: 288,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, oob, DriveModeKind::FastMono),
        Err(DriveModeError::RectOutOfBounds)
    );
    let mono_mode = od_proto::drive_modes::ConfiguredDriveMode::from_flex(&envelope, 0, 0)
        .unwrap()
        .unwrap();
    assert_eq!(mono_mode.rectangle_alignment(), 16);
    let eight_pixel_rect = PartialRect {
        x: 8,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_rectangle(&envelope, 0, mono_mode.mode_index(), eight_pixel_rect,),
        Err(DriveModeError::RectUnaligned)
    );
    assert_eq!(
        state.plan_rectangle(&envelope, 1, 1, valid_rect,),
        Err(DriveModeError::UnsupportedMode)
    );

    for reason in [
        InvalidationReason::ExternalUpdate,
        InvalidationReason::Reboot,
        InvalidationReason::Reconnect,
        InvalidationReason::DeviceChanged,
    ] {
        state.record_partial_commit(0x9999_0001);
        state.invalidate(reason);
        assert_eq!(
            state
                .plan_partial(&caps, valid_rect, DriveModeKind::FastMono)
                .unwrap(),
            PartialOutcome::FullRefreshRequired(reason)
        );
    }
}
