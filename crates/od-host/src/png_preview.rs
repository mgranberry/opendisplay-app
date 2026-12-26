//! Lossless RGB24 PNG preview encoder for hardware-free CLI and host previews (`OD-119`).

use od_imaging::ColorScheme;
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status};

use crate::update::IndexedFrame;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_COLOR_TYPE_RGB: u8 = 2;
const PNG_BIT_DEPTH_8: u8 = 8;
const PNG_FILTER_NONE: u8 = 0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PngEncodeError {
    ZeroDimension,
    InvalidRgbLength { expected: usize, actual: usize },
    InvalidPaletteIndex { scheme: ColorScheme, index: u8 },
    CompressionFailed(String),
}

impl core::fmt::Display for PngEncodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ZeroDimension => f.write_str("PNG preview width and height must be nonzero"),
            Self::InvalidRgbLength { expected, actual } => {
                write!(
                    f,
                    "invalid RGB24 buffer length: expected {expected} B, got {actual} B"
                )
            }
            Self::InvalidPaletteIndex { scheme, index } => {
                write!(f, "invalid canonical pixel index {index} for {scheme:?}")
            }
            Self::CompressionFailed(msg) => write!(f, "PNG IDAT zlib compression failed: {msg}"),
        }
    }
}

impl std::error::Error for PngEncodeError {}

/// Encodes a row-major 8-bit `RGB24` buffer (`width * height * 3` bytes) into a standard
/// lossless RFC 2083 PNG image using `zlib-rs`.
pub fn encode_rgb24_png(width: u16, height: u16, rgb: &[u8]) -> Result<Vec<u8>, PngEncodeError> {
    if width == 0 || height == 0 {
        return Err(PngEncodeError::ZeroDimension);
    }
    let w = usize::from(width);
    let h = usize::from(height);
    let row_rgb_len = w * 3;
    let expected = row_rgb_len * h;
    if rgb.len() != expected {
        return Err(PngEncodeError::InvalidRgbLength {
            expected,
            actual: rgb.len(),
        });
    }

    let mut filtered = Vec::with_capacity((row_rgb_len + 1) * h);
    for y in 0..h {
        filtered.push(PNG_FILTER_NONE);
        let start = y * row_rgb_len;
        filtered.extend_from_slice(&rgb[start..start + row_rgb_len]);
    }

    let compressed = compress_zlib_default(&filtered)?;

    let mut out = Vec::with_capacity(PNG_SIGNATURE.len() + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&u32::from(width).to_be_bytes());
    ihdr[4..8].copy_from_slice(&u32::from(height).to_be_bytes());
    ihdr[8] = PNG_BIT_DEPTH_8;
    ihdr[9] = PNG_COLOR_TYPE_RGB;
    ihdr[10] = 0; // compression method: deflate
    ihdr[11] = 0; // filter method: adaptive
    ihdr[12] = 0; // interlace method: none
    write_png_chunk(&mut out, *b"IHDR", &ihdr);
    write_png_chunk(&mut out, *b"IDAT", &compressed);
    write_png_chunk(&mut out, *b"IEND", &[]);
    Ok(out)
}

/// Maps canonical logical indices of an [`IndexedFrame`] to nominal sRGB `[u8; 3]` triples
/// so named fixtures and synthetic patterns can render PNG previews even without `od-photo`.
pub fn indexed_frame_preview_rgb(frame: &IndexedFrame) -> Result<Vec<u8>, PngEncodeError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(PngEncodeError::ZeroDimension);
    }
    let expected_px = usize::from(frame.width) * usize::from(frame.height);
    if frame.pixels.len() != expected_px {
        return Err(PngEncodeError::InvalidRgbLength {
            expected: expected_px * 3,
            actual: frame.pixels.len() * 3,
        });
    }
    let mut rgb = Vec::with_capacity(expected_px * 3);
    for &idx in &frame.pixels {
        let [r, g, b] = nominal_canonical_srgb(frame.scheme, idx).ok_or(
            PngEncodeError::InvalidPaletteIndex {
                scheme: frame.scheme,
                index: idx,
            },
        )?;
        rgb.extend_from_slice(&[r, g, b]);
    }
    Ok(rgb)
}

fn nominal_canonical_srgb(scheme: ColorScheme, index: u8) -> Option<[u8; 3]> {
    match scheme {
        ColorScheme::Mono1Bpp => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            _ => None,
        },
        ColorScheme::BwrDualPlane => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            2 => Some([0xFF, 0x00, 0x00]),
            3 => Some([0xFF, 0xFF, 0x00]),
            _ => None,
        },
        ColorScheme::BwyDualPlane => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            2 => Some([0xFF, 0xFF, 0x00]),
            3 => Some([0xFF, 0x00, 0x00]),
            _ => None,
        },
        ColorScheme::Bwry2Bpp => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            2 => Some([0xFF, 0xFF, 0x00]),
            3 => Some([0xFF, 0x00, 0x00]),
            _ => None,
        },
        ColorScheme::Spectra6Nibble => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            2 => Some([0xFF, 0xFF, 0x00]),
            3 => Some([0xFF, 0x00, 0x00]),
            4 => Some([0x00, 0x00, 0xFF]),
            5 => Some([0x00, 0xFF, 0x00]),
            _ => None,
        },
        ColorScheme::SevenColor => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0xFF, 0xFF, 0xFF]),
            2 => Some([0xFF, 0xFF, 0x00]),
            3 => Some([0xFF, 0x00, 0x00]),
            4 => Some([0x00, 0x00, 0xFF]),
            5 => Some([0x00, 0xFF, 0x00]),
            6 => Some([0xFF, 0x80, 0x00]),
            _ => None,
        },
        ColorScheme::Gray4Bpp2 => match index {
            0 => Some([0x00, 0x00, 0x00]),
            1 => Some([0x55, 0x55, 0x55]),
            2 => Some([0xAA, 0xAA, 0xAA]),
            3 => Some([0xFF, 0xFF, 0xFF]),
            _ => None,
        },
        ColorScheme::Gray16Bpp4 => (index < 16).then(|| {
            let v = index * 17;
            [v, v, v]
        }),
    }
}

fn compress_zlib_default(input: &[u8]) -> Result<Vec<u8>, PngEncodeError> {
    let mut deflater = Deflate::new_with_config(DeflateConfig::new(6));
    let mut out = Vec::with_capacity(input.len().min(65_536) + 64);
    let mut scratch = [0u8; 4096];
    let mut consumed = 0usize;
    loop {
        let in_before = deflater.total_in();
        let out_before = deflater.total_out();
        let status = deflater
            .compress(&input[consumed..], &mut scratch, DeflateFlush::Finish)
            .map_err(|e| PngEncodeError::CompressionFailed(format!("{e:?}")))?;
        let step_in = (deflater.total_in() - in_before) as usize;
        let step_out = (deflater.total_out() - out_before) as usize;
        consumed += step_in;
        out.extend_from_slice(&scratch[..step_out]);
        if status == Status::StreamEnd {
            break;
        }
        if step_in == 0 && step_out == 0 {
            return Err(PngEncodeError::CompressionFailed(
                "deflater stalled without progress".into(),
            ));
        }
    }
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, tag: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&tag);
    out.extend_from_slice(data);
    let crc = png_crc32(&tag, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB8_8320` reflected polynomial) over `tag || data`.
fn png_crc32(tag: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in tag.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_rgb24_png_emits_valid_signature_chunks_and_rejects_bad_inputs() {
        assert_eq!(
            encode_rgb24_png(0, 1, &[]),
            Err(PngEncodeError::ZeroDimension)
        );
        assert_eq!(
            encode_rgb24_png(2, 1, &[0, 0, 0]),
            Err(PngEncodeError::InvalidRgbLength {
                expected: 6,
                actual: 3
            })
        );

        let rgb = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let png = encode_rgb24_png(2, 2, &rgb).expect("encode 2x2 PNG");
        assert_eq!(&png[..8], &PNG_SIGNATURE);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }
}
