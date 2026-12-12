//! Host raw-DEFLATE decoder adapter for compressed drive-mode sequences.

use od_proto::compress::{RawDeflateDecoder, RawDeflateProgress, RawDeflateStatus};
use od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX;
use zlib_rs::{Inflate, InflateError, InflateFlush, Status};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZlibRsRawDeflateError {
    InvalidData,
    Backend(InflateError),
}

/// Allocating host adapter for raw RFC 1951 with a 1024-byte history window.
/// The caller still supplies the expanded-sequence buffer. This adapter is not
/// intended as an embedded decoder backend.
#[derive(Default)]
pub struct ZlibRsRawDeflateDecoder;

impl RawDeflateDecoder for ZlibRsRawDeflateDecoder {
    type Error = ZlibRsRawDeflateError;

    fn decode_raw(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<RawDeflateProgress, Self::Error> {
        if input.is_empty() {
            return Err(ZlibRsRawDeflateError::InvalidData);
        }
        let output_len = output.len().min(MODE_SEQUENCE_OUTPUT_MAX);
        let output = &mut output[..output_len];
        if output.is_empty() {
            return Ok(RawDeflateProgress {
                consumed: 0,
                written: 0,
                status: RawDeflateStatus::NeedOutput,
            });
        }

        let mut inflater = Inflate::new(false, 10);
        let status = inflater
            .decompress(input, output, InflateFlush::Finish)
            .map_err(|error| match error {
                InflateError::DataError | InflateError::NeedDict { .. } => {
                    ZlibRsRawDeflateError::InvalidData
                }
                other => ZlibRsRawDeflateError::Backend(other),
            })?;
        let consumed =
            usize::try_from(inflater.total_in()).map_err(|_| ZlibRsRawDeflateError::InvalidData)?;
        let written = usize::try_from(inflater.total_out())
            .map_err(|_| ZlibRsRawDeflateError::InvalidData)?;
        let status = match status {
            Status::StreamEnd => RawDeflateStatus::Finished,
            Status::Ok | Status::BufError if written == output.len() => {
                RawDeflateStatus::NeedOutput
            }
            Status::Ok | Status::BufError => RawDeflateStatus::NeedInput,
        };
        Ok(RawDeflateProgress {
            consumed,
            written,
            status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(hex: &str) -> std::vec::Vec<u8> {
        let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
        assert!(remainder.is_empty(), "fixture hex must have an even length");
        pairs
            .iter()
            .map(|pair| {
                let digit = |byte: u8| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => panic!("invalid fixture hex"),
                };
                digit(pair[0]) * 16 + digit(pair[1])
            })
            .collect()
    }

    #[test]
    fn decodes_stored_fixed_and_dynamic_raw_deflate_blocks() {
        let stored = [0x01, 0x07, 0x00, 0xf8, 0xff, 0, 12, 1, 1, 0, 0, 3];
        let fixed = from_hex("2b4a2c5748cbac484d51f0284d4bcb4dcc5348cac94fce0600");
        let back_reference = from_hex("737472767175731c522400");
        // Independent Python zlib fixture: raw RFC 1951 dynamic-Huffman stream.
        let dynamic = from_hex("c5924112c020080387fdffa37be9b428a9442fe5a0a3421230112548eb74d905f5e415fe1d08a5bd727487bc3b7bec2c52ac0fe1d6343c1b8db1f6002ab187c16d26c6897dc32080b13c496546ca621e01a99496e7dc823c1ee09c83644cc72c17");

        let mut decoder = ZlibRsRawDeflateDecoder;
        let mut output = [0u8; 1024];
        let progress = decoder.decode_raw(&stored, &mut output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::Finished);
        assert_eq!(&output[..progress.written], &[0, 12, 1, 1, 0, 0, 3]);
        assert_eq!(progress.consumed, stored.len());

        let progress = decoder.decode_raw(&fixed, &mut output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::Finished);
        assert_eq!(progress.consumed, fixed.len());
        assert_eq!(&output[..progress.written], b"raw fixed Huffman block");

        let progress = decoder.decode_raw(&back_reference, &mut output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::Finished);
        assert_eq!(progress.consumed, back_reference.len());
        assert_eq!(&output[..progress.written], b"ABCDEF".repeat(30));

        let progress = decoder.decode_raw(&dynamic, &mut output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::Finished);
        assert_eq!(progress.consumed, dynamic.len());
        let decoded = &output[..progress.written];
        assert_eq!(decoded.len(), 1024);
        assert_eq!(decoded.iter().filter(|&&byte| byte == 1).count(), 951);
        assert_eq!(decoded.iter().filter(|&&byte| byte == 2).count(), 73);
        assert_eq!(
            decoded.iter().map(|&byte| u16::from(byte)).sum::<u16>(),
            1097
        );
    }

    #[test]
    fn reports_output_exhaustion_and_rejects_truncated_streams() {
        let mut decoder = ZlibRsRawDeflateDecoder;
        let compressed = [
            0x01, 0x10, 0x00, 0xef, 0xff, b'r', b'a', b'w', b' ', b's', b't', b'o', b'r', b'e',
            b'd', b' ', b'b', b'l', b'o', b'c', b'k',
        ];
        let mut short = [0u8; 3];
        let progress = decoder.decode_raw(&compressed, &mut short).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::NeedOutput);
        assert_eq!(progress.written, short.len());

        let mut output = [0u8; 32];
        let progress = decoder
            .decode_raw(&compressed[..compressed.len() - 1], &mut output)
            .unwrap();
        assert_eq!(progress.status, RawDeflateStatus::NeedInput);

        let mut with_trailing = compressed.to_vec();
        with_trailing.push(0xff);
        let progress = decoder.decode_raw(&with_trailing, &mut output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::Finished);
        assert_eq!(progress.consumed, compressed.len());

        // A caller may offer a larger slice, but decoding still stops at the
        // protocol's 1024-byte output ceiling.
        let mut over_limit = std::vec![0x01, 0x01, 0x04, 0xfe, 0xfb];
        over_limit.extend(std::iter::repeat_n(0x5a, MODE_SEQUENCE_OUTPUT_MAX + 1));
        let mut large_output = [0u8; MODE_SEQUENCE_OUTPUT_MAX + 8];
        let progress = decoder.decode_raw(&over_limit, &mut large_output).unwrap();
        assert_eq!(progress.status, RawDeflateStatus::NeedOutput);
        assert_eq!(progress.written, MODE_SEQUENCE_OUTPUT_MAX);
        assert!(progress.written <= MODE_SEQUENCE_OUTPUT_MAX);
    }
}
