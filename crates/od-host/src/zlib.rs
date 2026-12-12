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
/// zlib-rs allocates its compressor state. At version 0.6.9 the measured minimum
/// setting used 137,152 bytes plus this 128-byte wrapper, so this adapter is
/// intended as a host-side backend until a lower-memory implementation is selected.
pub struct ZlibRsEncoder {
    inner: Deflate,
}

impl ZlibRsEncoder {
    /// Create a zlib stream encoder at compression level 6 and minimum memory level.
    ///
    /// zlib-rs initializes its state in this call and may panic if its allocator
    /// cannot provide the required memory.
    pub fn new() -> Self {
        Self {
            inner: Deflate::new_with_config(DeflateConfig {
                window_bits: 9,
                mem_level: 1,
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
}
