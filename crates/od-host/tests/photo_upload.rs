#![cfg(feature = "photo-decode")]

use std::process::Command;

use od_host::scripted::{build_scripted_display, drive_with_clock, find_scripted_device};
use od_host::update::{IndexedFrame, UpdateKind};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{dither_rgb, DisplayPalette, DitherAlgorithm, RenderSettings};

#[test]
fn od_photo_dithered_9x3_frame_uploads_over_scripted_display() {
    let profile = find_scripted_device("scripted-mono-odd").expect("scripted-mono-odd");
    let palette = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::None,
        ..Default::default()
    };
    let mut rgb = Vec::with_capacity(9 * 3 * 3);
    for y in 0..3 {
        for x in 0..9 {
            let px = if (x + y) % 3 == 0 {
                [0, 0, 0]
            } else if (x + y) % 3 == 1 {
                [255, 255, 255]
            } else {
                [128, 128, 128]
            };
            rgb.extend_from_slice(&px);
        }
    }
    let rendered = dither_rgb(9, 3, &rgb, &palette, &settings).unwrap();

    let frame = IndexedFrame {
        width: rendered.width,
        height: rendered.height,
        scheme: rendered.scheme,
        layout: FrameLayout::default(),
        pixels: rendered.canonical_pixels,
    };
    let (display, driver, _transport, clock) = build_scripted_display(profile, Some(5_000));
    let outcome = drive_with_clock(driver, &clock, async {
        display.update(UpdateKind::Full, &frame).await
    })
    .expect("scripted photo upload should succeed");
    assert_eq!(outcome.confirmed_kind, UpdateKind::Full);
}

#[test]
fn od_cli_uploads_bmp_image_file_to_scripted_device() {
    let bmp_path = std::env::temp_dir().join(format!(
        "od_cli_photo_upload_{}_{}.bmp",
        std::process::id(),
        0
    ));
    // 2x2 24-bit BMP (bottom-up rows padded to 4 bytes).
    let mut bmp = Vec::with_capacity(54 + 16);
    let file_size = (54 + 16) as u32;
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&16u32.to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 255, 255, 255, 0, 0]);
    bmp.extend_from_slice(&[255, 255, 255, 0, 0, 0, 0, 0]);
    std::fs::write(&bmp_path, &bmp).expect("write temp bmp");

    let output = Command::new(env!("CARGO_BIN_EXE_od"))
        .args([
            "upload",
            "--device",
            "scripted-pipe-24x8",
            bmp_path.to_str().unwrap(),
            "--dither",
            "floyd_steinberg",
            "--fit",
            "cover",
            "--jsonl",
        ])
        .output()
        .expect("run od cli");

    let _ = std::fs::remove_file(&bmp_path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "od cli failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(
        stdout.contains("\"outcome\":\"completed\""),
        "expected completed outcome in jsonl: {stdout}"
    );
}

#[test]
fn od_cli_uploads_rotated_auto_contrast_ordered_mono_to_odd_scripted_device() {
    let bmp_path = std::env::temp_dir().join(format!(
        "od_cli_od34_upload_{}_{}.bmp",
        std::process::id(),
        1
    ));
    // 2x2 24-bit BMP.
    let mut bmp = Vec::with_capacity(54 + 16);
    let file_size = (54 + 16) as u32;
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&16u32.to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&[60, 60, 60, 200, 200, 200, 0, 0]);
    bmp.extend_from_slice(&[200, 200, 200, 60, 60, 60, 0, 0]);
    std::fs::write(&bmp_path, &bmp).expect("write temp bmp");

    let output = Command::new(env!("CARGO_BIN_EXE_od"))
        .args([
            "upload",
            "--device",
            "scripted-mono-odd",
            bmp_path.to_str().unwrap(),
            "--dither",
            "ordered",
            "--fit",
            "contain",
            "--rotate",
            "90",
            "--auto-contrast",
            "--contrast",
            "1.25",
            "--jsonl",
        ])
        .output()
        .expect("run od cli");

    let _ = std::fs::remove_file(&bmp_path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "od cli failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(
        stdout.contains("\"outcome\":\"completed\""),
        "expected completed outcome in jsonl: {stdout}"
    );
}
