//! OD-118 tests: per-mode `hold_code_mask` & `held_k_code` retention and
//! `ConfiguredDriveMode::single_pass_hold_spec` validation.

use od_proto::config::{encode_config, FlexEnvelope};
use od_proto::drive_modes::{ConfiguredDriveMode, HoldCodeSpec, PanelCode};
use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};
use od_proto::generated::wire_constants as wire;

fn build_config_with_mode(
    display_scheme: wire::ColorScheme,
    mode_index: u8,
    mode_scheme: u8,
    passes: u8,
    ext: Option<&[u8]>,
) -> Vec<u8> {
    const CONFIG_ID: u8 = DisplayConfig::<[u8; 46]>::ID;
    const MODE_ID: u8 = DisplayMode::<'static>::ID;
    const DISPLAY_BODY_LEN: usize = DisplayConfig::<[u8; 46]>::HEAD_LEN;
    const MODE_HEAD_LEN: usize = DisplayMode::<'static>::HEAD_LEN;

    let mut packets = Vec::new();
    // DisplayConfig packet (fixed-size TLV: [packet_number, id, body...])
    let mut disp = [0u8; DISPLAY_BODY_LEN];
    disp[0] = 0; // instance_number
    disp[4..6].copy_from_slice(&64u16.to_le_bytes());
    disp[6..8].copy_from_slice(&32u16.to_le_bytes());
    disp[21] = display_scheme as u8;
    packets.push(0);
    packets.push(CONFIG_ID);
    packets.extend_from_slice(&disp);

    // DisplayMode packet (variable-size TLV: [packet_number, id, body_len_le16, body...])
    let seq: &[u8] = &[0, 12, 1, 1, 0, 0, 3]; // WINDOW + IMAGE
    let ext_len = ext.map_or(0, <[u8]>::len);
    let body_len = MODE_HEAD_LEN + seq.len() + ext_len;
    let mut body = vec![0u8; body_len];
    body[0] = 0; // instance_number
    body[1] = mode_index;
    body[14] = mode_scheme;
    body[15] = passes;
    body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
    body[MODE_HEAD_LEN..MODE_HEAD_LEN + seq.len()].copy_from_slice(seq);
    if let Some(ext_bytes) = ext {
        body[MODE_HEAD_LEN + seq.len()..].copy_from_slice(ext_bytes);
    }
    packets.push(0);
    packets.push(MODE_ID);
    packets.extend_from_slice(&(body_len as u16).to_le_bytes());
    packets.extend_from_slice(&body);

    let mut out = [0u8; 512];
    let len = encode_config(&packets, &mut out).expect("encode config");
    out[..len].to_vec()
}

#[test]
fn preserves_absent_and_sentinel_hold_fields_per_mode() {
    // 1. Absent extension -> None / None
    let raw = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 1, None);
    let env = FlexEnvelope::parse(&raw).expect("parse");
    let m = ConfiguredDriveMode::from_flex(&env, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m.hold_code_mask(), None);
    assert_eq!(m.held_k_code(), None);
    assert_eq!(m.single_pass_hold_spec(), None);

    // 2. Present with 0 mask and 0xFF (OD_DRIVE_MODE_HELD_K_NONE) sentinel
    let ext_zero = [
        wire::OD_DRIVE_MODE_EXT_VERSION as u8,
        wire::OD_DRIVE_MODE_FLAG_AREA as u8,
        0,
        wire::OD_DRIVE_MODE_SCRUB_NONE as u8,
        0x00, // hold_code_mask = 0
        wire::OD_DRIVE_MODE_HELD_K_NONE as u8,
        8,
    ];
    let raw = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 1, Some(&ext_zero));
    let env = FlexEnvelope::parse(&raw).expect("parse");
    let m = ConfiguredDriveMode::from_flex(&env, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m.hold_code_mask(), Some(0x00));
    assert_eq!(m.held_k_code(), Some(0xFF));
    assert_eq!(m.single_pass_hold_spec(), None);

    // 3. Present with 0xFF mask sentinel
    let ext_ff = [
        wire::OD_DRIVE_MODE_EXT_VERSION as u8,
        wire::OD_DRIVE_MODE_FLAG_AREA as u8,
        0,
        wire::OD_DRIVE_MODE_SCRUB_NONE as u8,
        0xFF, // hold_code_mask = 0xFF sentinel
        0x02,
        8,
    ];
    let raw = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 1, Some(&ext_ff));
    let env = FlexEnvelope::parse(&raw).expect("parse");
    let m = ConfiguredDriveMode::from_flex(&env, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m.hold_code_mask(), Some(0xFF));
    assert_eq!(m.held_k_code(), Some(0x02));
    assert_eq!(m.single_pass_hold_spec(), None);
}

#[test]
fn valid_single_pass_hold_spec_and_rejections() {
    // Valid BWRY (2bpp, max code 3): hold_code_mask = 0x08 (bit 3 -> code 3), held_k = 2
    let ext_valid = [
        wire::OD_DRIVE_MODE_EXT_VERSION as u8,
        wire::OD_DRIVE_MODE_FLAG_AREA as u8,
        0,
        wire::OD_DRIVE_MODE_SCRUB_NONE as u8,
        0x08, // bit 3 -> hold_code = 3
        0x02, // held_k_code = 2
        8,
    ];
    let raw = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 1, Some(&ext_valid));
    let env = FlexEnvelope::parse(&raw).expect("parse");
    let m = ConfiguredDriveMode::from_flex(&env, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m.hold_code_mask(), Some(0x08));
    assert_eq!(m.held_k_code(), Some(0x02));
    assert_eq!(
        m.single_pass_hold_spec(),
        Some(HoldCodeSpec {
            hold_code: PanelCode::from_raw(3),
            held_k_code: Some(PanelCode::from_raw(2)),
        })
    );

    // Multi-pass (passes = 2) -> rejected
    let raw_mp = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 2, Some(&ext_valid));
    let env_mp = FlexEnvelope::parse(&raw_mp).expect("parse");
    let m_mp = ConfiguredDriveMode::from_flex(&env_mp, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m_mp.single_pass_hold_spec(), None);

    // 1-bpp Mono -> rejected even with hold_code_mask set
    let raw_mono = build_config_with_mode(wire::ColorScheme::Mono, 1, 0xFF, 1, Some(&ext_valid));
    let env_mono = FlexEnvelope::parse(&raw_mono).expect("parse");
    let m_mono = ConfiguredDriveMode::from_flex(&env_mono, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m_mono.single_pass_hold_spec(), None);

    // 2-plane BWR / Gray4 -> rejected (not supported by single-plane hold raster)
    let raw_bwr = build_config_with_mode(wire::ColorScheme::Bwr, 1, 0xFF, 1, Some(&ext_valid));
    let env_bwr = FlexEnvelope::parse(&raw_bwr).expect("parse");
    let m_bwr = ConfiguredDriveMode::from_flex(&env_bwr, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m_bwr.single_pass_hold_spec(), None);

    // High-bit out-of-range mask on 2-bpp BWRY (0x88 has bit 7 > max_code 3) -> rejected
    let ext_high_bit = [
        wire::OD_DRIVE_MODE_EXT_VERSION as u8,
        wire::OD_DRIVE_MODE_FLAG_AREA as u8,
        0,
        wire::OD_DRIVE_MODE_SCRUB_NONE as u8,
        0x88, // bit 3 + invalid bit 7 for 2-bpp
        wire::OD_DRIVE_MODE_HELD_K_NONE as u8,
        8,
    ];
    let raw_hi = build_config_with_mode(wire::ColorScheme::Bwry, 1, 0xFF, 1, Some(&ext_high_bit));
    let env_hi = FlexEnvelope::parse(&raw_hi).expect("parse");
    let m_hi = ConfiguredDriveMode::from_flex(&env_hi, 0, 1)
        .expect("resolve")
        .expect("present");
    assert_eq!(m_hi.hold_code_mask(), Some(0x88));
    assert_eq!(m_hi.single_pass_hold_spec(), None);
}
