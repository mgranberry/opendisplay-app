//! Bounded `u16` LE length-prefixed framing for OpenDisplay LAN TCP transport.

use od_proto::generated::wire_constants::{OD_LAN_MAX_FRAME, OD_LAN_MAX_PAYLOAD};

pub const LAN_HEADER_LEN: usize = 2;
pub const LAN_MAX_PAYLOAD: usize = OD_LAN_MAX_PAYLOAD as usize; // 4094
pub const LAN_MAX_FRAME: usize = OD_LAN_MAX_FRAME as usize; // 4096

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanFrameError {
    EmptyPayload,
    FrameTooLarge { declared: usize },
    TruncatedHeader,
    TruncatedPayload { expected: usize, actual: usize },
}

impl core::fmt::Display for LanFrameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for LanFrameError {}

/// Encodes one BLE command/response payload (`1..=4094` bytes) with a `u16` LE length prefix.
pub fn encode_lan_frame(payload: &[u8]) -> Result<Vec<u8>, LanFrameError> {
    if payload.is_empty() {
        return Err(LanFrameError::EmptyPayload);
    }
    if payload.len() > LAN_MAX_PAYLOAD {
        return Err(LanFrameError::FrameTooLarge {
            declared: payload.len(),
        });
    }
    let len_u16 = u16::try_from(payload.len()).map_err(|_| LanFrameError::FrameTooLarge {
        declared: payload.len(),
    })?;
    let mut out = Vec::with_capacity(LAN_HEADER_LEN + payload.len());
    out.extend_from_slice(&len_u16.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

#[derive(Default)]
enum DecoderState {
    #[default]
    ReadingHeader,
    ReadingPayload {
        expected: usize,
    },
}

/// Incremental bounded decoder for `u16` LE length-prefixed LAN frames.
///
/// Rejects `0` and `> 4094` declarations immediately on header completion before
/// allocating a payload buffer.
#[derive(Default)]
pub struct LanFrameDecoder {
    state: DecoderState,
    buf: Vec<u8>,
}

impl LanFrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds `chunk` and returns all complete decoded payloads in arrival order.
    pub fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<Vec<u8>>, LanFrameError> {
        let mut frames = Vec::new();
        while !chunk.is_empty() {
            match self.state {
                DecoderState::ReadingHeader => {
                    let need = LAN_HEADER_LEN - self.buf.len();
                    let take = need.min(chunk.len());
                    self.buf.extend_from_slice(&chunk[..take]);
                    chunk = &chunk[take..];
                    if self.buf.len() == LAN_HEADER_LEN {
                        let declared = usize::from(u16::from_le_bytes([self.buf[0], self.buf[1]]));
                        self.buf.clear();
                        if declared == 0 {
                            return Err(LanFrameError::EmptyPayload);
                        }
                        if declared > LAN_MAX_PAYLOAD {
                            return Err(LanFrameError::FrameTooLarge { declared });
                        }
                        self.buf.reserve(declared);
                        self.state = DecoderState::ReadingPayload { expected: declared };
                    }
                }
                DecoderState::ReadingPayload { expected } => {
                    let need = expected - self.buf.len();
                    let take = need.min(chunk.len());
                    self.buf.extend_from_slice(&chunk[..take]);
                    chunk = &chunk[take..];
                    if self.buf.len() == expected {
                        frames.push(core::mem::take(&mut self.buf));
                        self.state = DecoderState::ReadingHeader;
                    }
                }
            }
        }
        Ok(frames)
    }

    /// Verifies no partial header or partial payload remains at EOF.
    pub fn finish(&self) -> Result<(), LanFrameError> {
        match self.state {
            DecoderState::ReadingHeader => {
                if self.buf.is_empty() {
                    Ok(())
                } else {
                    Err(LanFrameError::TruncatedHeader)
                }
            }
            DecoderState::ReadingPayload { expected } => Err(LanFrameError::TruncatedPayload {
                expected,
                actual: self.buf.len(),
            }),
        }
    }
}
