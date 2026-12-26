#![cfg(feature = "photo-decode")]
//! OD-119 I2 & I3 verification:
//! - Hardware-free `od upload --render-only` + `--preview-out <PATH>` canonical dimensions,
//!   palette, packed byte length, SHA-256 / fingerprint hex, lossless RGB24 PNG preview
//!   round-trip, and unsupported combination rejection without opening any transport.
//! - `I3` cross-backend replay of the exact same photo source and tuning flags through both
//!   scripted BLE (`ScriptedBleTransport` with Pipe + streaming 512B-window zlib compression)
//!   and loopback TCP (`LoopbackLanServer` via `od upload --transport tcp`), asserting
//!   byte-for-byte identical canonical packed framebuffer bytes delivered to the receiver.

use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::process::Command;
use std::task::{Context, Poll, Waker};

use od_host::ble::{BleFaultScript, BleMtuLimits, ScriptedBleTransport};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, CoordinatorConfig, JobSpec, ResultLookup, RouteCapabilities,
    RouteKind, RouteSelection, TerminalOutcome,
};
use od_host::coordinator::Coordinator;
use od_host::lan::LoopbackLanServer;
use od_host::png_preview::encode_rgb24_png;
use od_host::report::sha256_hex;
use od_host::scripted::DeterministicClock;
use od_host::update::{
    AsyncTransport, CompressionPolicy, Display, IndexedFrame, UpdateKind, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    decode_and_fit_image_with, dither_image_file_with, DecodeLimits, DisplayPalette,
    DitherAlgorithm, FitMode, RenderSettings, Rotation, SourceTransform,
};
use od_proto::direct::TransferCapabilities;

fn write_test_photo_png(tag: &str, width: u16, height: u16) -> PathBuf {
    let mut rgb = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
    for y in 0..usize::from(height) {
        for x in 0..usize::from(width) {
            // Asymmetric color & luminance pattern so rotation, fit, tone, and dithering are all sensitive.
            let r = ((x * 255) / usize::from(width.max(1))) as u8;
            let g = ((y * 255) / usize::from(height.max(1))) as u8;
            let b = if x < usize::from(width) / 3 && y < usize::from(height) / 2 {
                240
            } else if (x + y) % 5 == 0 {
                20
            } else {
                180
            };
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let png = encode_rgb24_png(width, height, &rgb).expect("encode test source PNG");
    let path = std::env::temp_dir().join(format!("od119_photo_{tag}_{}.png", std::process::id()));
    std::fs::write(&path, png).expect("write test source PNG");
    path
}

/// Encodes a valid ITU-T.81 24x16 baseline sequential DCT (`SOF0`, 4:4:4 YCbCr) JPEG
/// with 6 distinct colored 8x8 blocks (black, white, red, yellow, blue, green) so
/// `od upload` exercises real JPEG file decoding (`zune-jpeg`) without external fixtures.
fn write_test_photo_jpeg(tag: &str) -> PathBuf {
    const DC_COUNTS: [u8; 16] = [0, 0, 3, 8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const DC_SYMS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    const DC_CODE: [(u16, u8); 12] = [
        (0b000, 3),
        (0b001, 3),
        (0b010, 3),
        (0b0110, 4),
        (0b0111, 4),
        (0b1000, 4),
        (0b1001, 4),
        (0b1010, 4),
        (0b1011, 4),
        (0b1100, 4),
        (0b1101, 4),
        (0b11100, 5),
    ];

    struct JpegBitWriter {
        bytes: Vec<u8>,
        acc: u32,
        bits: u8,
    }
    impl JpegBitWriter {
        fn push_bits(&mut self, val: u16, nbits: u8) {
            self.acc = (self.acc << nbits) | (u32::from(val) & ((1u32 << nbits) - 1));
            self.bits += nbits;
            while self.bits >= 8 {
                self.bits -= 8;
                let b = ((self.acc >> self.bits) & 0xFF) as u8;
                self.bytes.push(b);
                if b == 0xFF {
                    self.bytes.push(0x00);
                }
            }
        }
        fn finish(mut self) -> Vec<u8> {
            if self.bits > 0 {
                let pad = 8 - self.bits;
                self.push_bits((1u16 << pad) - 1, pad);
            }
            self.bytes
        }
    }

    let mut jpg = Vec::with_capacity(256);
    jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
    jpg.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]); // DQT table 0
    jpg.extend_from_slice(&[1u8; 64]);
    jpg.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x10, 0x00, 0x18, 0x03, 0x01, 0x11, 0x00, 0x02, 0x11,
        0x00, 0x03, 0x11, 0x00,
    ]); // SOF0 24x16 4:4:4
    jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x1F, 0x00]); // DHT DC 0
    jpg.extend_from_slice(&DC_COUNTS);
    jpg.extend_from_slice(&DC_SYMS);
    jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x10]); // DHT AC 0 (EOB only)
    let mut ac_counts = [0u8; 16];
    ac_counts[0] = 1;
    jpg.extend_from_slice(&ac_counts);
    jpg.push(0x00);
    jpg.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x3F, 0x00,
    ]); // SOS

    let mcus_ycbcr: [[u8; 3]; 6] = [
        [0, 128, 128],
        [255, 128, 128],
        [76, 85, 255],
        [226, 0, 148],
        [29, 255, 107],
        [150, 44, 21],
    ];
    let mut bw = JpegBitWriter {
        bytes: Vec::new(),
        acc: 0,
        bits: 0,
    };
    let mut prev_dc = [0i16; 3];
    for mcu in mcus_ycbcr {
        for c in 0..3 {
            let dc = (i16::from(mcu[c]) - 128) * 8;
            let diff = dc - prev_dc[c];
            prev_dc[c] = dc;
            let cat = if diff == 0 {
                0u8
            } else {
                (16 - diff.unsigned_abs().leading_zeros()) as u8
            };
            let (hcode, hlen) = DC_CODE[usize::from(cat)];
            bw.push_bits(hcode, hlen);
            if cat > 0 {
                let amp = if diff > 0 {
                    diff as u16
                } else {
                    ((1u16 << cat) - 1).wrapping_add_signed(diff)
                };
                bw.push_bits(amp, cat);
            }
            bw.push_bits(0, 1); // AC EOB
        }
    }
    jpg.extend_from_slice(&bw.finish());
    jpg.extend_from_slice(&[0xFF, 0xD9]); // EOI

    let path = std::env::temp_dir().join(format!("od119_photo_{tag}_{}.jpg", std::process::id()));
    std::fs::write(&path, jpg).expect("write test source JPEG");
    path
}

fn drive_ble<F: Future>(drv: impl Future, clock: &DeterministicClock, cli: F) -> F::Output {
    let mut d = pin!(drv);
    let mut c = pin!(cli);
    let mut cx = Context::from_waker(Waker::noop());
    let mut done = false;
    for _ in 0..10_000 {
        if let Poll::Ready(out) = c.as_mut().poll(&mut cx) {
            return out;
        }
        if !done && d.as_mut().poll(&mut cx).is_ready() {
            done = true;
        }
        if let Poll::Ready(out) = c.as_mut().poll(&mut cx) {
            return out;
        }
        if !done {
            let _ = clock.advance_to_pending_deadline();
        } else {
            panic!("BLE DisplayDriver exited before client future resolved");
        }
    }
    panic!("drive_ble exceeded poll limit");
}

#[test]
fn cli_render_only_emits_canonical_hash_preview_png_and_rejects_unsupported_combinations() {
    let od = env!("CARGO_BIN_EXE_od");
    let src_png = write_test_photo_png("render_only", 20, 14);
    let preview_png =
        std::env::temp_dir().join(format!("od119_preview_out_{}.png", std::process::id()));

    // 1. Hardware-free `--render-only` + `--preview-out` with explicit fit, rotation, palette, dither
    let out = Command::new(od)
        .args([
            "upload",
            "--render-only",
            "--panel",
            "32x16",
            "--palette",
            "ideal_bwr",
            "--dither",
            "floyd_steinberg",
            "--fit",
            "contain",
            "--rotate",
            "90",
            "--contrast",
            "1.15",
            "--auto-contrast",
            "--preview-out",
            preview_png.to_str().unwrap(),
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run od upload --render-only");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("valid render-only JSONL");
    assert_eq!(json["mode"], "render_only");
    assert_eq!(json["outcome"], "rendered");
    assert_eq!(json["width"], 32);
    assert_eq!(json["height"], 16);
    assert_eq!(json["color_scheme"], "bwr_dual_plane");
    assert_eq!(json["palette_id"], "ideal_bwr");
    assert_eq!(json["canonical_pixels_len"], 512);
    assert_eq!(json["packed_bytes"], 128); // 32 * 16 * 2 planes / 8 = 128 B

    let preview_disk_bytes = std::fs::read(&preview_png).expect("read written preview PNG");
    assert_eq!(json["preview_sha256"], sha256_hex(&preview_disk_bytes));

    // Verify preview PNG round-trips pixel-exact against `od-photo` direct render oracle!
    let palette = DisplayPalette::builtin_by_name("ideal_bwr").unwrap();
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::FloydSteinberg,
        contrast: 1.15,
        auto_contrast: true,
        ..RenderSettings::default()
    };
    let transform = SourceTransform {
        user_rotation: Rotation::Deg90,
        fit: FitMode::Contain,
        ..SourceTransform::default()
    };
    let (_norm, expected_render) = dither_image_file_with(
        &src_png,
        32,
        16,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .expect("direct od-photo oracle");
    let expected_packed = IndexedFrame {
        width: 32,
        height: 16,
        scheme: ColorScheme::BwrDualPlane,
        layout: FrameLayout::default(),
        pixels: expected_render.canonical_pixels.clone(),
    }
    .pack_full()
    .unwrap();
    assert_eq!(json["output_sha256"], sha256_hex(&expected_packed));
    assert_eq!(
        json["canonical_sha256"],
        sha256_hex(&expected_render.canonical_pixels)
    );

    let decoded_preview = decode_and_fit_image_with(
        &preview_png,
        32,
        16,
        SourceTransform::default(),
        DecodeLimits::default(),
    )
    .expect("decode written preview PNG via image crate");
    assert_eq!(decoded_preview.rgb, expected_render.preview_rgb);

    // 2. Mutant sensitivity: changing `--rotate 180` changes both `output_sha256` and `fingerprint`.
    let out_rot180 = Command::new(od)
        .args([
            "upload",
            "--render-only",
            "--panel",
            "32x16",
            "--palette",
            "ideal_bwr",
            "--dither",
            "floyd_steinberg",
            "--fit",
            "contain",
            "--rotate",
            "180",
            "--contrast",
            "1.15",
            "--auto-contrast",
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run render-only rotate 180");
    assert_eq!(out_rot180.status.code(), Some(0));
    let json_rot180: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out_rot180.stdout).trim()).unwrap();
    assert_ne!(json_rot180["output_sha256"], json["output_sha256"]);
    assert_ne!(json_rot180["fingerprint"], json["fingerprint"]);

    // 3. Preserves named fixture CLI in `--render-only` mode too (`mono_odd` -> 6 B).
    let fix_out = Command::new(od)
        .args(["upload", "--render-only", "mono_odd", "--jsonl"])
        .output()
        .expect("run render-only fixture");
    assert_eq!(fix_out.status.code(), Some(0));
    let fix_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&fix_out.stdout).trim()).unwrap();
    assert_eq!(fix_json["packed_bytes"], 6);
    assert_eq!(
        fix_json["output_sha256"],
        sha256_hex(&[0x55, 0x00, 0xff, 0x80, 0x55, 0x00])
    );

    // 3b. Real JPEG file input (`OD-119` checkbox 1: PNG/JPEG through OD-34) via `--render-only` + `--preview-out`
    let src_jpg = write_test_photo_jpeg("render_only_jpeg");
    let jpg_preview_png =
        std::env::temp_dir().join(format!("od119_jpeg_preview_out_{}.png", std::process::id()));
    let jpg_out = Command::new(od)
        .args([
            "upload",
            "--render-only",
            "--panel",
            "32x16",
            "--palette",
            "ideal_bwr",
            "--dither",
            "burkes",
            "--fit",
            "cover",
            "--rotate",
            "90",
            "--preview-out",
            jpg_preview_png.to_str().unwrap(),
            src_jpg.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run od upload --render-only on JPEG");
    assert_eq!(
        jpg_out.status.code(),
        Some(0),
        "JPEG render-only stderr: {}",
        String::from_utf8_lossy(&jpg_out.stderr)
    );
    let jpg_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&jpg_out.stdout).trim())
            .expect("valid JPEG render-only JSONL");
    assert_eq!(jpg_json["mode"], "render_only");
    assert_eq!(jpg_json["outcome"], "rendered");
    assert_eq!(jpg_json["packed_bytes"], 128);
    let (_jpg_norm, expected_jpg_render) = dither_image_file_with(
        &src_jpg,
        32,
        16,
        SourceTransform {
            user_rotation: Rotation::Deg90,
            fit: FitMode::Cover,
            ..SourceTransform::default()
        },
        DecodeLimits::default(),
        &palette,
        &RenderSettings {
            algorithm: DitherAlgorithm::Burkes,
            ..RenderSettings::default()
        },
    )
    .expect("direct od-photo JPEG decode + dither oracle");
    let expected_jpg_packed = IndexedFrame {
        width: 32,
        height: 16,
        scheme: ColorScheme::BwrDualPlane,
        layout: FrameLayout::default(),
        pixels: expected_jpg_render.canonical_pixels.clone(),
    }
    .pack_full()
    .unwrap();
    assert_eq!(jpg_json["output_sha256"], sha256_hex(&expected_jpg_packed));
    assert_eq!(
        jpg_json["canonical_sha256"],
        sha256_hex(&expected_jpg_render.canonical_pixels)
    );
    let decoded_jpg_preview = decode_and_fit_image_with(
        &jpg_preview_png,
        32,
        16,
        SourceTransform::default(),
        DecodeLimits::default(),
    )
    .expect("decode JPEG's rendered preview PNG");
    assert_eq!(decoded_jpg_preview.rgb, expected_jpg_render.preview_rgb);
    let _ = std::fs::remove_file(&src_jpg);
    let _ = std::fs::remove_file(&jpg_preview_png);

    // 4. Rejects unsupported combinations cleanly:
    //    (a) Incompatible 6-color Spectra palette on 1bpp Mono scripted device -> exit 3
    let bad_pal = Command::new(od)
        .args([
            "upload",
            "--render-only",
            "--device",
            "scripted-mono-odd",
            "--palette",
            "spectra_7_3_6color_v2",
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run incompatible palette");
    assert_eq!(bad_pal.status.code(), Some(3));
    let bad_pal_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&bad_pal.stdout).trim()).unwrap();
    assert_eq!(bad_pal_json["error_code"], "incompatible_palette");

    //    (b) Photo without `--panel` or scripted `--device` -> exit 2
    let no_dim = Command::new(od)
        .args([
            "upload",
            "--render-only",
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run missing dimensions");
    assert_eq!(no_dim.status.code(), Some(2));
    let no_dim_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&no_dim.stdout).trim()).unwrap();
    assert_eq!(no_dim_json["error_code"], "missing_panel_dimensions");

    let _ = std::fs::remove_file(&src_png);
    let _ = std::fs::remove_file(&preview_png);
}

#[test]
fn i3_same_photo_and_tuning_replays_identically_over_ble_and_tcp() {
    let od = env!("CARGO_BIN_EXE_od");
    let src_png = write_test_photo_png("i3_parity", 30, 22);

    // Target panel: 48x24 BWR dual-plane (`expected_frame_bytes = 48 * 24 * 2 / 8 = 288 B`)
    // with Pipe + streaming 512B-window zlib compression enabled on both BLE and TCP!
    let width = 48u16;
    let height = 24u16;
    let expected_bytes = 288u32;
    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: false,
    };

    // 1. Hardware-free CLI `--render-only` oracle with exact same photo and tuning flags.
    let render_cli = Command::new(od)
        .args([
            "upload",
            "--render-only",
            "--panel",
            "48x24",
            "--scheme",
            "bwr",
            "--dither",
            "atkinson",
            "--fit",
            "cover",
            "--rotate",
            "270",
            "--contrast",
            "1.2",
            "--exposure",
            "1.05",
            "--saturation",
            "1.15",
            "--auto-contrast",
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run render-only oracle");
    assert_eq!(render_cli.status.code(), Some(0));
    let render_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&render_cli.stdout).trim()).unwrap();
    let expected_sha = render_json["output_sha256"]
        .as_str()
        .expect("output_sha256")
        .to_string();
    assert_eq!(
        render_json["packed_bytes"],
        usize::try_from(expected_bytes).unwrap()
    );

    // 2. Replay through real `od upload --transport tcp` against `LoopbackLanServer` (Pipe + zlib).
    let tcp_srv = LoopbackLanServer::start(width, height, expected_bytes, caps)
        .expect("start loopback TCP server");
    let tcp_out = Command::new(od)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &tcp_srv.endpoint(),
            "--compression",
            "prefer",
            "--dither",
            "atkinson",
            "--fit",
            "cover",
            "--rotate",
            "270",
            "--contrast",
            "1.2",
            "--exposure",
            "1.05",
            "--saturation",
            "1.15",
            "--auto-contrast",
            src_png.to_str().unwrap(),
            "--jsonl",
        ])
        .output()
        .expect("run od upload over TCP");
    assert_eq!(
        tcp_out.status.code(),
        Some(0),
        "TCP upload stderr: {}",
        String::from_utf8_lossy(&tcp_out.stderr)
    );
    let tcp_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&tcp_out.stdout).trim()).unwrap();
    assert_eq!(tcp_json["outcome"], "completed");
    let tcp_delivered = tcp_srv.delivered_bytes();
    assert_eq!(
        tcp_delivered.len(),
        usize::try_from(expected_bytes).unwrap()
    );
    assert_eq!(sha256_hex(&tcp_delivered), expected_sha);

    // 3. Replay through scripted BLE (`ScriptedBleTransport` with real `ReadIdent` + `ReadConfig`
    //    probe + 244 B BLE GATT MTU + Pipe + streaming 512B-window zlib compression).
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "ble-i3-parity".into(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some("BLE I3 BWR Panel".into()),
                hardware_key: Some(HardwareKey::MacAddress([
                    0xE1, 0x96, 0xE3, 0x11, 0x22, 0x33,
                ])),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ingest BLE device");
    let clock = DeterministicClock::new();
    let mut ble_transport = ScriptedBleTransport::new(
        width,
        height,
        expected_bytes,
        caps,
        BleMtuLimits::from_att_mtu(Some(247), Some(244), Some(244)),
        BleFaultScript::None,
    );
    let mut auth = FakeAuthenticator::always_succeed(None);

    // Probe ReadIdent + ReadConfig over BLE through Coordinator first, matching production CLI flow!
    let probe_caller = CallerId::new("ble-probe");
    let j_id = coord
        .submit_job(
            0,
            probe_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .unwrap();
    let j_cfg = coord
        .submit_job(
            0,
            probe_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    {
        let mut cx = Context::from_waker(Waker::noop());
        let mut pending: Option<od_host::coordinator::CoordinatorEvent> = None;
        for _ in 0..100 {
            let turn = coord.step_turn(0, pending.take(), &mut auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                let _ = pin!(ble_transport.dispatch(eff, 0)).poll(&mut cx);
            }
            let id_done = matches!(
                coord.lookup_result(0, &probe_caller, j_id),
                ResultLookup::Completed(TerminalOutcome::Completed(_))
            );
            let cfg_done = matches!(
                coord.lookup_result(0, &probe_caller, j_cfg),
                ResultLookup::Completed(TerminalOutcome::Completed(_))
            );
            if id_done && cfg_done {
                break;
            }
            if let Poll::Ready(Some(ev)) = pin!(ble_transport.next_event()).poll(&mut cx) {
                pending = Some(ev);
            }
        }
    }
    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("probed BLE snapshot");
    assert_eq!(snap.panel, Some((width, height)));
    assert!(snap.transfer_capabilities.supports_pipe);
    assert!(snap.transfer_capabilities.supports_compression);
    assert!(!snap.transfer_capabilities.is_1bpp);

    // Render with the exact same `od_photo` settings against probed panel capabilities.
    let palette = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::Atkinson,
        contrast: 1.2,
        exposure: 1.05,
        saturation: 1.15,
        auto_contrast: true,
        ..RenderSettings::default()
    };
    let transform = SourceTransform {
        user_rotation: Rotation::Deg270,
        fit: FitMode::Cover,
        ..SourceTransform::default()
    };
    let (_norm, rendered) = dither_image_file_with(
        &src_png,
        width,
        height,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .expect("dither for BLE");
    let ble_frame = IndexedFrame {
        width,
        height,
        scheme: ColorScheme::BwrDualPlane,
        layout: FrameLayout::default(),
        pixels: rendered.canonical_pixels,
    };

    let (display, driver) = Display::new(
        dev,
        CallerId::new("ble-i3"),
        coord,
        auth,
        ble_transport.clone(),
        clock.clone(),
    );
    let ble_outcome = drive_ble(
        driver.run(),
        &clock,
        display.update_with_options(
            UpdateKind::Full,
            &ble_frame,
            UpdateOptions {
                compression: CompressionPolicy::PreferCompressed,
                ..UpdateOptions::default()
            },
        ),
    )
    .expect("BLE Pipe+zlib upload must succeed");
    assert_eq!(ble_outcome.confirmed_kind, UpdateKind::Full);

    let ble_delivered = ble_transport.delivered_bytes();
    assert_eq!(
        ble_delivered, tcp_delivered,
        "BLE and TCP delivered packed bytes must match byte-for-byte"
    );
    assert_eq!(sha256_hex(&ble_delivered), expected_sha);

    let _ = std::fs::remove_file(&src_png);
}
