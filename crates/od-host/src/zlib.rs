//! Host-side zlib-rs adapter for the `od-proto` streaming encoder interface.

use od_proto::compress::{EncodeProgress, EncodeStatus, ZlibEncoder};
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status};

/// Errors from the zlib-rs adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZlibRsError {
    /// zlib-rs accepts at most `u32::MAX` input bytes per call. Recoverable: this
    /// is rejected before backend state or output is touched, so callers can split
    /// the slice and retry.
    InputTooLarge,
    /// zlib-rs rejected the stream operation. The current stream must be discarded.
    Backend(zlib_rs::DeflateError),
}

/// zlib-rs backed RFC 1950 encoder configured for a 512-byte DEFLATE window.
///
/// The 9-bit window (`window_bits: 9`, CMF `0x18`) is fixed by the OpenDisplay
/// protocol so constrained receivers can inflate with a 512-byte sliding window.
/// Host-side encoder memory level is left at zlib's default (`mem_level: 8`) so
/// compression efficiency is not penalized by tiny block/hash buffers.
pub struct ZlibRsEncoder {
    inner: Deflate,
}

impl ZlibRsEncoder {
    /// Create a zlib stream encoder at compression level 6 with a protocol-fixed
    /// 9-bit DEFLATE window and default host encoder memory level.
    ///
    /// zlib-rs initializes its state in this call and may panic if its allocator
    /// cannot provide the required memory.
    pub fn new() -> Self {
        Self {
            inner: Deflate::new_with_config(DeflateConfig {
                window_bits: 9,
                ..DeflateConfig::new(6)
            }),
        }
    }
}

impl Default for ZlibRsEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ZlibEncoder for ZlibRsEncoder {
    type Error = ZlibRsError;

    fn encode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        finish: bool,
    ) -> Result<EncodeProgress, Self::Error> {
        if input.len() > u32::MAX as usize {
            return Err(ZlibRsError::InputTooLarge);
        }

        let input_before = self.inner.total_in();
        let output_before = self.inner.total_out();
        let flush = if finish {
            DeflateFlush::Finish
        } else {
            DeflateFlush::NoFlush
        };

        let status = self
            .inner
            .compress(input, output, flush)
            .map_err(ZlibRsError::Backend)?;
        let consumed = (self.inner.total_in() - input_before) as usize;
        let written = (self.inner.total_out() - output_before) as usize;

        let status = match status {
            Status::StreamEnd => EncodeStatus::Finished,
            Status::Ok | Status::BufError
                if consumed < input.len() || written == output.len() || finish =>
            {
                EncodeStatus::NeedOutput
            }
            Status::Ok | Status::BufError => EncodeStatus::NeedInput,
        };

        Ok(EncodeProgress {
            consumed,
            written,
            status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_output_has_expected_header_and_checksum() {
        let input = b"123456789";
        let mut encoder = ZlibRsEncoder::new();
        let mut encoded = Vec::new();
        let mut consumed = 0;
        loop {
            let mut output = [0; 3];
            let progress = encoder
                .encode(&input[consumed..], &mut output, true)
                .unwrap();
            assert!(progress.consumed <= input.len() - consumed);
            assert!(progress.written <= output.len());
            consumed += progress.consumed;
            encoded.extend_from_slice(&output[..progress.written]);
            if progress.status == EncodeStatus::Finished {
                break;
            }
            assert_eq!(progress.status, EncodeStatus::NeedOutput);
            assert!(progress.consumed != 0 || progress.written != 0);
        }
        assert_eq!(consumed, input.len());
        assert_eq!(encoded[0], 0x18);
        assert_eq!(u16::from_be_bytes([encoded[0], encoded[1]]) % 31, 0);
        assert_eq!(encoded[1] & 0x20, 0);
        assert_eq!(&encoded[encoded.len() - 4..], &[0x09, 0x1e, 0x01, 0xde]);
        let mut decoded = [0; 16];
        let mut inflater = zlib_rs::Inflate::new(true, 15);
        let status = inflater
            .decompress(&encoded, &mut decoded, zlib_rs::InflateFlush::Finish)
            .unwrap();
        assert_eq!(status, zlib_rs::Status::StreamEnd);
        assert_eq!(inflater.total_out(), input.len() as u64);
        assert_eq!(&decoded[..input.len()], input);
    }

    #[test]
    fn compresses_dither_like_payload_within_9bit_decoder_window() {
        // 800x480 1bpp-sized (48,000 B) synthetic ordered/dithered pattern:
        // mem_level=1 expands/barely compresses this because of 256-symbol block flushes,
        // while default mem_level compresses it substantially while still decoding at wbits=9.
        let mut input = Vec::with_capacity(48_000);
        let mut state: u32 = 0x1234_5678;
        for row in 0..480usize {
            for col in 0..100usize {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                // Mix smooth spatial band with dither noise so LZ77 matches occur across rows/cols
                let band = if ((row / 16) + (col / 8)) % 2 == 0 {
                    0xAAu8
                } else {
                    0x55u8
                };
                let noise = ((state >> 24) as u8) & 0x0F;
                input.push(band ^ noise);
            }
        }

        let mut encoder = ZlibRsEncoder::new();
        let mut encoded = Vec::new();
        let mut consumed = 0;
        let mut scratch = [0u8; 512];
        loop {
            let p = encoder
                .encode(&input[consumed..], &mut scratch, true)
                .unwrap();
            consumed += p.consumed;
            encoded.extend_from_slice(&scratch[..p.written]);
            if p.status == EncodeStatus::Finished {
                break;
            }
        }

        assert_eq!(consumed, input.len());
        assert_eq!(encoded[0], 0x18, "must remain a 9-bit window zlib stream");
        assert!(
            encoded.len() < input.len() * 80 / 100,
            "expected meaningful compression, got {} / {} bytes",
            encoded.len(),
            input.len()
        );

        let mut decoded = vec![0u8; input.len()];
        let mut inflater = zlib_rs::Inflate::new(true, 9);
        let status = inflater
            .decompress(&encoded, &mut decoded, zlib_rs::InflateFlush::Finish)
            .unwrap();
        assert_eq!(status, zlib_rs::Status::StreamEnd);
        assert_eq!(inflater.total_out(), input.len() as u64);
        assert_eq!(decoded, input);
    }
}
