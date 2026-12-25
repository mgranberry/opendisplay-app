//! Allocation-free `u16` LE length-prefixed framing matching `od-host`'s
//! `lan/framing.rs` byte-for-byte (`OD-32` / `OD-137`).

use embedded_io_async::{Read, ReadExactError, Write};
use od_proto::generated::wire_constants::{OD_LAN_MAX_FRAME, OD_LAN_MAX_PAYLOAD};

pub const LAN_HEADER_LEN: usize = 2;
pub const LAN_MAX_PAYLOAD: usize = OD_LAN_MAX_PAYLOAD as usize; // 4094
pub const LAN_MAX_FRAME: usize = OD_LAN_MAX_FRAME as usize; // 4096

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    EmptyPayload,
    FrameTooLarge { declared: usize },
    BufferTooSmall { needed: usize, available: usize },
    TruncatedHeader,
    TruncatedPayload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFrameError<E> {
    Frame(FrameError),
    Io(E),
}

/// Encodes one OpenDisplay payload (`1..=4094` bytes) with a `u16` LE length
/// prefix into `out`, verifying capacity before writing any bytes.
pub fn encode_framed(payload: &[u8], out: &mut [u8]) -> Result<usize, FrameError> {
    if payload.is_empty() {
        return Err(FrameError::EmptyPayload);
    }
    if payload.len() > LAN_MAX_PAYLOAD {
        return Err(FrameError::FrameTooLarge {
            declared: payload.len(),
        });
    }
    let total = LAN_HEADER_LEN
        .checked_add(payload.len())
        .ok_or(FrameError::FrameTooLarge {
            declared: payload.len(),
        })?;
    if out.len() < total {
        return Err(FrameError::BufferTooSmall {
            needed: total,
            available: out.len(),
        });
    }
    let len_u16 = payload.len() as u16;
    out[..LAN_HEADER_LEN].copy_from_slice(&len_u16.to_le_bytes());
    out[LAN_HEADER_LEN..total].copy_from_slice(payload);
    Ok(total)
}

/// Reads one `u16` LE length-prefixed OpenDisplay frame from `reader` into `buf`.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary, `Ok(Some(len))` with the
/// payload in `buf[..len]`, or `Err(...)` on malformed/truncated framing or I/O error.
pub async fn read_frame<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<Option<usize>, StreamFrameError<R::Error>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first).await {
        Ok(0) => Ok(None),
        Ok(_) => read_frame_after_first_byte(reader, first[0], buf)
            .await
            .map(Some),
        Err(e) => Err(StreamFrameError::Io(e)),
    }
}

/// Finishes reading one `u16` LE length-prefixed OpenDisplay frame after the
/// caller has already consumed `first_byte` at a clean frame boundary.
///
/// Splitting the 0-byte wait from the remainder lets session loops race idle
/// and grace timers against `reader.read(&mut [0u8; 1])` without ever dropping
/// a partial frame read or losing stream alignment.
pub async fn read_frame_after_first_byte<R: Read>(
    reader: &mut R,
    first_byte: u8,
    buf: &mut [u8],
) -> Result<usize, StreamFrameError<R::Error>> {
    let mut second = [0u8; 1];
    match reader.read(&mut second).await {
        Ok(0) => return Err(StreamFrameError::Frame(FrameError::TruncatedHeader)),
        Ok(_) => {}
        Err(e) => return Err(StreamFrameError::Io(e)),
    }

    let declared = usize::from(u16::from_le_bytes([first_byte, second[0]]));
    if declared == 0 {
        return Err(StreamFrameError::Frame(FrameError::EmptyPayload));
    }
    if declared > LAN_MAX_PAYLOAD {
        return Err(StreamFrameError::Frame(FrameError::FrameTooLarge {
            declared,
        }));
    }
    if declared > buf.len() {
        return Err(StreamFrameError::Frame(FrameError::BufferTooSmall {
            needed: declared,
            available: buf.len(),
        }));
    }

    reader
        .read_exact(&mut buf[..declared])
        .await
        .map_err(|e| match e {
            ReadExactError::UnexpectedEof => StreamFrameError::Frame(FrameError::TruncatedPayload),
            ReadExactError::Other(io) => StreamFrameError::Io(io),
        })?;
    Ok(declared)
}

/// Writes one `u16` LE length-prefixed OpenDisplay frame to `writer` and flushes.
pub async fn write_frame<W: Write>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), StreamFrameError<W::Error>> {
    if payload.is_empty() {
        return Err(StreamFrameError::Frame(FrameError::EmptyPayload));
    }
    if payload.len() > LAN_MAX_PAYLOAD {
        return Err(StreamFrameError::Frame(FrameError::FrameTooLarge {
            declared: payload.len(),
        }));
    }
    let header = (payload.len() as u16).to_le_bytes();
    writer
        .write_all(&header)
        .await
        .map_err(StreamFrameError::Io)?;
    writer
        .write_all(payload)
        .await
        .map_err(StreamFrameError::Io)?;
    writer.flush().await.map_err(StreamFrameError::Io)?;
    Ok(())
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_encode_framed_bounds_and_prefix() {
        let len: usize = kani::any();
        kani::assume(len <= 32);
        let cap: usize = kani::any();
        kani::assume(cap <= 34);

        let mut payload = [0u8; 32];
        let mut out = [0xAAu8; 34];
        if len > 0 {
            payload[0] = kani::any();
        }
        let res = encode_framed(&payload[..len], &mut out[..cap]);
        if len == 0 {
            assert!(res == Err(FrameError::EmptyPayload));
            assert!(out[0] == 0xAA);
            kani::cover!(true);
        } else if cap < len + LAN_HEADER_LEN {
            assert!(
                res == Err(FrameError::BufferTooSmall {
                    needed: len + LAN_HEADER_LEN,
                    available: cap,
                })
            );
            assert!(out[0] == 0xAA);
            kani::cover!(true);
        } else {
            assert!(res == Ok(len + LAN_HEADER_LEN));
            let decoded_len = u16::from_le_bytes([out[0], out[1]]) as usize;
            assert!(decoded_len == len);
            assert!(out[LAN_HEADER_LEN] == payload[0]);
            kani::cover!(true);
        }
    }
}
