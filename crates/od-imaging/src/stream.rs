//! Caller-buffered scanline rendering into a pluggable zlib encoder.

use crate::{ScanlinePacker, ScanlineShape, ScanlineSource, ScanlineWriteError};
use od_proto::compress::{EncodeStatus, ZlibEncoder};

/// Output produced by one pull. A finished stream may have a nonempty final payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressedStreamProgress {
    pub written: usize,
    pub finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressedStreamInitError {
    EmptyRawScratch,
    FrameTooLarge,
    PackerAlreadyStarted,
}

/// A rendering, compression, or caller-buffer failure. Discard the stream on error.
#[derive(Debug)]
pub enum CompressedStreamError<SourceError, EncoderError> {
    EmptyOutput,
    Render(ScanlineWriteError<SourceError>),
    Encoder(EncoderError),
    InvalidProgress,
    Failed,
}

/// Compresses scanline output without owning a framebuffer or scratch storage.
///
/// The caller supplies the raw scratch buffer for the lifetime of the stream, a
/// pixel scratch buffer and output buffer per pull, and the source and encoder.
/// Retain emitted payloads until their indices are retired below the Pipe window
/// base. An acknowledged frame may still be included in a rewind retransmission.
pub struct CompressedFrameStream<'a, 'profile> {
    packer: ScanlinePacker<'profile>,
    raw: &'a mut [u8],
    consumed: usize,
    available: usize,
    finished: bool,
    failed: bool,
}

impl<'a, 'profile> CompressedFrameStream<'a, 'profile> {
    pub fn new(
        packer: ScanlinePacker<'profile>,
        raw: &'a mut [u8],
    ) -> Result<Self, CompressedStreamInitError> {
        if raw.is_empty() {
            return Err(CompressedStreamInitError::EmptyRawScratch);
        }
        if packer.bytes_written() != 0 {
            return Err(CompressedStreamInitError::PackerAlreadyStarted);
        }
        if u32::try_from(packer.total_bytes()).is_err() {
            return Err(CompressedStreamInitError::FrameTooLarge);
        }
        Ok(Self {
            packer,
            raw,
            consumed: 0,
            available: 0,
            finished: false,
            failed: false,
        })
    }

    /// The uncompressed total advertised in PIPE START.
    pub fn total_size(&self) -> u32 {
        self.packer.total_bytes() as u32
    }

    pub fn next_payload<S: ScanlineSource, Z: ZlibEncoder>(
        &mut self,
        source: &mut S,
        encoder: &mut Z,
        shape: ScanlineShape,
        pixel_scratch: &mut [u8],
        output: &mut [u8],
    ) -> Result<CompressedStreamProgress, CompressedStreamError<S::Error, Z::Error>> {
        if self.failed {
            return Err(CompressedStreamError::Failed);
        }
        if output.is_empty() {
            return Err(CompressedStreamError::EmptyOutput);
        }
        if self.finished {
            return Ok(CompressedStreamProgress {
                written: 0,
                finished: true,
            });
        }
        let mut written = 0;
        loop {
            if self.consumed == self.available && !self.packer.is_complete() {
                match self
                    .packer
                    .write_next(source, shape, pixel_scratch, self.raw)
                {
                    Ok(count) => {
                        self.consumed = 0;
                        self.available = count;
                    }
                    Err(error) => {
                        self.failed = true;
                        return Err(CompressedStreamError::Render(error));
                    }
                }
                if self.available == 0 {
                    self.failed = true;
                    return Err(CompressedStreamError::InvalidProgress);
                }
            }
            let finish = self.packer.is_complete();
            let input = &self.raw[self.consumed..self.available];
            let progress = match encoder.encode(input, &mut output[written..], finish) {
                Ok(progress) => progress,
                Err(error) => {
                    self.failed = true;
                    return Err(CompressedStreamError::Encoder(error));
                }
            };
            if progress.consumed > input.len()
                || progress.written > output.len() - written
                || (progress.status == EncodeStatus::NeedInput
                    && (finish || progress.consumed != input.len()))
                || (progress.status == EncodeStatus::Finished
                    && (!finish || progress.consumed != input.len()))
            {
                self.failed = true;
                return Err(CompressedStreamError::InvalidProgress);
            }
            self.consumed += progress.consumed;
            written += progress.written;
            match progress.status {
                EncodeStatus::Finished => {
                    self.finished = true;
                    return Ok(CompressedStreamProgress {
                        written,
                        finished: true,
                    });
                }
                EncodeStatus::NeedOutput => {
                    return Ok(CompressedStreamProgress {
                        written,
                        finished: false,
                    });
                }
                EncodeStatus::NeedInput => {
                    if written == output.len() {
                        return Ok(CompressedStreamProgress {
                            written,
                            finished: false,
                        });
                    }
                }
            }
        }
    }
}
